//! Device ioctls and the virtual keyboard, behind a trait so the event loop
//! can run against fake devices in tests.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::mem::size_of;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use crate::machine::key_allowed;

pub const KEY_FN: u16 = 0x1d0;
const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const KEY_MAX: usize = 0x2ff;

pub trait Kernel {
    /// Make (or confirm) this open file description DRM master.
    fn set_master(&self, card: BorrowedFd) -> io::Result<()>;
    fn drop_master(&self, card: BorrowedFd) -> io::Result<()>;
    /// `EVIOCREVOKE`: every fd sharing this open file description goes dead.
    fn revoke(&self, evdev: BorrowedFd) -> io::Result<()>;
    /// Whether `code` is down right now (`EVIOCGKEY`).
    fn key_down(&self, evdev: BorrowedFd, code: u16) -> io::Result<bool>;
    /// Press or release a key on the virtual keyboard.
    fn emit(&mut self, code: u16, pressed: bool) -> io::Result<()>;
}

mod ioctl {
    nix::ioctl_none!(drm_set_master, b'd', 0x1e);
    nix::ioctl_none!(drm_drop_master, b'd', 0x1f);
    nix::ioctl_write_int!(eviocrevoke, b'E', 0x91);
    nix::ioctl_read_buf!(eviocgkey, b'E', 0x18, u8);
    nix::ioctl_write_int!(ui_set_evbit, b'U', 100);
    nix::ioctl_write_int!(ui_set_keybit, b'U', 101);
    nix::ioctl_write_ptr!(ui_dev_setup, b'U', 3, libc::uinput_setup);
    nix::ioctl_none!(ui_dev_create, b'U', 1);
}

/// The real thing: ioctls and a uinput device that lives as long as this.
pub struct Linux {
    uinput: File,
}

impl Linux {
    pub fn new(uinput: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(uinput)?;
        let fd = file.as_raw_fd();
        let mut setup: libc::uinput_setup = unsafe { std::mem::zeroed() };
        setup.id = libc::input_id {
            bustype: 0x19, // BUS_HOST
            vendor: 0x1209,
            product: 0x316e,
            version: 1,
        };
        for (dst, src) in setup
            .name
            .iter_mut()
            .zip(b"Dynamic Function Row Virtual Input Device")
        {
            *dst = *src as libc::c_char;
        }
        // SAFETY: fd is an open uinput device; setup is a valid struct.
        unsafe {
            ioctl::ui_set_evbit(fd, EV_KEY.into())?;
            for code in (1..=KEY_MAX as u16).filter(|&c| key_allowed(c)) {
                ioctl::ui_set_keybit(fd, code.into())?;
            }
            ioctl::ui_dev_setup(fd, &setup)?;
            ioctl::ui_dev_create(fd)?;
        }
        Ok(Linux { uinput: file })
    }
}

fn event(kind: u16, code: u16, value: i32) -> libc::input_event {
    libc::input_event {
        time: libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        },
        type_: kind,
        code,
        value,
    }
}

impl Kernel for Linux {
    fn set_master(&self, card: BorrowedFd) -> io::Result<()> {
        // SAFETY: plain ioctl without arguments.
        unsafe { ioctl::drm_set_master(card.as_raw_fd()) }?;
        Ok(())
    }

    fn drop_master(&self, card: BorrowedFd) -> io::Result<()> {
        // SAFETY: plain ioctl without arguments.
        unsafe { ioctl::drm_drop_master(card.as_raw_fd()) }?;
        Ok(())
    }

    fn revoke(&self, evdev: BorrowedFd) -> io::Result<()> {
        // SAFETY: EVIOCREVOKE takes the value 0.
        unsafe { ioctl::eviocrevoke(evdev.as_raw_fd(), 0) }?;
        Ok(())
    }

    fn key_down(&self, evdev: BorrowedFd, code: u16) -> io::Result<bool> {
        let mut bits = [0u8; KEY_MAX / 8 + 1];
        // SAFETY: the buffer covers KEY_MAX bits.
        unsafe { ioctl::eviocgkey(evdev.as_raw_fd(), &mut bits) }?;
        Ok(bits[code as usize / 8] & (1 << (code % 8)) != 0)
    }

    fn emit(&mut self, code: u16, pressed: bool) -> io::Result<()> {
        let events = [event(EV_KEY, code, pressed.into()), event(EV_SYN, 0, 0)];
        // SAFETY: input_event is plain old data.
        let bytes = unsafe {
            std::slice::from_raw_parts(
                events.as_ptr().cast::<u8>(),
                size_of::<libc::input_event>() * events.len(),
            )
        };
        self.uinput.write_all(bytes)
    }
}
