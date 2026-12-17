//! Wire protocol between `waystripd` (root service) and `waystrip` (user session).
//!
//! Transport: `AF_UNIX` + `SOCK_SEQPACKET` at [`SOCKET_PATH`]. Each packet is
//! one JSON-encoded message, at most [`MAX_PACKET`] bytes. Only
//! [`ServerMsg::Devices`] carries file descriptors: exactly two, DRM card then
//! touch evdev node. See `docs/architecture.md` for the state machine.

use std::io::{IoSlice, IoSliceMut};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use anyhow::{bail, Context, Result};
use nix::sys::socket::{recvmsg, sendmsg, ControlMessage, ControlMessageOwned, MsgFlags, UnixAddr};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

pub const SOCKET_PATH: &str = "/run/waystrip/session.sock";
/// Overrides [`SOCKET_PATH`] for tests and development.
pub const SOCKET_ENV: &str = "WAYSTRIP_SESSION_SOCKET";
pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_PACKET: usize = 4096;
pub const MAX_FDS: usize = 2;

/// waystrip -> waystripd
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    /// First message on every connection.
    Hello {
        version: u32,
    },
    /// A shell surface is mapped: please switch to display mode and send
    /// `Devices`. Idempotent. Stays in force until `Release` or disconnect,
    /// including across `Revoked`.
    Acquire,
    /// Nothing left to show: restore the firmware keys now, without grace.
    Release,
    /// Answer to `Ping`, sent from the client's main loop so a hang shows.
    Pong {
        seq: u64,
    },
    /// Press (true) or release (false) one Linux input key code.
    Key {
        code: u16,
        pressed: bool,
    },
    Backlight {
        level: BacklightLevel,
    },
}

/// waystripd -> waystrip
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    Hello {
        version: u32,
    },
    /// Carries two fds: DRM card (already master), touch evdev node.
    /// Replaces any earlier devices, which are dead by now.
    Devices,
    /// The devices no longer work (session inactive, card gone). Close them.
    /// `Acquire` stays in force, so `Devices` follows when possible again.
    Revoked {
        reason: RevokeReason,
    },
    Ping {
        seq: u64,
    },
    /// Fn state. Sent after `Devices` and on change while display is active.
    Fn {
        pressed: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevokeReason {
    SessionInactive,
    DeviceLost,
    ModeSwitchFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BacklightLevel {
    Off,
    Dim,
    On,
}

/// Send one message. `EAGAIN` from a nonblocking socket is an error: the peer
/// has stopped reading and should be treated as hung.
pub fn send<T: Serialize>(socket: RawFd, message: &T, fds: &[RawFd]) -> Result<()> {
    let bytes = serde_json::to_vec(message)?;
    if bytes.len() > MAX_PACKET || fds.len() > MAX_FDS {
        bail!("message too large");
    }
    let iov = [IoSlice::new(&bytes)];
    let rights = [ControlMessage::ScmRights(fds)];
    let control: &[ControlMessage] = if fds.is_empty() { &[] } else { &rights };
    sendmsg::<UnixAddr>(socket, &iov, control, MsgFlags::MSG_NOSIGNAL, None)?;
    Ok(())
}

/// Outcome of [`recv`].
#[derive(Debug)]
pub enum Received<T> {
    Message(T, Vec<OwnedFd>),
    /// Nonblocking socket with nothing queued.
    Empty,
    Closed,
}

/// Receive one message. Malformed or truncated packets are errors; the caller
/// should drop the connection.
pub fn recv<T: DeserializeOwned>(socket: RawFd) -> Result<Received<T>> {
    let mut buffer = [0u8; MAX_PACKET];
    let mut control = nix::cmsg_space!([RawFd; MAX_FDS]);
    let (len, flags, fds) = {
        let mut iov = [IoSliceMut::new(&mut buffer)];
        let message = match recvmsg::<UnixAddr>(
            socket,
            &mut iov,
            Some(&mut control),
            MsgFlags::MSG_CMSG_CLOEXEC,
        ) {
            Ok(message) => message,
            Err(nix::errno::Errno::EAGAIN) => return Ok(Received::Empty),
            Err(nix::errno::Errno::ECONNRESET) => return Ok(Received::Closed),
            Err(error) => return Err(error.into()),
        };
        // Own every fd before any early return, so none can leak.
        let mut fds = Vec::new();
        for item in message.cmsgs()? {
            if let ControlMessageOwned::ScmRights(raw) = item {
                // SAFETY: the kernel just installed these fds for us.
                fds.extend(
                    raw.into_iter()
                        .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) }),
                );
            }
        }
        (message.bytes, message.flags, fds)
    };
    if len == 0 {
        return Ok(Received::Closed);
    }
    if flags.intersects(MsgFlags::MSG_TRUNC | MsgFlags::MSG_CTRUNC) {
        bail!("truncated message");
    }
    let message = serde_json::from_slice(&buffer[..len]).context("malformed message")?;
    Ok(Received::Message(message, fds))
}

/// Convenience for callers holding an owned socket.
pub fn raw(socket: &impl AsRawFd) -> RawFd {
    socket.as_raw_fd()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::sys::socket::{socketpair, AddressFamily, SockFlag, SockType};

    fn pair() -> (OwnedFd, OwnedFd) {
        socketpair(
            AddressFamily::Unix,
            SockType::SeqPacket,
            None,
            SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
        )
        .unwrap()
    }

    #[test]
    fn devices_message_carries_both_fds() {
        let (a, b) = pair();
        let (x, y) = pair();
        send(raw(&a), &ServerMsg::Devices, &[raw(&x), raw(&y)]).unwrap();
        match recv::<ServerMsg>(raw(&b)).unwrap() {
            Received::Message(ServerMsg::Devices, fds) => assert_eq!(fds.len(), 2),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn empty_then_closed() {
        let (a, b) = pair();
        assert!(matches!(
            recv::<ClientMsg>(raw(&b)).unwrap(),
            Received::Empty
        ));
        drop(a);
        assert!(matches!(
            recv::<ClientMsg>(raw(&b)).unwrap(),
            Received::Closed
        ));
    }

    #[test]
    fn malformed_packet_is_an_error() {
        let (a, b) = pair();
        send(raw(&a), &"nonsense", &[]).unwrap();
        assert!(recv::<ClientMsg>(raw(&b)).is_err());
    }

    #[test]
    fn wire_format_is_stable() {
        assert_eq!(
            serde_json::to_string(&ClientMsg::Key {
                code: 1,
                pressed: true
            })
            .unwrap(),
            r#"{"type":"key","code":1,"pressed":true}"#
        );
    }
}
