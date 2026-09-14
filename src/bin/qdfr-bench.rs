use anyhow::{bail, Context, Result};
use std::{
    collections::HashMap,
    env,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};
use tiny_dfr::framebuffer::{
    Damage, FrameClient, FrameGeometry, FrameRelease, BUFFER_COUNT, DEFAULT_SOCKET_PATH,
};

struct Options {
    socket: PathBuf,
    duration: Duration,
    fps: f64,
}

fn usage() -> &'static str {
    "Usage: qdfr-bench [--socket PATH] [--seconds N] [--fps N]\n\
     \n\
     Streams an animated XRGB8888 framebuffer through qdfr's three-buffer protocol.\n\
     Defaults: --socket /run/qdfr/framebuffer.sock --seconds 10 --fps 60"
}

fn parse_options() -> Result<Option<Options>> {
    let mut socket = env::var_os("QDFR_FRAMEBUFFER_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_SOCKET_PATH));
    let mut seconds: f64 = 10.0;
    let mut fps: f64 = 60.0;
    let mut arguments = env::args_os().skip(1);

    while let Some(argument) = arguments.next() {
        match argument.to_str() {
            Some("--socket") => {
                socket = arguments
                    .next()
                    .map(PathBuf::from)
                    .context("--socket requires a path")?;
            }
            Some("--seconds") => {
                seconds = arguments
                    .next()
                    .context("--seconds requires a number")?
                    .to_str()
                    .context("--seconds must be valid UTF-8")?
                    .parse()
                    .context("invalid --seconds value")?;
            }
            Some("--fps") => {
                fps = arguments
                    .next()
                    .context("--fps requires a number")?
                    .to_str()
                    .context("--fps must be valid UTF-8")?
                    .parse()
                    .context("invalid --fps value")?;
            }
            Some("--help" | "-h") => return Ok(None),
            Some(other) => bail!("unknown argument {other}\n\n{}", usage()),
            None => bail!("arguments must be valid UTF-8"),
        }
    }

    if !seconds.is_finite() || seconds <= 0.0 {
        bail!("--seconds must be greater than zero");
    }
    if !fps.is_finite() || fps <= 0.0 {
        bail!("--fps must be greater than zero");
    }
    Ok(Some(Options {
        socket,
        duration: Duration::from_secs_f64(seconds),
        fps,
    }))
}

fn paint_frame(buffer: &mut [u8], geometry: FrameGeometry, frame: u64) {
    let stride = geometry.stride as usize;
    let width = geometry.width as usize;
    let height = geometry.height as usize;
    buffer.fill(0);

    let sweep_width = (width / 12).max(1);
    let sweep_start = (frame as usize * 13) % (width + sweep_width);
    for y in 0..height {
        for x in 0..width {
            let distance = x.abs_diff(sweep_start.min(width));
            let highlight = distance < sweep_width;
            let wave = ((x + frame as usize * 7) & 0xff) as u8;
            let vertical = if height > 1 {
                ((y * 255) / (height - 1)) as u8
            } else {
                0
            };
            let (red, green, blue) = if highlight {
                (255, 220_u8.saturating_sub(vertical / 3), 64)
            } else {
                (wave / 3, vertical / 2, 160_u8.saturating_sub(wave / 2))
            };
            let offset = y * stride + x * 4;
            buffer[offset..offset + 4].copy_from_slice(&[blue, green, red, 0xff]);
        }
    }
}

fn record_release(
    release: FrameRelease,
    submitted_at: &mut HashMap<u64, Instant>,
    latencies: &mut Vec<Duration>,
    presented: &mut u64,
    rejected: &mut u64,
) -> Result<()> {
    let submitted = submitted_at
        .remove(&release.sequence)
        .context("server released an unknown benchmark frame")?;
    latencies.push(submitted.elapsed());
    if release.presented {
        *presented += 1;
    } else {
        *rejected += 1;
    }
    Ok(())
}

fn percentile(sorted: &[Duration], percentile: f64) -> Duration {
    if sorted.is_empty() {
        return Duration::ZERO;
    }
    let index = ((sorted.len() - 1) as f64 * percentile).round() as usize;
    sorted[index]
}

fn main() -> Result<()> {
    let Some(options) = parse_options()? else {
        println!("{}", usage());
        return Ok(());
    };

    let mut client = FrameClient::connect(&options.socket)?;
    let geometry = client.geometry();
    println!(
        "connected to {}: {}x{}, stride {}, {} buffers, target {:.2} FPS",
        options.socket.display(),
        geometry.width,
        geometry.height,
        geometry.stride,
        BUFFER_COUNT,
        options.fps
    );

    let interval = Duration::from_secs_f64(1.0 / options.fps);
    let started = Instant::now();
    let mut submitted_at = HashMap::new();
    let mut latencies = Vec::new();
    let mut submitted = 0_u64;
    let mut presented = 0_u64;
    let mut rejected = 0_u64;
    let mut missed_deadlines = 0_u64;

    loop {
        let target = started + interval.mul_f64(submitted as f64);
        let now = Instant::now();
        if now < target {
            thread::sleep(target - now);
        } else if submitted > 0 && now.duration_since(target) >= interval {
            missed_deadlines += 1;
        }
        if started.elapsed() >= options.duration {
            break;
        }

        if client.pending_frames() == BUFFER_COUNT {
            let release = client.receive_release()?;
            record_release(
                release,
                &mut submitted_at,
                &mut latencies,
                &mut presented,
                &mut rejected,
            )?;
        }

        let buffer_index = client.acquire_buffer()?;
        paint_frame(client.buffer_mut(buffer_index)?, geometry, submitted);
        let sequence = submitted + 1;
        submitted_at.insert(sequence, Instant::now());
        client.submit(buffer_index, sequence, Damage::full(geometry))?;
        submitted += 1;
    }

    while client.pending_frames() > 0 {
        let release = client.receive_release()?;
        record_release(
            release,
            &mut submitted_at,
            &mut latencies,
            &mut presented,
            &mut rejected,
        )?;
    }

    let elapsed = started.elapsed();
    latencies.sort_unstable();
    let latency_total: Duration = latencies.iter().copied().sum();
    let latency_average = latency_total.div_f64(latencies.len().max(1) as f64);
    let payload_mib = submitted as f64 * geometry.buffer_len as f64 / (1024.0 * 1024.0);
    println!(
        "submitted {submitted}, presented {presented}, rejected {rejected} in {:.3}s",
        elapsed.as_secs_f64()
    );
    println!(
        "effective {:.2} FPS, logical framebuffer throughput {:.2} MiB/s, missed deadlines {missed_deadlines}",
        presented as f64 / elapsed.as_secs_f64(),
        payload_mib / elapsed.as_secs_f64(),
    );
    println!(
        "release latency avg {:.3} ms, p95 {:.3} ms, max {:.3} ms",
        latency_average.as_secs_f64() * 1_000.0,
        percentile(&latencies, 0.95).as_secs_f64() * 1_000.0,
        latencies.last().copied().unwrap_or_default().as_secs_f64() * 1_000.0,
    );
    Ok(())
}
