use anyhow::{bail, Context, Result};
use nix::sys::signal::{sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal};
use std::{
    env,
    io::{self, Read},
    process::{Child, Command, ExitStatus, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};
use tiny_dfr::{
    framebuffer::{Damage, FrameClient, FrameGeometry, FrameRelease, BUFFER_COUNT},
    player::{
        copy_tight_frame, ffmpeg_arguments, parse_options, play_stream, FramePacer, FramePresenter,
        ParseOutcome, PlaybackReport, PlayerInput, PlayerOptions,
    },
};

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_sigint(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

fn install_signal_handler() -> Result<()> {
    let action = SigAction::new(
        SigHandler::Handler(handle_sigint),
        SaFlags::empty(),
        SigSet::empty(),
    );
    unsafe { sigaction(Signal::SIGINT, &action) }?;
    Ok(())
}

fn usage() -> &'static str {
    concat!(
        "Usage: qdfr-play [OPTIONS] VIDEO\n",
        "       qdfr-play --raw --fps FPS [OPTIONS] -\n",
        "\n",
        "Options:\n",
        "  --socket PATH       qdfr socket (default: /run/qdfr/framebuffer.sock)\n",
        "  --fit contain|crop  preserve the video aspect ratio (default: contain)\n",
        "  --loop              loop file playback\n",
        "  --raw               read tightly packed bgr0 frames from stdin\n",
        "  --fps FPS           required pacing rate for --raw input\n",
        "  -h, --help          show this help",
    )
}

struct SharedFramebufferPresenter {
    client: FrameClient,
    geometry: FrameGeometry,
    tight_frame_len: usize,
    sequence: u64,
}

impl SharedFramebufferPresenter {
    fn connect(options: &PlayerOptions) -> Result<Self> {
        let client = FrameClient::connect(&options.socket)?;
        let geometry = client.geometry();
        let tight_frame_len = usize::try_from(geometry.width)?
            .checked_mul(usize::try_from(geometry.height)?)
            .and_then(|pixels| pixels.checked_mul(4))
            .context("frame dimensions are too large")?;
        eprintln!(
            "connected to {}: {}x{}, stride {}, {} buffers",
            options.socket.display(),
            geometry.width,
            geometry.height,
            geometry.stride,
            BUFFER_COUNT
        );
        Ok(Self {
            client,
            geometry,
            tight_frame_len,
            sequence: 0,
        })
    }

    fn check_release(release: FrameRelease) -> Result<()> {
        if !release.presented {
            bail!("daemon rejected frame {}", release.sequence);
        }
        Ok(())
    }
}

impl FramePresenter for SharedFramebufferPresenter {
    fn frame_len(&self) -> usize {
        self.tight_frame_len
    }

    fn present(&mut self, frame: &[u8]) -> Result<()> {
        if self.client.pending_frames() == BUFFER_COUNT {
            Self::check_release(self.client.receive_release()?)?;
        }
        let buffer_index = self.client.acquire_buffer()?;
        copy_tight_frame(frame, self.client.buffer_mut(buffer_index)?, self.geometry)?;
        self.sequence = self
            .sequence
            .checked_add(1)
            .context("frame sequence overflow")?;
        self.client
            .submit(buffer_index, self.sequence, Damage::full(self.geometry))?;
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        while self.client.pending_frames() > 0 {
            Self::check_release(self.client.receive_release()?)?;
        }
        Ok(())
    }
}

struct RealtimeInputPacer;

impl FramePacer for RealtimeInputPacer {
    fn pace(&mut self, _: u64) -> Result<()> {
        Ok(())
    }
}

struct FixedRatePacer {
    started: Instant,
    interval: Duration,
}

impl FixedRatePacer {
    fn new(fps: f64) -> Self {
        Self {
            started: Instant::now(),
            interval: Duration::from_secs_f64(1.0 / fps),
        }
    }
}

impl FramePacer for FixedRatePacer {
    fn pace(&mut self, frame_number: u64) -> Result<()> {
        let target = self.started + self.interval.mul_f64(frame_number as f64);
        if let Some(remaining) = target.checked_duration_since(Instant::now()) {
            thread::sleep(remaining);
        }
        Ok(())
    }
}

fn collect_stderr(
    mut stderr: impl Read + Send + 'static,
) -> thread::JoinHandle<io::Result<Vec<u8>>> {
    thread::spawn(move || {
        let mut output = Vec::new();
        stderr.read_to_end(&mut output)?;
        Ok(output)
    })
}

fn stop_and_wait(child: &mut Child) -> Result<ExitStatus> {
    let _ = child.kill();
    child.wait().context("failed waiting for FFmpeg")
}

fn describe_ffmpeg(status: ExitStatus, stderr: &[u8]) -> String {
    let detail = String::from_utf8_lossy(stderr).trim().to_owned();
    if detail.is_empty() {
        format!("FFmpeg exited with {status}")
    } else {
        format!("FFmpeg exited with {status}: {detail}")
    }
}

fn play_file(
    options: &PlayerOptions,
    presenter: &mut SharedFramebufferPresenter,
) -> Result<PlaybackReport> {
    let arguments = ffmpeg_arguments(options, presenter.geometry)?;
    let mut child = Command::new("ffmpeg")
        .args(&arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to start ffmpeg; install FFmpeg and ensure it is in PATH")?;
    let mut stdout = child
        .stdout
        .take()
        .context("failed to capture FFmpeg stdout")?;
    let stderr = child
        .stderr
        .take()
        .context("failed to capture FFmpeg stderr")?;
    let stderr_thread = collect_stderr(stderr);
    let mut pacer = RealtimeInputPacer;
    let playback = play_stream(&mut stdout, presenter, &mut pacer, &INTERRUPTED);

    let interrupted = playback.as_ref().is_ok_and(|report| report.interrupted);
    let status = if playback.is_err() || interrupted {
        stop_and_wait(&mut child)?
    } else {
        child.wait().context("failed waiting for FFmpeg")?
    };
    let stderr = stderr_thread
        .join()
        .map_err(|_| anyhow::anyhow!("FFmpeg stderr reader panicked"))??;

    match playback {
        Err(error) => {
            let process_error = describe_ffmpeg(status, &stderr);
            Err(error).context(process_error)
        }
        Ok(report) if report.interrupted => Ok(report),
        Ok(_report) if !status.success() => bail!("{}", describe_ffmpeg(status, &stderr)),
        Ok(report) => Ok(report),
    }
}

fn run() -> Result<()> {
    let environment_socket = env::var_os("QDFR_FRAMEBUFFER_SOCKET");
    let outcome = parse_options(env::args_os().skip(1), environment_socket)?;
    let ParseOutcome::Run(options) = outcome else {
        println!("{}", usage());
        return Ok(());
    };

    install_signal_handler()?;
    let mut presenter = SharedFramebufferPresenter::connect(&options)?;
    let report = match options.input {
        PlayerInput::File(_) => play_file(&options, &mut presenter)?,
        PlayerInput::RawStdin => {
            let mut input = io::stdin().lock();
            let mut pacer = FixedRatePacer::new(options.raw_fps.unwrap());
            play_stream(&mut input, &mut presenter, &mut pacer, &INTERRUPTED)?
        }
    };
    eprintln!(
        "{} after {} frame{}",
        if report.interrupted {
            "interrupted"
        } else {
            "playback complete"
        },
        report.frames,
        if report.frames == 1 { "" } else { "s" }
    );
    Ok(())
}

fn main() -> Result<()> {
    run()
}
