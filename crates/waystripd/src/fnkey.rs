//! Fn state of the internal keyboard, read while the display is active only.
//!
//! The evdev nodes are opened read-only and not grabbed. Only `KEY_FN` is
//! looked at; no other key is kept, logged or forwarded.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::mem::size_of;
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;

use crate::devices::{read_trimmed, Paths};
use crate::kernel::{Kernel, KEY_FN};

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const SYN_DROPPED: u16 = 3;

/// Whether a sysfs `capabilities/key` bitmap (hex words of `unsigned long`,
/// most significant first) has `code`.
pub fn has_key(bitmap: &str, code: u16) -> bool {
    let bits = usize::BITS as usize;
    let word = bitmap.split_whitespace().rev().nth(code as usize / bits);
    word.and_then(|w| usize::from_str_radix(w, 16).ok())
        .is_some_and(|w| w & (1 << (code as usize % bits)) != 0)
}

/// `ID_SEAT` from udev's database for a device number like `13:64`.
fn seat(paths: &Paths, devnum: &str) -> String {
    std::fs::read_to_string(paths.udev_data.join(format!("c{devnum}")))
        .ok()
        .and_then(|db| {
            db.lines()
                .find_map(|l| l.strip_prefix("E:ID_SEAT=").map(str::to_owned))
        })
        .unwrap_or_else(|| "seat0".into())
}

/// Event nodes of Apple keyboards on seat0 that have an Fn key.
fn candidates(paths: &Paths) -> Vec<String> {
    let Ok(dir) = std::fs::read_dir(paths.sysfs.join("class/input")) else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|e| e.file_name().into_string().ok().map(|n| (n, e.path())))
        .filter(|(name, sys)| {
            let dev = sys.join("device");
            name.starts_with("event")
                && read_trimmed(dev.join("id/vendor")).as_deref() == Some("05ac")
                && !read_trimmed(dev.join("name"))
                    .unwrap_or_default()
                    .contains("Touch Bar")
                && read_trimmed(dev.join("capabilities/key")).is_some_and(|k| has_key(&k, KEY_FN))
                && read_trimmed(sys.join("dev")).is_some_and(|n| seat(paths, &n) == "seat0")
        })
        .map(|(name, _)| name)
        .collect()
}

struct Keyboard {
    name: String,
    file: File,
    pressed: bool,
}

#[derive(Default)]
pub struct FnWatch {
    keyboards: BTreeMap<u64, Keyboard>,
    next: u64,
    active: bool,
}

impl FnWatch {
    pub fn active(&self) -> bool {
        self.active
    }

    pub fn pressed(&self) -> bool {
        self.keyboards.values().any(|k| k.pressed)
    }

    /// Start watching, or pick up hotplugged keyboards. Returns the new
    /// keyboards' ids and fds for the event loop.
    pub fn scan(&mut self, paths: &Paths, kernel: &dyn Kernel) -> Vec<(u64, RawFd)> {
        self.active = true;
        let mut added = Vec::new();
        for name in candidates(paths) {
            if self.keyboards.values().any(|k| k.name == name) {
                continue;
            }
            let file = match OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOCTTY)
                .open(paths.dev.join("input").join(&name))
            {
                Ok(file) => file,
                Err(e) => {
                    eprintln!("can't read Fn from {name}: {e}");
                    continue;
                }
            };
            let pressed = kernel.key_down(file.as_fd(), KEY_FN).unwrap_or(false);
            let id = self.next;
            self.next += 1;
            added.push((id, file.as_raw_fd()));
            self.keyboards.insert(
                id,
                Keyboard {
                    name,
                    file,
                    pressed,
                },
            );
        }
        added
    }

    pub fn stop(&mut self) {
        self.active = false;
        self.keyboards.clear();
    }

    /// Drain one keyboard. Returns false if it's gone (and closed).
    pub fn read(&mut self, id: u64, kernel: &dyn Kernel) -> bool {
        let Some(keyboard) = self.keyboards.get_mut(&id) else {
            return false;
        };
        let size = size_of::<libc::input_event>();
        let mut buf = vec![0u8; size * 64];
        loop {
            match keyboard.file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    for chunk in buf[..n - n % size].chunks_exact(size) {
                        // SAFETY: input_event is plain old data of this size.
                        let ev: libc::input_event =
                            unsafe { std::ptr::read_unaligned(chunk.as_ptr().cast()) };
                        if ev.type_ == EV_KEY && ev.code == KEY_FN {
                            keyboard.pressed = ev.value != 0;
                        } else if ev.type_ == EV_SYN && ev.code == SYN_DROPPED {
                            keyboard.pressed = kernel
                                .key_down(keyboard.file.as_fd(), KEY_FN)
                                .unwrap_or(false);
                        }
                    }
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return true,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        self.keyboards.remove(&id);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fn_bit_in_sysfs_bitmap() {
        // The T2 internal keyboard, as read from sysfs.
        let kbd = "10000 0 0 0 101007b02011007 ff9f217ac14057ff ffbeffdfffefffff fffffffffffffffe";
        assert!(has_key(kbd, KEY_FN));
        assert!(has_key(kbd, 30));
        // Its trackpad has no Fn.
        assert!(!has_key("e520 10000 0 0 0 0", KEY_FN));
        assert!(!has_key("", KEY_FN));
    }
}
