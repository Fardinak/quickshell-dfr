use anyhow::{anyhow, bail, Context, Result};
use memmap2::{Mmap, MmapMut, MmapOptions};
use nix::{
    fcntl::{fcntl, FcntlArg, SealFlag},
    sys::{
        memfd::{memfd_create, MemFdCreateFlag},
        socket::{recvmsg, sendmsg, ControlMessage, ControlMessageOwned, MsgFlags},
    },
    unistd::{chown, ftruncate, Group},
};
use std::{
    collections::VecDeque,
    ffi::CString,
    fs::{self, FileType, Permissions},
    io::{self, IoSlice, IoSliceMut, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{fs::FileTypeExt, fs::PermissionsExt, net::UnixStream},
    },
    path::{Path, PathBuf},
};

pub const DEFAULT_SOCKET_PATH: &str = "/run/qdfr/framebuffer.sock";
pub const BUFFER_COUNT: usize = 3;
pub const PROTOCOL_VERSION: u16 = 1;
pub const PIXEL_FORMAT_XRGB8888_LE: u8 = 1;

const HELLO_MAGIC: [u8; 8] = *b"QDFRFB01";
const FD_MARKER: u8 = 0xfd;
const HELLO_LEN: usize = 32;
const FRAME_READY_KIND: u8 = 1;
const FRAME_READY_LEN: usize = 32;
const FRAME_RELEASE_KIND: u8 = 2;
const FRAME_RELEASE_LEN: usize = 16;
const INPUT_SUBSCRIPTION_KIND: u8 = 3;
const INPUT_SUBSCRIPTION_LEN: usize = 32;
const TOUCH_DOWN_KIND: u8 = 4;
const TOUCH_MOTION_KIND: u8 = 5;
const TOUCH_UP_KIND: u8 = 6;
const TOUCH_CANCEL_KIND: u8 = 7;
const TOUCH_FRAME_KIND: u8 = 8;
const TOUCH_EVENT_LEN: usize = 40;
const NO_TOUCH_SLOT: u32 = u32::MAX;
const MAX_QUEUED_TOUCH_EVENTS: usize = 64;
const RELEASE_PRESENTED: u8 = 0;
const RELEASE_REJECTED: u8 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameGeometry {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub buffer_len: usize,
}

impl FrameGeometry {
    pub fn new(width: u32, height: u32) -> Result<Self> {
        if width == 0 || height == 0 {
            bail!("framebuffer dimensions must be non-zero");
        }

        let row_bytes = width
            .checked_mul(4)
            .ok_or_else(|| anyhow!("framebuffer row size overflow"))?;
        let stride = row_bytes
            .checked_add(63)
            .ok_or_else(|| anyhow!("framebuffer stride overflow"))?
            & !63;
        let buffer_len = usize::try_from(
            stride
                .checked_mul(height)
                .ok_or_else(|| anyhow!("framebuffer size overflow"))?,
        )?;

        Ok(Self {
            width,
            height,
            stride,
            buffer_len,
        })
    }

