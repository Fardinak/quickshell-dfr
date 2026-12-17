//! Finding and opening the Touch Bar's devices through sysfs.
//!
//! Everything is found from the USB device 05ac:8302, never by number: each
//! switch to display mode creates a new DRM card.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use waystrip_proto::BacklightLevel;

use crate::kernel::Kernel;

pub const TOUCH_NAME: &str = "Apple Inc. Touch Bar Display Touchpad";

#[derive(Debug, Clone)]
pub struct Paths {
    pub sysfs: PathBuf,
    pub dev: PathBuf,
    pub udev_data: PathBuf,
}

impl Default for Paths {
    fn default() -> Self {
        Paths {
            sysfs: "/sys".into(),
            dev: "/dev".into(),
            udev_data: "/run/udev/data".into(),
        }
    }
}

pub fn read_trimmed(path: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_owned())
}

fn entries(dir: impl AsRef<Path>) -> impl Iterator<Item = (String, PathBuf)> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| Some((e.file_name().into_string().ok()?, e.path())))
}

/// The Touch Bar's USB device, resolved to its real sysfs path.
pub fn find_usb(paths: &Paths) -> Option<PathBuf> {
    entries(paths.sysfs.join("bus/usb/devices"))
        .find(|(_, dev)| {
            read_trimmed(dev.join("idVendor")).as_deref() == Some("05ac")
                && read_trimmed(dev.join("idProduct")).as_deref() == Some("8302")
        })
        .and_then(|(_, dev)| dev.canonicalize().ok())
}

/// The active USB configuration, `None` without a Touch Bar.
///
/// Read from the interface names (`5-6:2.1` is interface 1 of configuration
/// 2) rather than `bConfigurationValue`, whose read takes the USB device lock
/// and so blocks for as long as a mode switch is stuck in the kernel.
pub fn read_config(paths: &Paths) -> Option<u8> {
    let usb = find_usb(paths)?;
    let prefix = format!("{}:", usb.file_name()?.to_str()?);
    let config = entries(&usb)
        .filter_map(|(name, _)| {
            let (config, _) = name.strip_prefix(&prefix)?.split_once('.')?;
            config.parse().ok()
        })
        .next();
    Some(config.unwrap_or(0))
}

fn driver(dir: &Path) -> Option<String> {
    let link = fs::read_link(dir.join("driver")).ok()?;
    Some(link.file_name()?.to_str()?.to_owned())
}

/// `card*` under the interface bound to appletbdrm.
fn find_card(usb: &Path) -> Option<(String, PathBuf)> {
    entries(usb)
        .filter(|(name, iface)| {
            name.contains(':') && driver(iface).as_deref() == Some("appletbdrm")
        })
        .flat_map(|(_, iface)| entries(iface.join("drm")))
        .find(|(name, _)| {
            name.strip_prefix("card")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
}

fn find_touch(paths: &Paths, usb: &Path) -> Option<(String, PathBuf)> {
    entries(paths.sysfs.join("class/input"))
        .filter(|(name, _)| name.starts_with("event"))
        .filter_map(|(name, link)| Some((name, link.canonicalize().ok()?)))
        .find(|(_, real)| {
            real.starts_with(usb)
                && read_trimmed(real.join("device/name")).as_deref() == Some(TOUCH_NAME)
        })
}

/// The card and touch device while handed over. Our fds share their open file
/// descriptions with the client's, which is what makes revoking work.
#[derive(Debug)]
pub struct Held {
    pub card: OwnedFd,
    pub touch: OwnedFd,
    card_sys: PathBuf,
    touch_sys: PathBuf,
}

impl Held {
    pub fn present(&self) -> bool {
        self.card_sys.exists() && self.touch_sys.exists()
    }

    /// Drop DRM master, revoke the touch fd, close both.
    pub fn revoke(self, kernel: &dyn Kernel) {
        if let Err(e) = kernel.drop_master(self.card.as_fd()) {
            if e.raw_os_error() != Some(libc::ENODEV) {
                eprintln!("dropping DRM master failed: {e}");
            }
        }
        if let Err(e) = kernel.revoke(self.touch.as_fd()) {
            if e.raw_os_error() != Some(libc::ENODEV) {
                eprintln!("revoking the touch device failed: {e}");
            }
        }
    }
}

#[derive(Debug)]
pub enum Open {
    Ok(Held),
    NotYet(&'static str),
    Failed(String),
}

fn open_node(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(path)
}

pub fn open(paths: &Paths, kernel: &dyn Kernel) -> Open {
    let Some(usb) = find_usb(paths) else {
        return Open::NotYet("Touch Bar USB device");
    };
    let Some((card_name, card_sys)) = find_card(&usb) else {
        return Open::NotYet("DRM card");
    };
    let Some((touch_name, touch_sys)) = find_touch(paths, &usb) else {
        return Open::NotYet("touch device");
    };
    let card = match open_node(&paths.dev.join("dri").join(&card_name)) {
        Ok(card) => card,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Open::NotYet("DRM card node"),
        Err(e) => return Open::Failed(format!("opening {card_name}: {e}")),
    };
    if let Err(e) = kernel.set_master(card.as_fd()) {
        return Open::Failed(format!("becoming DRM master of {card_name}: {e}"));
    }
    let touch = match open_node(&paths.dev.join("input").join(&touch_name)) {
        Ok(touch) => touch,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let _ = kernel.drop_master(card.as_fd());
            return Open::NotYet("touch device node");
        }
        Err(e) => {
            let _ = kernel.drop_master(card.as_fd());
            return Open::Failed(format!("opening {touch_name}: {e}"));
        }
    };
    Open::Ok(Held {
        card: card.into(),
        touch: touch.into(),
        card_sys,
        touch_sys,
    })
}

pub fn set_backlight(paths: &Paths, level: BacklightLevel) -> io::Result<()> {
    let value = match level {
        BacklightLevel::Off => "0",
        BacklightLevel::Dim => "1",
        BacklightLevel::On => "2",
    };
    // No O_CREAT: a missing backlight is an error, not a new file.
    OpenOptions::new()
        .write(true)
        .open(
            paths
                .sysfs
                .join("class/backlight/appletb_backlight/brightness"),
        )?
        .write_all(value.as_bytes())
}
