use anyhow::{bail, Context, Result};
use std::{collections::HashMap, env, path::PathBuf};
use tiny_dfr::framebuffer::{
    Damage, FrameClient, FrameGeometry, ServerEvent, TouchContact, TouchEvent, DEFAULT_SOCKET_PATH,
};

fn usage() -> &'static str {
    "Usage: qdfr-touch-test [--socket PATH]\n\
     \n\
     Displays subscribed Touch Bar contacts and logs their lifecycle."
}

fn parse_socket() -> Result<Option<PathBuf>> {
    let mut socket = env::var_os("QDFR_FRAMEBUFFER_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_SOCKET_PATH));
    let mut arguments = env::args_os().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.to_str() {
            Some("--socket") => {
                socket = arguments
                    .next()
                    .map(PathBuf::from)
                    .context("--socket requires a path")?;
            }
            Some("--help" | "-h") => return Ok(None),
            Some(other) => bail!("unknown argument {other}\n\n{}", usage()),
            None => bail!("arguments must be valid UTF-8"),
        }
    }
    Ok(Some(socket))
}

fn slot_color(slot: u32) -> [u8; 3] {
    const COLORS: [[u8; 3]; 8] = [
        [0x4d, 0xc9, 0xff],
        [0x68, 0xe0, 0x96],
        [0xff, 0xcc, 0x58],
        [0xff, 0x72, 0x72],
        [0xc0, 0x8b, 0xff],
        [0xff, 0x8d, 0xd1],
        [0x72, 0xeb, 0xe1],
        [0xff, 0xa4, 0x56],
    ];
    COLORS[slot as usize % COLORS.len()]
}

fn paint(buffer: &mut [u8], geometry: FrameGeometry, contacts: &HashMap<u32, TouchContact>) {
    buffer.fill(0);
    let width = geometry.width as usize;
    let height = geometry.height as usize;
    let stride = geometry.stride as usize;

    for y in 0..height {
        for x in 0..width {
            let grid = x % 100 == 0 || y == height / 2;
            let value = if grid { 28 } else { 8 + (x % 32) as u8 / 4 };
            let offset = y * stride + x * 4;
            buffer[offset..offset + 4].copy_from_slice(&[value, value, value, 0xff]);
        }
    }

    for contact in contacts.values() {
        let center_x = contact
            .x
            .round()
            .clamp(0.0, geometry.width.saturating_sub(1) as f32);
        let center_y = contact
            .y
            .round()
            .clamp(0.0, geometry.height.saturating_sub(1) as f32);
        let pressure = contact.pressure.unwrap_or(0.65).clamp(0.0, 1.0);
        let radius_x = contact.major.unwrap_or(18.0).clamp(5.0, 35.0) * (0.75 + pressure * 0.5);
        let radius_y = contact.minor.unwrap_or(18.0).clamp(5.0, 28.0) * (0.75 + pressure * 0.5);
        let [red, green, blue] = slot_color(contact.slot);

        let left = (center_x - radius_x).max(0.0) as usize;
        let right = (center_x + radius_x).min((width - 1) as f32) as usize;
        let top = (center_y - radius_y).max(0.0) as usize;
        let bottom = (center_y + radius_y).min((height - 1) as f32) as usize;
        for y in top..=bottom {
            for x in left..=right {
                let dx = (x as f32 - center_x) / radius_x;
                let dy = (y as f32 - center_y) / radius_y;
                let distance = dx * dx + dy * dy;
                if distance <= 1.0 {
                    let intensity = ((1.0 - distance) * 0.45 + 0.55) * (0.55 + pressure * 0.45);
                    let offset = y * stride + x * 4;
                    buffer[offset..offset + 4].copy_from_slice(&[
                        (blue as f32 * intensity) as u8,
                        (green as f32 * intensity) as u8,
                        (red as f32 * intensity) as u8,
                        0xff,
                    ]);
                }
            }
        }
    }
}

fn submit_contacts(
    client: &mut FrameClient,
    contacts: &HashMap<u32, TouchContact>,
    sequence: &mut u64,
) -> Result<()> {
    let geometry = client.geometry();
    let index = client.acquire_buffer()?;
    paint(client.buffer_mut(index)?, geometry, contacts);
    *sequence = sequence.checked_add(1).context("frame sequence overflow")?;
    client.submit(index, *sequence, Damage::full(geometry))
}

fn main() -> Result<()> {
    let Some(socket) = parse_socket()? else {
        println!("{}", usage());
        return Ok(());
    };

    let mut client = FrameClient::connect(&socket)?;
    client.subscribe_input()?;
    let geometry = client.geometry();
    println!(
        "connected to {}: {}x{}; waiting for touch input",
        socket.display(),
        geometry.width,
        geometry.height
    );

    let mut contacts = HashMap::new();
    let mut sequence = 0;
    submit_contacts(&mut client, &contacts, &mut sequence)?;

    loop {
        match client.receive_event()? {
            ServerEvent::FrameReleased(release) if !release.presented => {
                eprintln!("frame {} was rejected", release.sequence);
            }
            ServerEvent::FrameReleased(_) => {}
            ServerEvent::Touch(TouchEvent::Down(contact)) => {
                println!(
                    "{:>12} down   slot={} x={:.1} y={:.1} pressure={:?} contact={:?}x{:?}",
                    contact.timestamp_usec,
                    contact.slot,
                    contact.x,
                    contact.y,
                    contact.pressure,
                    contact.major,
                    contact.minor
                );
                contacts.insert(contact.slot, contact);
            }
            ServerEvent::Touch(TouchEvent::Motion(contact)) => {
                println!(
                    "{:>12} motion slot={} x={:.1} y={:.1}",
                    contact.timestamp_usec, contact.slot, contact.x, contact.y
                );
                contacts.insert(contact.slot, contact);
            }
            ServerEvent::Touch(TouchEvent::Up {
                slot,
                timestamp_usec,
            }) => {
                println!("{timestamp_usec:>12} up     slot={slot}");
                contacts.remove(&slot);
            }
            ServerEvent::Touch(TouchEvent::Cancel { timestamp_usec }) => {
                println!("{timestamp_usec:>12} cancel all contacts");
                contacts.clear();
            }
            ServerEvent::Touch(TouchEvent::Frame { timestamp_usec }) => {
                println!("{timestamp_usec:>12} frame  contacts={}", contacts.len());
                submit_contacts(&mut client, &contacts, &mut sequence)?;
            }
        }
    }
}
