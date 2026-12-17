//! Who may use the Touch Bar: logind's view of seat0, through sd-login.

use std::ffi::{c_char, c_int, c_void, CStr};
use std::io;
use std::os::fd::RawFd;
use std::ptr;

use crate::machine::{Standing, Time};

/// The daemon's view of logind, replaceable in tests.
pub trait Seat {
    /// Readable when something changed; then call [`Seat::flush`].
    fn fd(&self) -> RawFd;
    /// Absolute `CLOCK_MONOTONIC` time by which to flush anyway.
    fn timeout(&self) -> Option<Time>;
    fn flush(&mut self);
    /// `connecting`: a new connection, as opposed to re-checking one.
    fn standing(&self, uid: u32, connecting: bool) -> Standing;
}

/// Active session of seat0: (uid, graphical).
pub type ActiveSession = Option<(u32, bool)>;

/// The policy, apart from logind:
/// - the active session's user is served if that session is graphical, and
///   waits otherwise (e.g. on a text console of their own);
/// - while another user's session is active, new connections are refused but
///   an established client whose user still has a session on seat0 waits;
/// - with no active session, a user with a session on seat0 waits.
pub fn decide(active: ActiveSession, uid: u32, on_seat: bool, connecting: bool) -> Standing {
    match active {
        Some((owner, true)) if owner == uid => Standing::Active,
        Some((owner, false)) if owner == uid => Standing::Waiting,
        Some(_) if connecting => Standing::Refused,
        _ if on_seat => Standing::Waiting,
        _ => Standing::Refused,
    }
}

#[allow(non_camel_case_types)]
type sd_login_monitor = c_void;

#[link(name = "systemd")]
extern "C" {
    fn sd_seat_get_active(seat: *const c_char, session: *mut *mut c_char, uid: *mut u32) -> c_int;
    fn sd_session_get_type(session: *const c_char, kind: *mut *mut c_char) -> c_int;
    fn sd_uid_is_on_seat(uid: u32, require_active: c_int, seat: *const c_char) -> c_int;
    fn sd_login_monitor_new(category: *const c_char, ret: *mut *mut sd_login_monitor) -> c_int;
    fn sd_login_monitor_unref(m: *mut sd_login_monitor) -> *mut sd_login_monitor;
    fn sd_login_monitor_flush(m: *mut sd_login_monitor) -> c_int;
    fn sd_login_monitor_get_fd(m: *mut sd_login_monitor) -> c_int;
    fn sd_login_monitor_get_events(m: *mut sd_login_monitor) -> c_int;
    fn sd_login_monitor_get_timeout(m: *mut sd_login_monitor, usec: *mut u64) -> c_int;
}

const SEAT0: &CStr = c"seat0";

pub struct Logind {
    monitor: *mut sd_login_monitor,
}

impl Logind {
    pub fn new() -> io::Result<Self> {
        let mut monitor = ptr::null_mut();
        // SAFETY: a null category watches everything; `monitor` is an out pointer.
        check(unsafe { sd_login_monitor_new(ptr::null(), &mut monitor) })?;
        let logind = Logind { monitor };
        // SAFETY: monitor is valid until drop.
        let events = unsafe { sd_login_monitor_get_events(logind.monitor) };
        check(events)?;
        if events & !(libc::POLLIN as c_int) != 0 {
            return Err(io::Error::other("sd-login monitor wants more than POLLIN"));
        }
        Ok(logind)
    }

    fn active() -> ActiveSession {
        let mut session: *mut c_char = ptr::null_mut();
        let mut uid = 0;
        // SAFETY: out pointers; the session string is ours to free.
        if unsafe { sd_seat_get_active(SEAT0.as_ptr(), &mut session, &mut uid) } < 0 {
            return None;
        }
        let mut kind: *mut c_char = ptr::null_mut();
        // SAFETY: session is a valid C string from sd-login.
        let graphical = unsafe { sd_session_get_type(session, &mut kind) } >= 0
            && matches!(
                // SAFETY: on success kind is a valid C string.
                unsafe { CStr::from_ptr(kind) }.to_bytes(),
                b"wayland" | b"x11" | b"mir"
            );
        // SAFETY: both were allocated by sd-login with malloc (or are null).
        unsafe {
            libc::free(kind.cast());
            libc::free(session.cast());
        }
        Some((uid, graphical))
    }
}

impl Drop for Logind {
    fn drop(&mut self) {
        // SAFETY: created by sd_login_monitor_new.
        unsafe { sd_login_monitor_unref(self.monitor) };
    }
}

impl Seat for Logind {
    fn fd(&self) -> RawFd {
        // SAFETY: monitor is valid.
        unsafe { sd_login_monitor_get_fd(self.monitor) }
    }

    fn timeout(&self) -> Option<Time> {
        let mut usec = u64::MAX;
        // SAFETY: monitor is valid; usec is an out pointer.
        let r = unsafe { sd_login_monitor_get_timeout(self.monitor, &mut usec) };
        (r >= 0 && usec != u64::MAX).then(|| Time::from_micros(usec))
    }

    fn flush(&mut self) {
        // SAFETY: monitor is valid.
        unsafe { sd_login_monitor_flush(self.monitor) };
    }

    fn standing(&self, uid: u32, connecting: bool) -> Standing {
        // SAFETY: plain call with a static C string.
        let on_seat = unsafe { sd_uid_is_on_seat(uid, 0, SEAT0.as_ptr()) } > 0;
        decide(Self::active(), uid, on_seat, connecting)
    }
}

fn check(r: c_int) -> io::Result<c_int> {
    if r < 0 {
        Err(io::Error::from_raw_os_error(-r))
    } else {
        Ok(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy() {
        use Standing::*;
        let me = 1000;
        assert_eq!(decide(Some((me, true)), me, true, true), Active);
        assert_eq!(decide(Some((me, false)), me, true, true), Waiting);
        // Someone else's session is active.
        assert_eq!(decide(Some((1001, true)), me, true, true), Refused);
        assert_eq!(decide(Some((1001, true)), me, true, false), Waiting);
        assert_eq!(decide(Some((1001, true)), me, false, false), Refused);
        // Nobody active.
        assert_eq!(decide(None, me, true, true), Waiting);
        assert_eq!(decide(None, me, false, true), Refused);
    }
}
