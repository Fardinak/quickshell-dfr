//! Kernel uevents, straight from netlink (no udev needed: we only use them as
//! a hint to look at sysfs again).

use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, OwnedFd};

use nix::sys::socket::{
    bind, setsockopt, socket, sockopt, AddressFamily, NetlinkAddr, SockFlag, SockProtocol, SockType,
};

pub fn open() -> io::Result<OwnedFd> {
    let fd = socket(
        AddressFamily::Netlink,
        SockType::Datagram,
        SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC,
        SockProtocol::NetlinkKObjectUEvent,
    )?;
    let _ = setsockopt(&fd, sockopt::RcvBuf, &(1 << 20));
    bind(fd.as_raw_fd(), &NetlinkAddr::new(0, 1))?;
    Ok(fd)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Uevent {
    pub action: String,
    pub subsystem: String,
    pub product: String,
}

pub fn parse(packet: &[u8]) -> Option<Uevent> {
    let mut fields = packet.split(|&b| b == 0).map(String::from_utf8_lossy);
    // The header is "action@devpath".
    fields.next()?.split_once('@')?;
    let mut event = Uevent::default();
    for field in fields {
        if let Some((key, value)) = field.split_once('=') {
            match key {
                "ACTION" => event.action = value.into(),
                "SUBSYSTEM" => event.subsystem = value.into(),
                "PRODUCT" => event.product = value.into(),
                _ => {}
            }
        }
    }
    Some(event)
}

/// What the event loop wants to know after draining the socket.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Something in usb/drm/input changed (or events were lost).
    pub relevant: bool,
    /// The Touch Bar USB device was added.
    pub touch_bar_added: bool,
    pub input_added: bool,
}

pub fn drain(fd: &OwnedFd) -> Summary {
    let mut summary = Summary::default();
    let mut buf = [0u8; 8192];
    for _ in 0..256 {
        // SAFETY: zeroed sockaddr storage, filled in by recvfrom.
        let mut addr: libc::sockaddr_nl = unsafe { zeroed() };
        let mut len = size_of::<libc::sockaddr_nl>() as libc::socklen_t;
        // SAFETY: buf and addr are valid for the given lengths.
        let n = unsafe {
            libc::recvfrom(
                fd.as_raw_fd(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                libc::MSG_DONTWAIT,
                (&mut addr as *mut libc::sockaddr_nl).cast(),
                &mut len,
            )
        };
        if n < 0 {
            match io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) => continue,
                // The queue overflowed: assume we missed something.
                Some(libc::ENOBUFS) => {
                    summary.relevant = true;
                    continue;
                }
                _ => break,
            }
        }
        // Only the kernel (port 0) may speak on a netlink uevent socket.
        if addr.nl_family as i32 == libc::AF_NETLINK && addr.nl_pid != 0 {
            continue;
        }
        let Some(event) = parse(&buf[..n as usize]) else {
            continue;
        };
        if matches!(event.subsystem.as_str(), "usb" | "drm" | "input") {
            summary.relevant = true;
        }
        if event.action == "add" {
            summary.input_added |= event.subsystem == "input";
            summary.touch_bar_added |=
                event.subsystem == "usb" && event.product.starts_with("5ac/8302/");
        }
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kernel_uevents() {
        let packet = b"add@/devices/usb5/5-6\0ACTION=add\0DEVPATH=/devices/usb5/5-6\0SUBSYSTEM=usb\0PRODUCT=5ac/8302/1\0SEQNUM=1\0";
        let event = parse(packet).unwrap();
        assert_eq!(event.action, "add");
        assert_eq!(event.subsystem, "usb");
        assert_eq!(event.product, "5ac/8302/1");
        assert_eq!(parse(b"libudev\0\xfe\xed"), None);
    }
}
