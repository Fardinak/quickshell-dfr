//! Multitouch protocol B: raw evdev events to touch down/motion/up/frame.
//!
//! [`MtParser`] is pure; [`TouchDevice`] reads the fd `waystripd` hands us.

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

pub const EV_SYN: u16 = 0x00;
pub const EV_ABS: u16 = 0x03;
pub const SYN_REPORT: u16 = 0;
pub const SYN_DROPPED: u16 = 3;
pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
pub const ABS_MT_SLOT: u16 = 0x2f;
pub const ABS_MT_POSITION_X: u16 = 0x35;
pub const ABS_MT_POSITION_Y: u16 = 0x36;
pub const ABS_MT_TRACKING_ID: u16 = 0x39;
const MAX_SLOTS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TouchEvent {
    Down { slot: u32, x: f64, y: f64 },
    Motion { slot: u32, x: f64, y: f64 },
    Up { slot: u32 },
    Frame,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbsRange {
    pub min: i32,
    pub max: i32,
}

impl AbsRange {
    /// Maps a raw value onto `0..size`, like libinput's `x_transformed`.
    pub fn scale(self, value: i32, size: f64) -> f64 {
        let span = (self.max as f64 - self.min as f64 + 1.0).max(1.0);
        ((value as f64 - self.min as f64) * size / span).clamp(0.0, size - 1.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Contact {
    pub id: i32,
    pub x: i32,
    pub y: i32,
}

const LIFTED: Contact = Contact { id: -1, x: 0, y: 0 };

/// What the kernel reports for every slot after a `SYN_DROPPED`
/// (`EVIOCGMTSLOTS`), so the parser can resynchronise.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub current_slot: i32,
    pub contacts: Vec<Contact>,
}

pub struct MtParser {
    pending: Vec<Contact>,
    reported: Vec<Option<Contact>>,
    current: usize,
    dropping: bool,
    range: (AbsRange, AbsRange),
    size: (f64, f64),
}

impl MtParser {
    pub fn new(slots: usize, x: AbsRange, y: AbsRange, size: (f64, f64)) -> Self {
        let slots = slots.clamp(1, MAX_SLOTS);
        MtParser {
            pending: vec![LIFTED; slots],
            reported: vec![None; slots],
            current: 0,
            dropping: false,
            range: (x, y),
            size,
        }
    }

    pub fn slots(&self) -> usize {
        self.pending.len()
    }

    pub fn set_size(&mut self, size: (f64, f64)) {
        self.size = size;
    }

    pub fn down_slots(&self) -> Vec<u32> {
        (0..self.reported.len() as u32)
            .filter(|&slot| self.reported[slot as usize].is_some())
            .collect()
    }

    /// Feeds one event. Returns true when the caller must call [`resync`]
    /// (the kernel dropped events and the buffer is now consistent again).
    ///
    /// [`resync`]: MtParser::resync
    pub fn feed(&mut self, kind: u16, code: u16, value: i32, out: &mut Vec<TouchEvent>) -> bool {
        match (kind, code) {
            (EV_SYN, SYN_DROPPED) => self.dropping = true,
            (EV_SYN, SYN_REPORT) if self.dropping => {
                self.dropping = false;
                return true;
            }
            _ if self.dropping => {}
            (EV_SYN, SYN_REPORT) => self.report(out),
            (EV_ABS, ABS_MT_SLOT) => self.current = value.max(0) as usize,
            (EV_ABS, code) => {
                let Some(contact) = self.pending.get_mut(self.current) else {
                    return false;
                };
                match code {
                    ABS_MT_TRACKING_ID => contact.id = value,
                    ABS_MT_POSITION_X => contact.x = value,
                    ABS_MT_POSITION_Y => contact.y = value,
                    _ => {}
                }
            }
            _ => {}
        }
        false
    }

    /// Replaces the slot state with the kernel's and reports the difference.
    pub fn resync(&mut self, snapshot: &Snapshot, out: &mut Vec<TouchEvent>) {
        for (slot, contact) in self.pending.iter_mut().enumerate() {
            *contact = snapshot.contacts.get(slot).copied().unwrap_or(LIFTED);
        }
        self.current = snapshot.current_slot.max(0) as usize;
        self.report(out);
    }

    fn report(&mut self, out: &mut Vec<TouchEvent>) {
        let start = out.len();
        let (rx, ry) = self.range;
        for (slot, (now, before)) in self.pending.iter().zip(&mut self.reported).enumerate() {
            let slot = slot as u32;
            let (x, y) = (rx.scale(now.x, self.size.0), ry.scale(now.y, self.size.1));
            match (now.id >= 0, *before) {
                (false, None) => continue,
                (false, Some(_)) => out.push(TouchEvent::Up { slot }),
                (true, None) => out.push(TouchEvent::Down { slot, x, y }),
                (true, Some(old)) if old.id != now.id => {
                    out.push(TouchEvent::Up { slot });
                    out.push(TouchEvent::Down { slot, x, y });
                }
                (true, Some(old)) if (old.x, old.y) != (now.x, now.y) => {
                    out.push(TouchEvent::Motion { slot, x, y })
                }
                (true, Some(_)) => continue,
            }
            *before = (now.id >= 0).then_some(*now);
        }
        if out.len() > start {
            out.push(TouchEvent::Frame);
        }
    }
}

/// The evdev touch node, read without changing its (shared) file flags.
pub struct TouchDevice {
    fd: OwnedFd,
    pub parser: MtParser,
    /// Fake devices (tests) have no ioctls; their ranges equal the output size.
    fake: bool,
}

pub enum ReadOutcome {
    Events,
    /// The device is revoked or gone; drop it.
    Gone,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct AbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

fn abs_info(fd: BorrowedFd, code: u16) -> io::Result<AbsInfo> {
    let mut info = AbsInfo::default();
    let request = nix::request_code_read!(b'E', 0x40 + code as u32, std::mem::size_of::<AbsInfo>());
    // SAFETY: EVIOCGABS writes one input_absinfo into `info`.
    if unsafe { libc::ioctl(fd.as_raw_fd(), request as _, &mut info) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

fn mt_slots(fd: BorrowedFd, code: u16, slots: usize) -> io::Result<Vec<i32>> {
    let mut buffer = vec![0i32; slots + 1];
    buffer[0] = code as i32;
    let request = nix::request_code_read!(b'E', 0x0a, buffer.len() * 4);
    // SAFETY: EVIOCGMTSLOTS fills `slots` values after the code word.
    if unsafe { libc::ioctl(fd.as_raw_fd(), request as _, buffer.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    buffer.remove(0);
    Ok(buffer)
}

impl TouchDevice {
    pub fn open(fd: OwnedFd, size: (f64, f64), fake: bool) -> io::Result<Self> {
        let parser = if fake {
            let range = |size: f64| AbsRange {
                min: 0,
                max: size as i32 - 1,
            };
            MtParser::new(MAX_SLOTS, range(size.0), range(size.1), size)
        } else {
            let borrowed = fd.as_fd();
            let x = abs_info(borrowed, ABS_MT_POSITION_X).or_else(|_| abs_info(borrowed, ABS_X))?;
            let y = abs_info(borrowed, ABS_MT_POSITION_Y).or_else(|_| abs_info(borrowed, ABS_Y))?;
            let slots = abs_info(borrowed, ABS_MT_SLOT).map_or(1, |s| s.maximum as usize + 1);
            tracing::info!(
                "touch: {slots} slots, x {}..={}, y {}..={}",
                x.minimum,
                x.maximum,
                y.minimum,
                y.maximum
            );
            let range = |info: AbsInfo| AbsRange {
                min: info.minimum,
                max: info.maximum,
            };
            MtParser::new(slots, range(x), range(y), size)
        };
        Ok(TouchDevice { fd, parser, fake })
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    /// One `read` per wakeup: the fd may be blocking (its flags are shared
    /// with `waystripd`), and the event loop polls level-triggered.
    pub fn read(&mut self, out: &mut Vec<TouchEvent>) -> ReadOutcome {
        const EVENT: usize = std::mem::size_of::<libc::input_event>();
        let mut buffer = [0u8; EVENT * 64];
        let len = match nix::unistd::read(self.fd.as_raw_fd(), &mut buffer) {
            Ok(0) => return ReadOutcome::Gone,
            Ok(len) => len,
            Err(nix::errno::Errno::EAGAIN | nix::errno::Errno::EINTR) => {
                return ReadOutcome::Events
            }
            Err(error) => {
                tracing::debug!("touch device gone: {error}");
                return ReadOutcome::Gone;
            }
        };
        for chunk in buffer[..len].as_chunks::<EVENT>().0 {
            // SAFETY: input_event is plain old data and the chunk is its size.
            let event: libc::input_event =
                unsafe { std::ptr::read_unaligned(chunk.as_ptr().cast()) };
            if self.parser.feed(event.type_, event.code, event.value, out) {
                let snapshot = self.snapshot().unwrap_or_default();
                self.parser.resync(&snapshot, out);
            }
        }
        ReadOutcome::Events
    }

    fn snapshot(&self) -> io::Result<Snapshot> {
        if self.fake {
            return Ok(Snapshot::default());
        }
        let slots = self.parser.slots();
        let ids = mt_slots(self.fd(), ABS_MT_TRACKING_ID, slots)?;
        let xs = mt_slots(self.fd(), ABS_MT_POSITION_X, slots)?;
        let ys = mt_slots(self.fd(), ABS_MT_POSITION_Y, slots)?;
        let contacts = (0..slots)
            .map(|i| Contact {
                id: ids[i],
                x: xs[i],
                y: ys[i],
            })
            .collect();
        let current_slot = abs_info(self.fd(), ABS_MT_SLOT)?.value;
        Ok(Snapshot {
            current_slot,
            contacts,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use TouchEvent::*;

    fn parser() -> MtParser {
        let range = AbsRange { min: 0, max: 999 };
        MtParser::new(4, range, AbsRange { min: 0, max: 99 }, (2000.0, 60.0))
    }

    fn feed(parser: &mut MtParser, events: &[(u16, u16, i32)]) -> Vec<TouchEvent> {
        let mut out = Vec::new();
        for &(kind, code, value) in events {
            assert!(!parser.feed(kind, code, value, &mut out));
        }
        out
    }

    const SYN: (u16, u16, i32) = (EV_SYN, SYN_REPORT, 0);
    fn abs(code: u16, value: i32) -> (u16, u16, i32) {
        (EV_ABS, code, value)
    }

    #[test]
    fn scaling_matches_libinput() {
        let range = AbsRange { min: 0, max: 999 };
        assert_eq!(range.scale(0, 2000.0), 0.0);
        assert_eq!(range.scale(500, 2000.0), 1000.0);
        assert_eq!(range.scale(5000, 2000.0), 1999.0);
        assert_eq!(AbsRange { min: -100, max: 99 }.scale(-100, 60.0), 0.0);
    }

    #[test]
    fn down_motion_up() {
        let mut p = parser();
        let down = feed(
            &mut p,
            &[
                abs(ABS_MT_SLOT, 0),
                abs(ABS_MT_TRACKING_ID, 7),
                abs(ABS_MT_POSITION_X, 250),
                abs(ABS_MT_POSITION_Y, 50),
                SYN,
            ],
        );
        assert_eq!(
            down,
            vec![
                Down {
                    slot: 0,
                    x: 500.0,
                    y: 30.0
                },
                Frame
            ]
        );
        assert_eq!(p.down_slots(), vec![0]);
        let motion = feed(&mut p, &[abs(ABS_MT_POSITION_X, 300), SYN]);
        assert_eq!(
            motion,
            vec![
                Motion {
                    slot: 0,
                    x: 600.0,
                    y: 30.0
                },
                Frame
            ]
        );
        // A report with nothing new produces nothing, not even a frame.
        assert_eq!(feed(&mut p, &[SYN]), vec![]);
        assert_eq!(
            feed(&mut p, &[abs(ABS_MT_TRACKING_ID, -1), SYN]),
            vec![Up { slot: 0 }, Frame]
        );
        assert!(p.down_slots().is_empty());
    }

    #[test]
    fn two_slots_in_one_frame() {
        let mut p = parser();
        let out = feed(
            &mut p,
            &[
                abs(ABS_MT_SLOT, 0),
                abs(ABS_MT_TRACKING_ID, 1),
                abs(ABS_MT_POSITION_X, 0),
                abs(ABS_MT_SLOT, 1),
                abs(ABS_MT_TRACKING_ID, 2),
                abs(ABS_MT_POSITION_X, 500),
                SYN,
            ],
        );
        assert_eq!(
            out,
            vec![
                Down {
                    slot: 0,
                    x: 0.0,
                    y: 0.0
                },
                Down {
                    slot: 1,
                    x: 1000.0,
                    y: 0.0
                },
                Frame
            ]
        );
        // Slot stays selected across reports.
        let out = feed(&mut p, &[abs(ABS_MT_TRACKING_ID, -1), SYN]);
        assert_eq!(out, vec![Up { slot: 1 }, Frame]);
    }

    #[test]
    fn tracking_id_change_without_lift_is_a_new_contact() {
        let mut p = parser();
        feed(&mut p, &[abs(ABS_MT_TRACKING_ID, 1), SYN]);
        let out = feed(&mut p, &[abs(ABS_MT_TRACKING_ID, 2), SYN]);
        assert_eq!(
            out,
            vec![
                Up { slot: 0 },
                Down {
                    slot: 0,
                    x: 0.0,
                    y: 0.0
                },
                Frame
            ]
        );
    }

    #[test]
    fn out_of_range_slots_are_ignored() {
        let mut p = parser();
        let out = feed(
            &mut p,
            &[abs(ABS_MT_SLOT, 40), abs(ABS_MT_TRACKING_ID, 1), SYN],
        );
        assert_eq!(out, vec![]);
    }

    #[test]
    fn syn_dropped_discards_until_report_then_resyncs() {
        let mut p = parser();
        feed(
            &mut p,
            &[abs(ABS_MT_TRACKING_ID, 1), abs(ABS_MT_POSITION_X, 100), SYN],
        );
        let mut out = Vec::new();
        assert!(!p.feed(EV_SYN, SYN_DROPPED, 0, &mut out));
        // Garbage while dropping must not be applied.
        assert!(!p.feed(EV_ABS, ABS_MT_POSITION_X, 900, &mut out));
        assert!(p.feed(EV_SYN, SYN_REPORT, 0, &mut out));
        assert!(out.is_empty());
        // Kernel says: slot 0 lifted, slot 2 down.
        let snapshot = Snapshot {
            current_slot: 2,
            contacts: vec![
                LIFTED,
                LIFTED,
                Contact {
                    id: 9,
                    x: 500,
                    y: 0,
                },
                LIFTED,
            ],
        };
        p.resync(&snapshot, &mut out);
        assert_eq!(
            out,
            vec![
                Up { slot: 0 },
                Down {
                    slot: 2,
                    x: 1000.0,
                    y: 0.0
                },
                Frame
            ]
        );
        // The current slot came from the snapshot.
        let out = feed(&mut p, &[abs(ABS_MT_POSITION_X, 0), SYN]);
        assert_eq!(
            out,
            vec![
                Motion {
                    slot: 2,
                    x: 0.0,
                    y: 0.0
                },
                Frame
            ]
        );
    }
}
