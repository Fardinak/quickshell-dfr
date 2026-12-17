//! Our side of the session protocol with `waystripd` (see `waystrip-proto`).

use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Result};
use nix::sys::socket::{connect, socket, AddressFamily, SockFlag, SockType, UnixAddr};
use waystrip_proto::{ClientMsg, Received, ServerMsg, PROTOCOL_VERSION};

pub fn socket_path() -> PathBuf {
    std::env::var_os(waystrip_proto::SOCKET_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(waystrip_proto::SOCKET_PATH))
}

/// Connects and sends `Hello`. The server's `Hello` arrives later.
pub fn connect_to(path: &Path) -> Result<OwnedFd> {
    let fd = socket(
        AddressFamily::Unix,
        SockType::SeqPacket,
        SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
        None,
    )?;
    connect(fd.as_raw_fd(), &UnixAddr::new(path)?)?;
    send(
        &fd,
        &ClientMsg::Hello {
            version: PROTOCOL_VERSION,
        },
    )?;
    Ok(fd)
}

pub fn send(fd: &OwnedFd, message: &ClientMsg) -> Result<()> {
    waystrip_proto::send(fd.as_raw_fd(), message, &[])
}

pub enum Incoming {
    Message(ServerMsg, Vec<OwnedFd>),
    Empty,
}

/// Errors (including EOF) mean the connection is over.
pub fn recv(fd: &OwnedFd) -> Result<Incoming> {
    match waystrip_proto::recv::<ServerMsg>(fd.as_raw_fd())? {
        Received::Message(ServerMsg::Hello { version }, _) if version != PROTOCOL_VERSION => {
            bail!("waystripd speaks protocol {version}, we speak {PROTOCOL_VERSION}")
        }
        Received::Message(message, fds) => Ok(Incoming::Message(message, fds)),
        Received::Empty => Ok(Incoming::Empty),
        Received::Closed => bail!("waystripd closed the connection"),
    }
}

/// Reconnect delays: 250 ms doubling to 5 s, forever.
#[derive(Debug, Default)]
pub struct Retry {
    failures: u32,
}

impl Retry {
    pub fn failed(&mut self) -> Duration {
        self.failures += 1;
        Duration::from_millis(250u64 << self.failures.min(5)).min(Duration::from_secs(5))
    }

    /// Only the first failure of a streak is worth a log line at info.
    pub fn first(&self) -> bool {
        self.failures == 1
    }

    pub fn succeeded(&mut self) {
        self.failures = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_backs_off_to_five_seconds() {
        let mut retry = Retry::default();
        let delays: Vec<_> = (0..7).map(|_| retry.failed().as_millis()).collect();
        assert_eq!(delays, [500, 1000, 2000, 4000, 5000, 5000, 5000]);
        retry.succeeded();
        assert_eq!(retry.failed().as_millis(), 500);
        assert!(retry.first());
    }
}