    fn total_len(self) -> Result<usize> {
        self.buffer_len
            .checked_mul(BUFFER_COUNT)
            .ok_or_else(|| anyhow!("triple framebuffer size overflow"))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Damage {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Damage {
    pub fn full(geometry: FrameGeometry) -> Self {
        Self {
            x: 0,
            y: 0,
            width: geometry.width,
            height: geometry.height,
        }
    }

    pub fn validate(self, geometry: FrameGeometry) -> Result<Self> {
        if self.width == 0 || self.height == 0 {
            bail!("damage rectangle must be non-empty");
        }

        let right = self
            .x
            .checked_add(self.width)
            .ok_or_else(|| anyhow!("damage rectangle x overflow"))?;
        let bottom = self
            .y
            .checked_add(self.height)
            .ok_or_else(|| anyhow!("damage rectangle y overflow"))?;
        if right > geometry.width || bottom > geometry.height {
            bail!("damage rectangle lies outside the framebuffer");
        }
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameRelease {
    pub buffer_index: usize,
    pub sequence: u64,
    pub presented: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TouchContact {
    pub slot: u32,
    pub x: f32,
    pub y: f32,
    pub pressure: Option<f32>,
    pub major: Option<f32>,
    pub minor: Option<f32>,
    pub timestamp_usec: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TouchEvent {
    Down(TouchContact),
    Motion(TouchContact),
    Up { slot: u32, timestamp_usec: u64 },
    Cancel { timestamp_usec: u64 },
    Frame { timestamp_usec: u64 },
}

impl TouchEvent {
    pub fn timestamp_usec(self) -> u64 {
        match self {
            Self::Down(contact) | Self::Motion(contact) => contact.timestamp_usec,
            Self::Up { timestamp_usec, .. }
            | Self::Cancel { timestamp_usec }
            | Self::Frame { timestamp_usec } => timestamp_usec,
        }
    }

    fn kind(self) -> u8 {
        match self {
            Self::Down(_) => TOUCH_DOWN_KIND,
            Self::Motion(_) => TOUCH_MOTION_KIND,
            Self::Up { .. } => TOUCH_UP_KIND,
            Self::Cancel { .. } => TOUCH_CANCEL_KIND,
            Self::Frame { .. } => TOUCH_FRAME_KIND,
        }
    }

    fn slot(self) -> Option<u32> {
        match self {
            Self::Down(contact) | Self::Motion(contact) => Some(contact.slot),
            Self::Up { slot, .. } => Some(slot),
            Self::Cancel { .. } | Self::Frame { .. } => None,
        }
    }

    fn encode(self) -> [u8; TOUCH_EVENT_LEN] {
        let mut bytes = [0; TOUCH_EVENT_LEN];
        bytes[0] = self.kind();
        bytes[4..8].copy_from_slice(&self.slot().unwrap_or(NO_TOUCH_SLOT).to_le_bytes());
        bytes[8..16].copy_from_slice(&self.timestamp_usec().to_le_bytes());

        let (x, y, pressure, major, minor) = match self {
            Self::Down(contact) | Self::Motion(contact) => (
                contact.x,
                contact.y,
                contact.pressure,
                contact.major,
                contact.minor,
            ),
            _ => (f32::NAN, f32::NAN, None, None, None),
        };
        bytes[16..20].copy_from_slice(&x.to_le_bytes());
        bytes[20..24].copy_from_slice(&y.to_le_bytes());
        bytes[24..28].copy_from_slice(&pressure.unwrap_or(f32::NAN).to_le_bytes());
        bytes[28..32].copy_from_slice(&major.unwrap_or(f32::NAN).to_le_bytes());
        bytes[32..36].copy_from_slice(&minor.unwrap_or(f32::NAN).to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != TOUCH_EVENT_LEN {
            bail!("invalid touch-event message length");
        }
        let slot = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        let timestamp_usec = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        let optional = |range: std::ops::Range<usize>| {
            let value = f32::from_le_bytes(bytes[range].try_into().unwrap());
            value.is_finite().then_some(value)
        };
        let contact = || -> Result<TouchContact> {
            if slot == NO_TOUCH_SLOT {
                bail!("positional touch event has no slot");
            }
            let x = optional(16..20).ok_or_else(|| anyhow!("touch event has no x coordinate"))?;
            let y = optional(20..24).ok_or_else(|| anyhow!("touch event has no y coordinate"))?;
            Ok(TouchContact {
                slot,
                x,
                y,
                pressure: optional(24..28),
                major: optional(28..32),
                minor: optional(32..36),
                timestamp_usec,
            })
        };
        match bytes[0] {
            TOUCH_DOWN_KIND => Ok(Self::Down(contact()?)),
            TOUCH_MOTION_KIND => Ok(Self::Motion(contact()?)),
            TOUCH_UP_KIND if slot != NO_TOUCH_SLOT => Ok(Self::Up {
                slot,
                timestamp_usec,
            }),
            TOUCH_CANCEL_KIND if slot == NO_TOUCH_SLOT => Ok(Self::Cancel { timestamp_usec }),
            TOUCH_FRAME_KIND if slot == NO_TOUCH_SLOT => Ok(Self::Frame { timestamp_usec }),
            kind => bail!("invalid touch-event kind or slot {kind}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ServerEvent {
    FrameReleased(FrameRelease),
    Touch(TouchEvent),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AcceptUpdate {
    pub accepted: bool,
    pub replaced_active_client: bool,
}

#[derive(Debug, Default)]
pub struct ServerUpdate {
    pub presented_frames: usize,
    pub rejected_frames: usize,
    pub became_active: bool,
    pub disconnected: bool,
    pub presentation_errors: Vec<String>,
}

#[derive(Clone, Copy, Debug)]
struct FrameReady {
    buffer_index: usize,
    sequence: u64,
    damage: Damage,
}

impl FrameReady {
    fn encode(self) -> [u8; FRAME_READY_LEN] {
        let mut bytes = [0; FRAME_READY_LEN];
        bytes[0] = FRAME_READY_KIND;
        bytes[1] = self.buffer_index as u8;
        bytes[4..12].copy_from_slice(&self.sequence.to_le_bytes());
        bytes[12..16].copy_from_slice(&self.damage.x.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.damage.y.to_le_bytes());
        bytes[20..24].copy_from_slice(&self.damage.width.to_le_bytes());
        bytes[24..28].copy_from_slice(&self.damage.height.to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != FRAME_READY_LEN || bytes[0] != FRAME_READY_KIND {
            bail!("invalid frame-ready message");
        }
        Ok(Self {
            buffer_index: bytes[1] as usize,
            sequence: u64::from_le_bytes(bytes[4..12].try_into().unwrap()),
            damage: Damage {
                x: u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
                y: u32::from_le_bytes(bytes[16..20].try_into().unwrap()),
                width: u32::from_le_bytes(bytes[20..24].try_into().unwrap()),
                height: u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
            },
        })
    }
}

impl FrameRelease {
    fn encode(self) -> [u8; FRAME_RELEASE_LEN] {
        let mut bytes = [0; FRAME_RELEASE_LEN];
        bytes[0] = FRAME_RELEASE_KIND;
        bytes[1] = self.buffer_index as u8;
        bytes[2] = if self.presented {
            RELEASE_PRESENTED
        } else {
            RELEASE_REJECTED
        };
        bytes[4..12].copy_from_slice(&self.sequence.to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != FRAME_RELEASE_LEN || bytes[0] != FRAME_RELEASE_KIND {
            bail!("invalid frame-release message");
        }
        let presented = match bytes[2] {
            RELEASE_PRESENTED => true,
            RELEASE_REJECTED => false,
            status => bail!("unknown frame-release status {status}"),
        };
        Ok(Self {
            buffer_index: bytes[1] as usize,
            sequence: u64::from_le_bytes(bytes[4..12].try_into().unwrap()),
            presented,
        })
    }
}

fn encode_hello(geometry: FrameGeometry) -> Result<[u8; HELLO_LEN]> {
    let mut bytes = [0; HELLO_LEN];
    bytes[0..8].copy_from_slice(&HELLO_MAGIC);
    bytes[8..10].copy_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    bytes[10] = BUFFER_COUNT as u8;
    bytes[11] = PIXEL_FORMAT_XRGB8888_LE;
    bytes[12..16].copy_from_slice(&geometry.width.to_le_bytes());
    bytes[16..20].copy_from_slice(&geometry.height.to_le_bytes());
    bytes[20..24].copy_from_slice(&geometry.stride.to_le_bytes());
    bytes[24..32].copy_from_slice(&u64::try_from(geometry.buffer_len)?.to_le_bytes());
    Ok(bytes)
}

fn decode_hello(bytes: &[u8]) -> Result<FrameGeometry> {
    if bytes.len() != HELLO_LEN || bytes[0..8] != HELLO_MAGIC {
        bail!("invalid framebuffer handshake magic");
    }
    let version = u16::from_le_bytes(bytes[8..10].try_into().unwrap());
    if version != PROTOCOL_VERSION {
        bail!("unsupported framebuffer protocol version {version}");
    }
    if bytes[10] as usize != BUFFER_COUNT {
        bail!("server did not provide three framebuffers");
    }
    if bytes[11] != PIXEL_FORMAT_XRGB8888_LE {
        bail!("unsupported framebuffer pixel format {}", bytes[11]);
    }

    let geometry = FrameGeometry {
        width: u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
        height: u32::from_le_bytes(bytes[16..20].try_into().unwrap()),
        stride: u32::from_le_bytes(bytes[20..24].try_into().unwrap()),
        buffer_len: usize::try_from(u64::from_le_bytes(bytes[24..32].try_into().unwrap()))?,
    };
    let expected = FrameGeometry::new(geometry.width, geometry.height)?;
    if geometry != expected {
        bail!("server provided inconsistent framebuffer geometry");
    }
    Ok(geometry)
}

fn create_shared_memory(geometry: FrameGeometry) -> Result<(OwnedFd, Mmap)> {
    let name = CString::new("qdfr-framebuffers").unwrap();
    let fd = memfd_create(
        &name,
        MemFdCreateFlag::MFD_CLOEXEC | MemFdCreateFlag::MFD_ALLOW_SEALING,
    )?;
    ftruncate(&fd, i64::try_from(geometry.total_len()?)?)?;
    fcntl(
        fd.as_raw_fd(),
        FcntlArg::F_ADD_SEALS(SealFlag::F_SEAL_GROW | SealFlag::F_SEAL_SHRINK),
    )?;
    let map = unsafe { MmapOptions::new().len(geometry.total_len()?).map(&fd)? };
    Ok((fd, map))
}

fn send_fd(stream: &UnixStream, fd: RawFd) -> Result<()> {
    let marker = [FD_MARKER];
    let iov = [IoSlice::new(&marker)];
    let fds = [fd];
    let sent = sendmsg::<()>(
        stream.as_raw_fd(),
        &iov,
        &[ControlMessage::ScmRights(&fds)],
        MsgFlags::MSG_NOSIGNAL,
        None,
    )?;
    if sent != marker.len() {
        bail!("short write while sending shared framebuffer descriptor");
    }
    Ok(())
}

fn receive_fd(stream: &UnixStream) -> Result<OwnedFd> {
    let mut marker = [0];
    let mut iov = [IoSliceMut::new(&mut marker)];
    let mut cmsg_space = nix::cmsg_space!([RawFd; 1]);
    let (received_bytes, mut received_fds) = {
        let message = recvmsg::<()>(
            stream.as_raw_fd(),
            &mut iov,
            Some(&mut cmsg_space),
            MsgFlags::empty(),
        )?;
        let mut received_fds = Vec::new();
        for control_message in message.cmsgs()? {
            if let ControlMessageOwned::ScmRights(fds) = control_message {
                received_fds.extend(
                    fds.into_iter()
                        .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) }),
                );
            }
        }
        (message.bytes, received_fds)
    };
    if received_bytes != 1 || marker[0] != FD_MARKER {
        bail!("invalid shared framebuffer descriptor marker");
    }
    if received_fds.len() != 1 {
        bail!("expected exactly one shared framebuffer descriptor");
    }
    Ok(received_fds.pop().unwrap())
}

/// Applies a logical damage rectangle to another framebuffer with identical
/// geometry, including its row stride.
pub fn copy_damage(
    source: &[u8],
    destination: &mut [u8],
    geometry: FrameGeometry,
    damage: Damage,
) -> Result<()> {
    let damage = damage.validate(geometry)?;
    if source.len() < geometry.buffer_len || destination.len() < geometry.buffer_len {
        bail!("framebuffer is shorter than its declared geometry");
    }
    let stride = usize::try_from(geometry.stride)?;
    let x = usize::try_from(damage.x)?
        .checked_mul(4)
        .ok_or_else(|| anyhow!("damage row offset overflow"))?;
    let row_len = usize::try_from(damage.width)?
        .checked_mul(4)
        .ok_or_else(|| anyhow!("damage row length overflow"))?;
    for y in damage.y..damage.y + damage.height {
        let row_start = usize::try_from(y)?
            .checked_mul(stride)
            .and_then(|offset| offset.checked_add(x))
            .ok_or_else(|| anyhow!("damage offset overflow"))?;
        let row_end = row_start + row_len;
        destination[row_start..row_end].copy_from_slice(&source[row_start..row_end]);
    }
    Ok(())
}

/// Copies a logical, landscape framebuffer into the portrait DRM backing store.
///
/// The Touch Bar connector exposes a portrait mode while clients naturally render
/// left-to-right. This is the same clockwise rotation used by the fallback Cairo
/// renderer. Pixels are XRGB8888 in native little-endian byte order.
pub fn copy_damage_rotated(
    source: &[u8],
    geometry: FrameGeometry,
    damage: Damage,
    destination: &mut [u8],
    destination_stride: usize,
) -> Result<()> {
    let damage = damage.validate(geometry)?;
    if source.len() < geometry.buffer_len {
        bail!("source framebuffer is shorter than its declared geometry");
    }
    let destination_height = usize::try_from(geometry.width)?;
    let required_destination_len = destination_stride
        .checked_mul(destination_height)
        .ok_or_else(|| anyhow!("rotated framebuffer size overflow"))?;
    let minimum_destination_stride = usize::try_from(geometry.height)?
        .checked_mul(4)
        .ok_or_else(|| anyhow!("rotated framebuffer stride overflow"))?;
    if destination_stride < minimum_destination_stride
        || destination.len() < required_destination_len
    {
        bail!("destination framebuffer is shorter than the rotated geometry");
    }

    let source_stride = usize::try_from(geometry.stride)?;
    let logical_height = usize::try_from(geometry.height)?;
    let x_end = damage.x + damage.width;
    let y_end = damage.y + damage.height;
    for y in damage.y..y_end {
        for x in damage.x..x_end {
            let source_offset = usize::try_from(y)? * source_stride + usize::try_from(x)? * 4;
            let destination_x = logical_height - 1 - usize::try_from(y)?;
            let destination_y = usize::try_from(x)?;
            let destination_offset = destination_y * destination_stride + destination_x * 4;
            destination[destination_offset..destination_offset + 4]
                .copy_from_slice(&source[source_offset..source_offset + 4]);
        }
    }
    Ok(())
}

pub fn rotated_damage(damage: Damage, geometry: FrameGeometry) -> Result<Damage> {
    let damage = damage.validate(geometry)?;
    Ok(Damage {
        x: geometry.height - damage.y - damage.height,
        y: damage.x,
        width: damage.height,
        height: damage.width,
    })
}

fn is_socket(file_type: FileType) -> bool {
    file_type.is_socket()
}

fn prepare_socket_path(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.exists() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
    }

    match fs::symlink_metadata(path) {
        Ok(metadata) if is_socket(metadata.file_type()) => fs::remove_file(path)
            .with_context(|| format!("failed to remove stale socket {}", path.display()))?,
        Ok(_) => bail!("refusing to replace non-socket path {}", path.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn set_socket_permissions(path: &Path) -> Result<()> {
    fs::set_permissions(path, Permissions::from_mode(0o660))?;
    if unsafe { libc::geteuid() } == 0 {
        let group =
            Group::from_name("video")?.ok_or_else(|| anyhow!("video group does not exist"))?;
        chown(path, None, Some(group.gid))?;
    }
    Ok(())
}

#[derive(Debug)]
struct QueuedMessage {
    bytes: Vec<u8>,
    written: usize,
    touch: Option<TouchEvent>,
}

impl QueuedMessage {
    fn release(release: FrameRelease) -> Self {
        Self {
            bytes: release.encode().to_vec(),
            written: 0,
            touch: None,
        }
    }

    fn touch(event: TouchEvent) -> Self {
        Self {
            bytes: event.encode().to_vec(),
            written: 0,
            touch: Some(event),
        }
    }
}

#[derive(Debug, Default)]
struct OutputQueue {
    messages: VecDeque<QueuedMessage>,
    touch_count: usize,
    release_count: usize,
}

impl OutputQueue {
    fn push_release(&mut self, release: FrameRelease) -> Result<()> {
        if self.release_count == BUFFER_COUNT {
            bail!("client submitted more frames than the buffer ownership limit");
        }
        self.messages.push_back(QueuedMessage::release(release));
        self.release_count += 1;
        Ok(())
    }

    fn push_touch(&mut self, event: TouchEvent) -> Result<()> {
        if let TouchEvent::Motion(contact) = event {
            if let Some(index) =
                self.messages
                    .iter()
                    .enumerate()
                    .rev()
                    .find_map(|(index, queued)| {
                        (queued.written == 0
                            && matches!(
                                queued.touch,
                                Some(TouchEvent::Motion(previous)) if previous.slot == contact.slot
                            ))
                        .then_some(index)
                    })
            {
                self.messages.remove(index);
                self.touch_count -= 1;
            }
        }

        if self.touch_count == MAX_QUEUED_TOUCH_EVENTS {
            if matches!(event, TouchEvent::Motion(_) | TouchEvent::Frame { .. }) {
                return Ok(());
            }
            if let Some(index) = self.messages.iter().position(|queued| {
                queued.written == 0 && matches!(queued.touch, Some(TouchEvent::Motion(_)))
            }) {
                self.messages.remove(index);
                self.touch_count -= 1;
            } else {
                bail!("input subscriber did not drain its bounded event queue");
            }
        }

        self.messages.push_back(QueuedMessage::touch(event));
        self.touch_count += 1;
        Ok(())
    }

    fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    fn flush(&mut self, stream: &mut UnixStream) -> Result<()> {
        while let Some(message) = self.messages.front_mut() {
            match stream.write(&message.bytes[message.written..]) {
                Ok(0) => bail!("framebuffer client disconnected while receiving an event"),
                Ok(written) => message.written += written,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error.into()),
            }
            if message.written == message.bytes.len() {
                if message.touch.is_some() {
                    self.touch_count -= 1;
                } else {
                    self.release_count -= 1;
                }
                self.messages.pop_front();
            }
        }
        Ok(())
    }
}

struct ServerConnection {
    stream: UnixStream,
    _fd: OwnedFd,
    map: Mmap,
    receive_buffer: Vec<u8>,
    output: OutputQueue,
    last_sequence: Option<u64>,
    active: bool,
    input_subscribed: bool,
}

impl ServerConnection {
    fn new(mut stream: UnixStream, geometry: FrameGeometry) -> Result<Self> {
        let (fd, map) = create_shared_memory(geometry)?;
        send_fd(&stream, fd.as_raw_fd())?;
        stream.write_all(&encode_hello(geometry)?)?;
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            _fd: fd,
            map,
            receive_buffer: Vec::with_capacity(FRAME_READY_LEN * BUFFER_COUNT),
            output: OutputQueue::default(),
            last_sequence: None,
            active: false,
            input_subscribed: false,
        })
    }

    fn queue_release(&mut self, release: FrameRelease) -> Result<()> {
        self.output.push_release(release)
    }

    fn flush_output(&mut self) -> Result<()> {
        self.output.flush(&mut self.stream)
    }
}

pub struct FramebufferServer {
    listener: std::os::unix::net::UnixListener,
    socket_path: PathBuf,
    geometry: FrameGeometry,
    connection: Option<ServerConnection>,
}

impl FramebufferServer {
    pub fn bind(path: impl AsRef<Path>, geometry: FrameGeometry) -> Result<Self> {
        let path = path.as_ref();
        prepare_socket_path(path)?;
        let listener = std::os::unix::net::UnixListener::bind(path)
            .with_context(|| format!("failed to bind {}", path.display()))?;
        set_socket_permissions(path)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            socket_path: path.to_owned(),
            geometry,
            connection: None,
        })
    }

    pub fn listener(&self) -> &std::os::unix::net::UnixListener {
        &self.listener
    }

    pub fn client(&self) -> Option<&UnixStream> {
        self.connection.as_ref().map(|client| &client.stream)
    }

    pub fn is_active(&self) -> bool {
        self.connection
            .as_ref()
            .is_some_and(|connection| connection.active)
    }

    pub fn wants_write(&self) -> bool {
        self.connection
            .as_ref()
            .is_some_and(|connection| !connection.output.is_empty())
    }

    pub fn queue_touch(&mut self, event: TouchEvent) -> Result<()> {
        let Some(connection) = self.connection.as_mut() else {
            return Ok(());
        };
        if !connection.input_subscribed || !connection.active {
            return Ok(());
        }
        connection.output.push_touch(event)?;
        connection.flush_output()
    }

    pub fn flush(&mut self) -> Result<()> {
        if let Some(connection) = self.connection.as_mut() {
            connection.flush_output()?;
        }
        Ok(())
    }

    pub fn disconnect(&mut self) -> bool {
        self.connection
            .take()
            .is_some_and(|connection| connection.active)
    }

    pub fn accept_latest(&mut self) -> Result<AcceptUpdate> {
        let mut latest = None;
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => latest = Some(ServerConnection::new(stream, self.geometry)?),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error.into()),
            }
        }

        if let Some(connection) = latest {
            let replaced_active_client = self.disconnect();
            self.connection = Some(connection);
            Ok(AcceptUpdate {
                accepted: true,
                replaced_active_client,
            })
        } else {
            Ok(AcceptUpdate::default())
        }
    }

    pub fn process<F>(&mut self, mut present: F) -> Result<ServerUpdate>
    where
        F: FnMut(&[u8], Damage) -> Result<()>,
    {
        let Some(mut connection) = self.connection.take() else {
            return Ok(ServerUpdate::default());
        };
        let mut update = ServerUpdate::default();
        let mut scratch = [0; 4096];

        loop {
            match connection.stream.read(&mut scratch) {
                Ok(0) => {
                    update.disconnected = connection.active;
                    return Ok(update);
                }
                Ok(read) => connection
                    .receive_buffer
                    .extend_from_slice(&scratch[..read]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error.into()),
            }
        }

        while connection.receive_buffer.len() >= FRAME_READY_LEN {
            if connection.receive_buffer[0] == INPUT_SUBSCRIPTION_KIND {
                if connection.receive_buffer[1] > 1 {
                    bail!("invalid input subscription value");
                }
                connection.input_subscribed = connection.receive_buffer[1] == 1;
                connection.receive_buffer.drain(..INPUT_SUBSCRIPTION_LEN);
                continue;
            }

            let message = FrameReady::decode(&connection.receive_buffer[..FRAME_READY_LEN])?;
            connection.receive_buffer.drain(..FRAME_READY_LEN);

            if message.buffer_index >= BUFFER_COUNT {
                bail!(
                    "client submitted invalid buffer index {}",
                    message.buffer_index
                );
            }
            if connection
                .last_sequence
                .is_some_and(|last| message.sequence <= last)
            {
                bail!("client submitted a non-increasing frame sequence");
            }
            let damage = message.damage.validate(self.geometry)?;
            connection.last_sequence = Some(message.sequence);
            let offset = message.buffer_index * self.geometry.buffer_len;
            let pixels = &connection.map[offset..offset + self.geometry.buffer_len];

            let presented = match present(pixels, damage) {
                Ok(()) => {
                    update.presented_frames += 1;
                    if !connection.active {
                        connection.active = true;
                        update.became_active = true;
                    }
                    true
                }
                Err(error) => {
                    update.rejected_frames += 1;
                    update.presentation_errors.push(error.to_string());
                    false
                }
            };
            connection.queue_release(FrameRelease {
                buffer_index: message.buffer_index,
                sequence: message.sequence,
                presented,
            })?;
        }

        connection.flush_output()?;
        self.connection = Some(connection);
        Ok(update)
    }
}

impl Drop for FramebufferServer {
    fn drop(&mut self) {
        if let Ok(metadata) = fs::symlink_metadata(&self.socket_path) {
            if metadata.file_type().is_socket() {
                let _ = fs::remove_file(&self.socket_path);
            }
        }
    }
}

pub struct FrameClient {
    stream: UnixStream,
    map: MmapMut,
    geometry: FrameGeometry,
    available: VecDeque<usize>,
    acquired: [bool; BUFFER_COUNT],
    in_flight: [Option<u64>; BUFFER_COUNT],
    pending_events: VecDeque<ServerEvent>,
}

impl FrameClient {
    pub fn connect(path: impl AsRef<Path>) -> Result<Self> {
        let mut stream = UnixStream::connect(path.as_ref())
            .with_context(|| format!("failed to connect to {}", path.as_ref().display()))?;
        let fd = receive_fd(&stream)?;
        let mut hello = [0; HELLO_LEN];
        stream.read_exact(&mut hello)?;
        let geometry = decode_hello(&hello)?;
        let map = unsafe { MmapOptions::new().len(geometry.total_len()?).map_mut(&fd)? };
        Ok(Self {
            stream,
            map,
            geometry,
            available: (0..BUFFER_COUNT).collect(),
            acquired: [false; BUFFER_COUNT],
            in_flight: [None; BUFFER_COUNT],
            pending_events: VecDeque::new(),
        })
    }

    pub fn geometry(&self) -> FrameGeometry {
        self.geometry
    }

    pub fn pending_frames(&self) -> usize {
        self.in_flight
            .iter()
            .filter(|sequence| sequence.is_some())
            .count()
    }

    pub fn subscribe_input(&mut self) -> Result<()> {
        self.set_input_subscription(true)
    }

    pub fn set_input_subscription(&mut self, subscribed: bool) -> Result<()> {
        let mut bytes = [0; INPUT_SUBSCRIPTION_LEN];
        bytes[0] = INPUT_SUBSCRIPTION_KIND;
        bytes[1] = u8::from(subscribed);
        self.stream.write_all(&bytes)?;
        Ok(())
    }

    pub fn acquire_buffer(&mut self) -> Result<usize> {
        loop {
            if let Some(index) = self.available.pop_front() {
                self.acquired[index] = true;
                return Ok(index);
            }
            self.receive_release()?;
        }
    }

    pub fn buffer_mut(&mut self, index: usize) -> Result<&mut [u8]> {
        if index >= BUFFER_COUNT || !self.acquired[index] {
            bail!("buffer {index} is not acquired by the client");
        }
        let offset = index * self.geometry.buffer_len;
        Ok(&mut self.map[offset..offset + self.geometry.buffer_len])
    }

    pub fn submit(&mut self, index: usize, sequence: u64, damage: Damage) -> Result<()> {
        if index >= BUFFER_COUNT || !self.acquired[index] {
            bail!("buffer {index} is not acquired by the client");
        }
        if self
            .in_flight
            .iter()
            .flatten()
            .any(|pending| *pending == sequence)
        {
            bail!("frame sequence {sequence} is already in flight");
        }
        let message = FrameReady {
            buffer_index: index,
            sequence,
            damage: damage.validate(self.geometry)?,
        };
        self.stream.write_all(&message.encode())?;
        self.acquired[index] = false;
        self.in_flight[index] = Some(sequence);
        Ok(())
    }

    fn apply_release(&mut self, release: FrameRelease) -> Result<()> {
        if release.buffer_index >= BUFFER_COUNT {
            bail!(
                "server released invalid buffer index {}",
                release.buffer_index
            );
        }
        if self.in_flight[release.buffer_index] != Some(release.sequence) {
            bail!("server released a buffer with an unexpected sequence");
        }
        self.in_flight[release.buffer_index] = None;
        self.available.push_back(release.buffer_index);
        Ok(())
    }

    fn read_event(&mut self) -> Result<ServerEvent> {
        let mut kind = [0];
        self.stream.read_exact(&mut kind)?;
        match kind[0] {
            FRAME_RELEASE_KIND => {
                let mut bytes = [0; FRAME_RELEASE_LEN];
                bytes[0] = kind[0];
                self.stream.read_exact(&mut bytes[1..])?;
                let release = FrameRelease::decode(&bytes)?;
                self.apply_release(release)?;
                Ok(ServerEvent::FrameReleased(release))
            }
            TOUCH_DOWN_KIND | TOUCH_MOTION_KIND | TOUCH_UP_KIND | TOUCH_CANCEL_KIND
            | TOUCH_FRAME_KIND => {
                let mut bytes = [0; TOUCH_EVENT_LEN];
                bytes[0] = kind[0];
                self.stream.read_exact(&mut bytes[1..])?;
                Ok(ServerEvent::Touch(TouchEvent::decode(&bytes)?))
            }
            kind => bail!("server sent unknown event kind {kind}"),
        }
    }

    pub fn receive_event(&mut self) -> Result<ServerEvent> {
        if let Some(event) = self.pending_events.pop_front() {
            return Ok(event);
        }
        self.read_event()
    }

    pub fn receive_release(&mut self) -> Result<FrameRelease> {
        if let Some(index) = self
            .pending_events
            .iter()
            .position(|event| matches!(event, ServerEvent::FrameReleased(_)))
        {
            let Some(ServerEvent::FrameReleased(release)) = self.pending_events.remove(index)
            else {
                unreachable!();
            };
            return Ok(release);
        }

        loop {
            match self.read_event()? {
                ServerEvent::FrameReleased(release) => return Ok(release),
                event @ ServerEvent::Touch(_) => self.pending_events.push_back(event),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{thread, time::Duration};

    fn test_socket(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("qdfr-{name}-{}.sock", std::process::id()))
    }

    #[test]
    fn geometry_is_aligned_and_damage_is_bounded() {
        let geometry = FrameGeometry::new(2170, 60).unwrap();
        assert_eq!(geometry.stride, 8704);
        assert_eq!(geometry.buffer_len, 522_240);
        assert!(Damage::full(geometry).validate(geometry).is_ok());
        assert!(Damage {
            x: 2169,
            y: 0,
            width: 2,
            height: 1,
        }
        .validate(geometry)
        .is_err());
    }

    #[test]
    fn handshake_round_trip_preserves_geometry() {
        let geometry = FrameGeometry::new(2008, 60).unwrap();
        assert_eq!(
            decode_hello(&encode_hello(geometry).unwrap()).unwrap(),
            geometry
        );
    }

    #[test]
    fn touch_events_round_trip_with_optional_contact_data() {
        let events = [
            TouchEvent::Down(TouchContact {
                slot: 7,
                x: 123.5,
                y: 42.25,
                pressure: Some(0.75),
                major: Some(12.0),
                minor: None,
                timestamp_usec: 9_876_543,
            }),
            TouchEvent::Motion(TouchContact {
                slot: 7,
                x: 130.0,
                y: 43.0,
                pressure: None,
                major: None,
                minor: None,
                timestamp_usec: 9_876_600,
            }),
            TouchEvent::Up {
                slot: 7,
                timestamp_usec: 9_876_700,
            },
            TouchEvent::Cancel {
                timestamp_usec: 9_876_800,
            },
            TouchEvent::Frame {
                timestamp_usec: 9_876_900,
            },
        ];
        for event in events {
            assert_eq!(TouchEvent::decode(&event.encode()).unwrap(), event);
        }
    }

    #[test]
    fn pending_motion_is_coalesced_and_touch_queue_is_bounded() {
        let mut queue = OutputQueue::default();
        let motion = |slot, x| {
            TouchEvent::Motion(TouchContact {
                slot,
                x,
                y: 1.0,
                pressure: None,
                major: None,
                minor: None,
                timestamp_usec: x as u64,
            })
        };

        queue.push_touch(motion(1, 1.0)).unwrap();
        queue.push_touch(motion(1, 2.0)).unwrap();
        assert_eq!(queue.touch_count, 1);
        assert!(matches!(
            queue.messages.front().and_then(|message| message.touch),
            Some(TouchEvent::Motion(contact)) if contact.x == 2.0
        ));

        for slot in 2..=MAX_QUEUED_TOUCH_EVENTS as u32 {
            queue.push_touch(motion(slot, slot as f32)).unwrap();
        }
        assert_eq!(queue.touch_count, MAX_QUEUED_TOUCH_EVENTS);
        queue
            .push_touch(TouchEvent::Down(TouchContact {
                slot: 100,
                x: 5.0,
                y: 5.0,
                pressure: None,
                major: None,
                minor: None,
                timestamp_usec: 100,
            }))
            .unwrap();
        assert_eq!(queue.touch_count, MAX_QUEUED_TOUCH_EVENTS);
    }

    #[test]
    fn damaged_pixels_are_rotated_clockwise() {
        let geometry = FrameGeometry::new(3, 2).unwrap();
        let mut source = vec![0; geometry.buffer_len];
        for (x, y, value) in [
            (0, 0, 1_u8),
            (1, 0, 2),
            (2, 0, 3),
            (0, 1, 4),
            (1, 1, 5),
            (2, 1, 6),
        ] {
            let offset = y * geometry.stride as usize + x * 4;
            source[offset..offset + 4].fill(value);
        }
        let mut destination = vec![0; 3 * 8];

        copy_damage_rotated(
            &source,
            geometry,
            Damage::full(geometry),
            &mut destination,
            8,
        )
        .unwrap();

        let values: Vec<_> = destination.iter().step_by(4).copied().collect();
        assert_eq!(values, vec![4, 1, 5, 2, 6, 3]);
        assert_eq!(
            rotated_damage(
                Damage {
                    x: 1,
                    y: 0,
                    width: 2,
                    height: 1,
                },
                geometry,
            )
            .unwrap(),
            Damage {
                x: 1,
                y: 1,
                width: 1,
                height: 2,
            }
        );
    }

    #[test]
    fn logical_damage_updates_only_the_cached_rows_and_columns() {
        let geometry = FrameGeometry {
            width: 3,
            height: 2,
            stride: 16,
            buffer_len: 32,
        };
        let source: Vec<u8> = (0_u8..32).collect();
        let mut destination = vec![0xaa; 32];

        copy_damage(
            &source,
            &mut destination,
            geometry,
            Damage {
                x: 1,
                y: 0,
                width: 2,
                height: 2,
            },
        )
        .unwrap();

        assert_eq!(&destination[0..4], &[0xaa; 4]);
        assert_eq!(&destination[4..12], &source[4..12]);
        assert_eq!(&destination[12..20], &[0xaa; 8]);
        assert_eq!(&destination[20..28], &source[20..28]);
        assert_eq!(&destination[28..32], &[0xaa; 4]);
    }

    #[test]
    fn client_and_server_transfer_and_release_three_buffers() {
        let path = test_socket("transfer");
        let geometry = FrameGeometry::new(64, 8).unwrap();
        let mut server = FramebufferServer::bind(&path, geometry).unwrap();
        let client_path = path.clone();
        let client_thread = thread::spawn(move || FrameClient::connect(client_path).unwrap());

        let accepted = loop {
            let update = server.accept_latest().unwrap();
            if update.accepted {
                break update;
            }
            thread::sleep(Duration::from_millis(1));
        };
        assert!(!accepted.replaced_active_client);
        let mut client = client_thread.join().unwrap();

        for sequence in 1..=BUFFER_COUNT as u64 {
            let index = client.acquire_buffer().unwrap();
            client.buffer_mut(index).unwrap().fill(sequence as u8);
            client
                .submit(index, sequence, Damage::full(geometry))
                .unwrap();
        }

        let update = loop {
            let update = server
                .process(|pixels, damage| {
                    assert_eq!(damage, Damage::full(geometry));
                    assert!((1..=3).contains(&pixels[0]));
                    assert!(pixels.iter().all(|byte| *byte == pixels[0]));
                    Ok(())
                })
                .unwrap();
            if update.presented_frames == BUFFER_COUNT {
                break update;
            }
            thread::sleep(Duration::from_millis(1));
        };
        assert!(update.became_active);

        let mut released = Vec::new();
        while client.pending_frames() > 0 {
            released.push(client.receive_release().unwrap().sequence);
        }
        assert_eq!(released, vec![1, 2, 3]);
        drop(client);
        drop(server);
        assert!(!path.exists());
    }

    #[test]
    fn receive_release_preserves_an_interleaved_touch_event() {
        let path = test_socket("touch-demultiplex");
        let geometry = FrameGeometry::new(64, 8).unwrap();
        let mut server = FramebufferServer::bind(&path, geometry).unwrap();
        let client_path = path.clone();
        let client_thread = thread::spawn(move || {
            let mut client = FrameClient::connect(client_path).unwrap();
            client.subscribe_input().unwrap();
            client
        });

        while !server.accept_latest().unwrap().accepted {
            thread::sleep(Duration::from_millis(1));
        }
        let mut client = client_thread.join().unwrap();
        while !server
            .connection
            .as_ref()
            .is_some_and(|connection| connection.input_subscribed)
        {
            server.process(|_, _| Ok(())).unwrap();
            thread::sleep(Duration::from_millis(1));
        }

        server.connection.as_mut().unwrap().active = true;
        let touch = TouchEvent::Down(TouchContact {
            slot: 2,
            x: 20.0,
            y: 4.0,
            pressure: None,
            major: None,
            minor: None,
            timestamp_usec: 1234,
        });
        server.queue_touch(touch).unwrap();

        let index = client.acquire_buffer().unwrap();
        client.submit(index, 1, Damage::full(geometry)).unwrap();
        while server.process(|_, _| Ok(())).unwrap().presented_frames == 0 {
            thread::sleep(Duration::from_millis(1));
        }

        assert_eq!(client.receive_release().unwrap().sequence, 1);
        assert_eq!(client.receive_event().unwrap(), ServerEvent::Touch(touch));
    }
}
