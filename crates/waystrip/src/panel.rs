//! The Touch Bar's scanout buffer: a portrait XRGB8888 dumb buffer on the DRM
//! fd from `waystripd`, updated in place and flushed with DIRTYFB, as tiny-dfr did
//! (appletbdrm is a shmem USB display; DIRTYFB sends the damaged region).
//!
//! In fake-device mode (tests) the "card" is a memfd with the same layout.

use std::num::NonZeroUsize;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::ptr::NonNull;

use anyhow::{anyhow, bail, Context, Result};
use drm::buffer::{Buffer, DrmFourcc};
use drm::control::{
    atomic, connector, dumbbuffer::DumbBuffer, framebuffer, property, AtomicCommitFlags, ClipRect,
    Device as ControlDevice, ResourceHandle,
};
use drm::{ClientCapability, Device as DrmDevice};
use nix::sys::mman::{mmap, munmap, MapFlags, ProtFlags};

use crate::rotate::{copy_rotated, Rect};

/// Panel rows of the fake device, in pixels (like the 64-wide dumb buffer).
pub const FAKE_PITCH: usize = 64;
pub const FAKE_SIZE: (usize, usize) = (2008, 60);

/// The kernel refuses more than 256 clips; past a few, one bounding rectangle
/// is as good.
const MAX_CLIPS: usize = 16;

struct Card(OwnedFd);

impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl DrmDevice for Card {}
impl ControlDevice for Card {}

enum Kind {
    Drm {
        card: Card,
        fb: framebuffer::Handle,
        db: Option<DumbBuffer>,
    },
    Fake(#[allow(dead_code)] OwnedFd),
}

pub struct Panel {
    kind: Kind,
    map: NonNull<u32>,
    map_len: usize,
    /// Row length of the portrait buffer, in pixels.
    pitch: usize,
    /// Landscape size, as clients see it.
    pub size: (usize, usize),
}

impl Drop for Panel {
    fn drop(&mut self) {
        // SAFETY: map/map_len come from our own successful mmap.
        let _ = unsafe { munmap(self.map.cast(), self.map_len) };
        if let Kind::Drm { card, fb, db } = &mut self.kind {
            // Fails after a revoke, which is fine: the kernel cleans up on close.
            let _ = card.destroy_framebuffer(*fb);
            if let Some(db) = db.take() {
                let _ = card.destroy_dumb_buffer(db);
            }
        }
    }
}

fn find_prop<T: ResourceHandle>(card: &Card, handle: T, name: &str) -> Result<property::Handle> {
    let props = card.get_properties(handle)?;
    for &id in props.as_props_and_values().0 {
        if card.get_property(id)?.name().to_str()? == name {
            return Ok(id);
        }
    }
    Err(anyhow!("property {name} not found"))
}

fn map(fd: BorrowedFd, len: usize, offset: i64) -> Result<NonNull<u32>> {
    let len = NonZeroUsize::new(len).context("empty buffer")?;
    // SAFETY: a fresh shared mapping of a buffer object we keep alive.
    let ptr = unsafe {
        mmap(
            None,
            len,
            ProtFlags::PROT_READ | ProtFlags::PROT_WRITE,
            MapFlags::MAP_SHARED,
            fd,
            offset,
        )?
    };
    Ok(ptr.cast())
}

impl Panel {
    pub fn open_drm(fd: OwnedFd) -> Result<Panel> {
        let card = Card(fd);
        card.set_client_capability(ClientCapability::UniversalPlanes, true)?;
        card.set_client_capability(ClientCapability::Atomic, true)?;
        let resources = card.resource_handles()?;
        let connector = resources
            .connectors()
            .iter()
            .filter_map(|&handle| card.get_connector(handle, true).ok())
            .find(|info| info.state() == connector::State::Connected)
            .context("no connected connector")?;
        let mode = *connector.modes().first().context("no modes")?;
        let (width, height) = mode.size();
        if height <= width {
            bail!("mode {width}x{height} is not a portrait Touch Bar");
        }
        let crtc = *resources.crtcs().first().context("no CRTC")?;
        let plane = *card.plane_handles()?.first().context("no plane")?;
        let db = card.create_dumb_buffer(
            ((width as u32).next_multiple_of(64), height as u32),
            DrmFourcc::Xrgb8888,
            32,
        )?;
        let fb = card.add_framebuffer(&db, 24, 32)?;
        let pitch = db.pitch() as usize;
        let offset = drm_ffi::mode::dumbbuffer::map(card.as_fd(), db.handle().into(), 0, 0)?.offset;
        let map_len = pitch * height as usize;
        let mut panel = Panel {
            map: map(card.as_fd(), map_len, offset as i64)?,
            map_len,
            pitch: pitch / 4,
            size: (height as usize, width as usize),
            kind: Kind::Drm {
                card,
                fb,
                db: Some(db),
            },
        };
        panel.pixels().fill(0);
        let Kind::Drm { card, .. } = &panel.kind else {
            unreachable!()
        };

        let mut request = atomic::AtomicModeReq::new();
        let conn = connector.handle();
        request.add_property(
            conn,
            find_prop(card, conn, "CRTC_ID")?,
            property::Value::CRTC(Some(crtc)),
        );
        let blob = card.create_property_blob(&mode)?;
        request.add_property(crtc, find_prop(card, crtc, "MODE_ID")?, blob);
        request.add_property(
            crtc,
            find_prop(card, crtc, "ACTIVE")?,
            property::Value::Boolean(true),
        );
        let plane_props = [
            ("FB_ID", property::Value::Framebuffer(Some(fb))),
            ("CRTC_ID", property::Value::CRTC(Some(crtc))),
            ("SRC_X", property::Value::UnsignedRange(0)),
            ("SRC_Y", property::Value::UnsignedRange(0)),
            (
                "SRC_W",
                property::Value::UnsignedRange((width as u64) << 16),
            ),
            (
                "SRC_H",
                property::Value::UnsignedRange((height as u64) << 16),
            ),
            ("CRTC_X", property::Value::SignedRange(0)),
            ("CRTC_Y", property::Value::SignedRange(0)),
            ("CRTC_W", property::Value::UnsignedRange(width as u64)),
            ("CRTC_H", property::Value::UnsignedRange(height as u64)),
        ];
        for (name, value) in plane_props {
            request.add_property(plane, find_prop(card, plane, name)?, value);
        }
        card.atomic_commit(AtomicCommitFlags::ALLOW_MODESET, request)?;
        tracing::info!("display: {width}x{height} panel, pitch {pitch}");
        Ok(panel)
    }

    pub fn open_fake(fd: OwnedFd) -> Result<Panel> {
        let (width, height) = FAKE_SIZE;
        let len = FAKE_PITCH * 4 * width;
        let actual = nix::sys::stat::fstat(fd.as_raw_fd())?.st_size as usize;
        if actual < len {
            bail!("fake display fd holds {actual} bytes, need {len}");
        }
        let map = map(fd.as_fd(), len, 0)?;
        Ok(Panel {
            kind: Kind::Fake(fd),
            map,
            map_len: len,
            pitch: FAKE_PITCH,
            size: (width, height),
        })
    }

    fn pixels(&mut self) -> &mut [u32] {
        // SAFETY: the mapping is ours, writable and map_len bytes long.
        unsafe { std::slice::from_raw_parts_mut(self.map.as_ptr(), self.map_len / 4) }
    }

    /// Copies the damaged parts of a landscape frame and flushes them. An
    /// error means the device is unusable (often: revoked) and must be dropped.
    pub fn present(&mut self, frame: &[u32], stride: usize, damage: &[Rect]) -> Result<()> {
        let (width, height) = self.size;
        let pitch = self.pitch;
        let mut clips = Vec::with_capacity(damage.len());
        for rect in damage.iter().filter_map(|r| r.clamp(width, height)) {
            copy_rotated(frame, stride, height, rect, self.pixels(), pitch);
            let r = rect.rotated(height);
            clips.push(ClipRect::new(
                r.x as u16,
                r.y as u16,
                (r.x + r.w) as u16,
                (r.y + r.h) as u16,
            ));
        }
        if clips.len() > MAX_CLIPS {
            let bound = |pick: fn(ClipRect) -> u16| clips.iter().copied().map(pick);
            clips = vec![ClipRect::new(
                bound(ClipRect::x1).min().unwrap_or(0),
                bound(ClipRect::y1).min().unwrap_or(0),
                bound(ClipRect::x2).max().unwrap_or(0),
                bound(ClipRect::y2).max().unwrap_or(0),
            )];
        }
        if let Kind::Drm { card, fb, .. } = &self.kind {
            if !clips.is_empty() {
                card.dirty_framebuffer(*fb, &clips)?;
            }
        }
        Ok(())
    }
}
