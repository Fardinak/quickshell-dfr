//! The daemon's decisions: events and the current time in, actions out.
//!
//! Nothing here touches the system. The rules of `docs/architecture.md`
//! ("What ends display mode") live here and are unit-tested below; the I/O
//! shell in `daemon.rs` only executes [`Action`]s and reports [`Event`]s.

use std::collections::{BTreeSet, VecDeque};
use std::time::Duration;

use waystrip_proto::{BacklightLevel, ClientMsg, RevokeReason, ServerMsg, PROTOCOL_VERSION};

/// `CLOCK_MONOTONIC`, which stands still during suspend.
pub type Time = Duration;
pub type ClientId = u64;
pub type ChildId = u64;

const fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

pub const GRACE: Duration = ms(3_000);
pub const GRACE_WINDOW: Duration = ms(60_000);
pub const MAX_GRACES: usize = 2;
pub const PING_INTERVAL: Duration = ms(1_000);
pub const PONG_TIMEOUT: Duration = ms(4_000);
pub const HELLO_TIMEOUT: Duration = ms(2_000);
pub const MAX_PENDING: usize = 4;
/// The touch node can appear after the card, and device nodes after sysfs.
pub const OPEN_RETRY: Duration = ms(100);
pub const OPEN_TIMEOUT: Duration = ms(5_000);
pub const KEYBOARD_TIMEOUT: Duration = ms(30_000);
pub const DISPLAY_TIMEOUT: Duration = ms(60_000);
/// Children killed after a timeout may be stuck in the kernel; don't pile
/// up more of them.
pub const MAX_CHILDREN: usize = 3;
/// A grant this long proves display mode works; forget earlier failures.
pub const STABLE_GRANT: Duration = ms(30_000);
pub const KEYBOARD_BACKOFF: (Duration, Duration) = (ms(500), ms(30_000));
pub const DISPLAY_BACKOFF: (Duration, Duration) = (ms(1_000), ms(60_000));

/// After a `release`, so a client that flaps can't reconfigure the USB device
/// in a tight loop.
pub const RELEASE_HOLD: Duration = ms(3_000);

pub const KEY_SYSRQ: u16 = 99;

/// Real `KEY_*` codes from `linux/input-event-codes.h`, without `BTN_*`.
const KEY_RANGES: [(u16, u16); 14] = [
    (0x1, 0x53),
    (0x55, 0xc2),
    (0xc8, 0xf8),
    (0x160, 0x1ba),
    (0x1bc, 0x1c3),
    (0x1d0, 0x1e5),
    (0x1f1, 0x1fa),
    (0x200, 0x21e),
    (0x230, 0x232),
    (0x240, 0x256),
    (0x260, 0x289),
    (0x290, 0x2ad),
    (0x2b0, 0x2b5),
    (0x2b8, 0x2bd),
];

pub fn key_exists(code: u16) -> bool {
    KEY_RANGES.iter().any(|&(a, b)| (a..=b).contains(&code))
}

/// Keys a client may press through the virtual keyboard.
pub fn key_allowed(code: u16) -> bool {
    code != KEY_SYSRQ && key_exists(code)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Keyboard,
    Display,
}

impl Mode {
    pub fn arg(self) -> &'static str {
        match self {
            Mode::Keyboard => "keyboard",
            Mode::Display => "display",
        }
    }
}

/// Where a client's uid stands with logind on seat0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    Refused,
    /// May stay connected, but its session isn't the active graphical one.
    Waiting,
    Active,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opened {
    Ok,
    /// Card or touch node not there yet.
    NotYet,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Tick,
    Connected {
        id: ClientId,
        standing: Standing,
    },
    Standing {
        id: ClientId,
        standing: Standing,
    },
    Message {
        id: ClientId,
        msg: ClientMsg,
    },
    Disconnected {
        id: ClientId,
    },
    /// Sending would block: the client stopped reading.
    Hung {
        id: ClientId,
    },
    /// `config` is `bConfigurationValue` read after the child exited.
    ChildExited {
        id: ChildId,
        ok: bool,
        config: Option<u8>,
    },
    Opened(Opened),
    /// Periodic or uevent-driven look at the hardware. `devices_present` is
    /// whether the card and touch device we hold still exist.
    Observed {
        config: Option<u8>,
        devices_present: bool,
    },
    /// The Touch Bar USB device (re)appeared.
    Hotplug,
    Resumed,
    Fn(bool),
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Spawn {
        id: ChildId,
        mode: Mode,
    },
    Kill {
        id: ChildId,
    },
    /// Answer with `Event::Opened`.
    OpenDevices,
    /// Send `Devices` with the opened fds.
    Grant {
        client: ClientId,
    },
    /// Drop DRM master, revoke the touch fd, close both.
    Revoke,
    Send {
        client: ClientId,
        msg: ServerMsg,
    },
    Disconnect {
        client: ClientId,
    },
    Key {
        code: u16,
        pressed: bool,
    },
    Backlight(BacklightLevel),
    /// Start or stop reading the internal keyboard's Fn key.
    WatchFn(bool),
    Log(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Usb {
    Unknown,
    Keyboard,
    Display,
}

#[derive(Debug)]
struct InFlight {
    id: ChildId,
    mode: Mode,
    deadline: Time,
}

#[derive(Debug)]
struct Pending {
    id: ClientId,
    standing: Standing,
    deadline: Time,
}

#[derive(Debug)]
struct Client {
    id: ClientId,
    standing: Standing,
    acquired: bool,
}

#[derive(Debug)]
struct Grant {
    since: Time,
    last_pong: Time,
    next_ping: Time,
    seq: u64,
    fn_sent: Option<bool>,
}

#[derive(Debug)]
enum Dev {
    Closed,
    /// `OpenDevices` is outstanding (`retry_at` None) or due at `retry_at`.
    Opening {
        until: Time,
        retry_at: Option<Time>,
    },
    Granted(Grant),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Drop {
    Gone,
    Hung,
    Replaced,
    LeftSeat,
}

#[derive(Debug)]
struct Backoff {
    failures: u32,
    until: Time,
    base: Duration,
    max: Duration,
}

impl Backoff {
    fn new((base, max): (Duration, Duration)) -> Self {
        Backoff {
            failures: 0,
            until: Duration::ZERO,
            base,
            max,
        }
    }

    fn fail(&mut self, now: Time) -> Duration {
        self.failures = self.failures.saturating_add(1);
        let delay = self
            .base
            .saturating_mul(1 << (self.failures - 1).min(16))
            .min(self.max);
        self.until = now + delay;
        delay
    }

    fn reset(&mut self) {
        self.failures = 0;
        self.until = Duration::ZERO;
    }
}

#[derive(Debug)]
pub struct Machine {
    usb: Usb,
    child: Option<InFlight>,
    alive: BTreeSet<ChildId>,
    next_child: ChildId,
    keyboard: Backoff,
    display: Backoff,
    pending: Vec<Pending>,
    client: Option<Client>,
    dev: Dev,
    held: BTreeSet<u16>,
    grace_until: Option<Time>,
    graces: VecDeque<Time>,
    stopping: bool,
    starved: bool,
    out: Vec<Action>,
}

impl Default for Machine {
    fn default() -> Self {
        Self::new()
    }
}

impl Machine {
    /// Knows nothing about the hardware, so the first step is keyboard mode.
    pub fn new() -> Self {
        Machine {
            usb: Usb::Unknown,
            child: None,
            alive: BTreeSet::new(),
            next_child: 0,
            keyboard: Backoff::new(KEYBOARD_BACKOFF),
            display: Backoff::new(DISPLAY_BACKOFF),
            pending: Vec::new(),
            client: None,
            dev: Dev::Closed,
            held: BTreeSet::new(),
            grace_until: None,
            graces: VecDeque::new(),
            stopping: false,
            starved: false,
            out: Vec::new(),
        }
    }

    pub fn handle(&mut self, now: Time, event: Event) -> Vec<Action> {
        self.event(now, event);
        self.timers(now);
        self.reconcile(now);
        std::mem::take(&mut self.out)
    }

    /// The next time `handle` has something to do without a new event.
    pub fn next_deadline(&self, now: Time) -> Option<Time> {
        let mut times = Vec::new();
        times.extend(self.child.as_ref().map(|c| c.deadline));
        times.extend(self.pending.iter().map(|p| p.deadline));
        match &self.dev {
            Dev::Granted(g) => times.push(g.next_ping.min(g.last_pong + PONG_TIMEOUT)),
            Dev::Opening {
                retry_at: Some(t), ..
            } => times.push(*t),
            _ => {}
        }
        times.extend(self.grace_until);
        if self.child.is_none() && self.usb != Usb::Keyboard {
            times.push(self.keyboard.until);
        }
        if self.wants_display() {
            times.push(self.display.until);
        }
        times.into_iter().filter(|&t| t > now).min()
    }

    pub fn status(&self) -> &'static str {
        match (&self.child, &self.dev, self.usb) {
            (Some(c), _, _) if c.mode == Mode::Display => "switching to display mode",
            (Some(_), _, _) => "switching to keyboard mode",
            (None, Dev::Granted(_), _) => "display mode, devices handed over",
            (None, _, Usb::Display) => "display mode",
            (None, _, Usb::Keyboard) => "keyboard mode (firmware keys)",
            (None, _, Usb::Unknown) => "keyboard mode failed, retrying",
        }
    }

    fn log(&mut self, message: impl Into<String>) {
        self.out.push(Action::Log(message.into()));
    }

    fn wants_display(&self) -> bool {
        self.client
            .as_ref()
            .is_some_and(|c| c.acquired && c.standing == Standing::Active)
    }

    fn granted(&self) -> bool {
        matches!(self.dev, Dev::Granted(_))
    }

    /// `None`: leave the bar as it is (grace period in display mode).
    fn desired(&self, now: Time) -> Option<Mode> {
        if self.wants_display() {
            return Some(if now < self.display.until {
                Mode::Keyboard
            } else {
                Mode::Display
            });
        }
        let displayish = self.usb == Usb::Display
            || self.child.as_ref().is_some_and(|c| c.mode == Mode::Display);
        if displayish && self.grace_until.is_some_and(|t| now < t) {
            None
        } else {
            Some(Mode::Keyboard)
        }
    }

    fn event(&mut self, now: Time, event: Event) {
        match event {
            Event::Tick => {}
            Event::Connected { id, standing } => self.connected(now, id, standing),
            Event::Standing { id, standing } => self.standing(now, id, standing),
            Event::Message { id, msg } => self.message(now, id, msg),
            Event::Disconnected { id } => self.gone(now, id, Drop::Gone),
            Event::Hung { id } => self.gone(now, id, Drop::Hung),
            Event::ChildExited { id, ok, config } => self.child_exited(now, id, ok, config),
            Event::Opened(result) => self.opened(now, result),
            Event::Observed {
                config,
                devices_present,
            } => self.observed(now, config, devices_present),
            Event::Hotplug => {
                self.keyboard.until = self.keyboard.until.min(now);
                if let Dev::Opening { retry_at, .. } = &mut self.dev {
                    *retry_at = retry_at.map(|t| t.min(now));
                }
            }
            Event::Resumed => {
                if let Dev::Granted(g) = &mut self.dev {
                    g.last_pong = now;
                    g.next_ping = now;
                }
            }
            Event::Fn(pressed) => {
                let client = self.client.as_ref().map(|c| c.id);
                if let (Dev::Granted(g), Some(client)) = (&mut self.dev, client) {
                    if g.fn_sent != Some(pressed) {
                        g.fn_sent = Some(pressed);
                        self.out.push(Action::Send {
                            client,
                            msg: ServerMsg::Fn { pressed },
                        });
                    }
                }
            }
            Event::Shutdown => self.shutdown(now),
        }
    }

    fn connected(&mut self, now: Time, id: ClientId, standing: Standing) {
        if standing == Standing::Refused {
            self.log("refused a client that doesn't own seat0's session");
            self.out.push(Action::Disconnect { client: id });
        } else if self.pending.len() >= MAX_PENDING {
            self.log("too many clients waiting for hello; refused one");
            self.out.push(Action::Disconnect { client: id });
        } else {
            self.pending.push(Pending {
                id,
                standing,
                deadline: now + HELLO_TIMEOUT,
            });
            self.out.push(Action::Send {
                client: id,
                msg: ServerMsg::Hello {
                    version: PROTOCOL_VERSION,
                },
            });
        }
    }

    fn standing(&mut self, now: Time, id: ClientId, standing: Standing) {
        if let Some(i) = self.pending.iter().position(|p| p.id == id) {
            if standing == Standing::Refused {
                self.pending.remove(i);
                self.out.push(Action::Disconnect { client: id });
            } else {
                self.pending[i].standing = standing;
            }
            return;
        }
        let Some(client) = self.client.as_mut().filter(|c| c.id == id) else {
            return;
        };
        if standing == Standing::Refused {
            self.log("client's user left seat0");
            self.drop_client(now, Drop::LeftSeat);
            return;
        }
        let was = std::mem::replace(&mut client.standing, standing);
        let acquired = client.acquired;
        if was == Standing::Active && standing != Standing::Active {
            self.log("session inactive");
            self.revoke(now);
            if acquired {
                self.notify(RevokeReason::SessionInactive);
            }
        } else if was != Standing::Active && standing == Standing::Active {
            self.log("session active");
        }
    }

    fn message(&mut self, now: Time, id: ClientId, msg: ClientMsg) {
        if let Some(i) = self.pending.iter().position(|p| p.id == id) {
            let pending = self.pending.remove(i);
            match msg {
                ClientMsg::Hello { version } if version == PROTOCOL_VERSION => {
                    if self.client.is_some() {
                        self.log("client replaced by a new connection");
                        self.drop_client(now, Drop::Replaced);
                    }
                    self.client = Some(Client {
                        id,
                        standing: pending.standing,
                        acquired: false,
                    });
                    self.log("client connected");
                }
                _ => {
                    self.log("client sent a bad hello");
                    self.out.push(Action::Disconnect { client: id });
                }
            }
            return;
        }
        let granted = self.granted();
        let Some(client) = self.client.as_mut().filter(|c| c.id == id) else {
            return;
        };
        match msg {
            ClientMsg::Hello { .. } => {
                self.log("client sent hello twice");
                self.drop_client(now, Drop::Gone);
            }
            ClientMsg::Acquire => {
                if !client.acquired {
                    client.acquired = true;
                    self.log("client acquired the display");
                }
            }
            ClientMsg::Release => {
                client.acquired = false;
                self.grace_until = None;
                self.display.until = self.display.until.max(now + RELEASE_HOLD);
                self.log("client released the display");
                self.revoke(now);
            }
            ClientMsg::Pong { seq } => {
                if let Dev::Granted(g) = &mut self.dev {
                    if seq <= g.seq {
                        g.last_pong = now;
                    }
                }
            }
            ClientMsg::Key { code, pressed } if granted && key_allowed(code) => {
                let changed = if pressed {
                    self.held.insert(code)
                } else {
                    self.held.remove(&code)
                };
                if changed {
                    self.out.push(Action::Key { code, pressed });
                }
            }
            ClientMsg::Key { .. } => {}
            ClientMsg::Backlight { level } => {
                if granted {
                    self.out.push(Action::Backlight(level));
                }
            }
        }
    }

    fn gone(&mut self, now: Time, id: ClientId, why: Drop) {
        if let Some(i) = self.pending.iter().position(|p| p.id == id) {
            self.pending.remove(i);
            self.out.push(Action::Disconnect { client: id });
        } else if self.client.as_ref().is_some_and(|c| c.id == id) {
            self.drop_client(now, why);
        }
    }

    fn drop_client(&mut self, now: Time, why: Drop) {
        let Some(client) = self.client.take() else {
            return;
        };
        self.out.push(Action::Disconnect { client: client.id });
        self.revoke(now);
        if !client.acquired {
            if why != Drop::Replaced {
                self.log("client disconnected");
            }
            return;
        }
        match why {
            Drop::Gone => {
                self.graces
                    .retain(|&t| now.saturating_sub(t) < GRACE_WINDOW);
                if self.graces.len() < MAX_GRACES {
                    self.graces.push_back(now);
                    self.grace_until = Some(now + GRACE);
                    self.log("client disconnected; waiting 3 s for it to come back");
                } else {
                    let delay = self.display.fail(now);
                    self.log(format!(
                        "client disconnected again, no grace left; display mode held off for {delay:?}"
                    ));
                }
            }
            Drop::Replaced => self.grace_until = Some(now + GRACE),
            Drop::Hung => {
                let delay = self.display.fail(now);
                self.log(format!(
                    "client hung; disconnected it, display mode held off for {delay:?}"
                ));
            }
            Drop::LeftSeat => {}
        }
    }

    /// Take the devices back and release keys. Idempotent.
    fn revoke(&mut self, now: Time) {
        for code in std::mem::take(&mut self.held) {
            self.out.push(Action::Key {
                code,
                pressed: false,
            });
        }
        match std::mem::replace(&mut self.dev, Dev::Closed) {
            Dev::Granted(g) => {
                if now.saturating_sub(g.since) >= STABLE_GRANT {
                    self.display.reset();
                }
                self.out.push(Action::Revoke);
                self.out.push(Action::WatchFn(false));
            }
            // A late `Opened(Ok)` finds `Closed` and is revoked then.
            Dev::Opening { .. } | Dev::Closed => {}
        }
    }

    fn notify(&mut self, reason: RevokeReason) {
        if let Some(client) = &self.client {
            self.out.push(Action::Send {
                client: client.id,
                msg: ServerMsg::Revoked { reason },
            });
        }
    }

    fn display_failed(&mut self, now: Time, reason: RevokeReason, what: &str) {
        self.revoke(now);
        if self.client.as_ref().is_some_and(|c| c.acquired) {
            self.notify(reason);
        }
        self.usb = Usb::Unknown;
        let delay = self.display.fail(now);
        self.log(format!(
            "{what}; firmware keys, display mode again in {delay:?} at the earliest"
        ));
    }

    fn keyboard_failed(&mut self, now: Time, what: &str) {
        self.usb = Usb::Unknown;
        let delay = self.keyboard.fail(now);
        self.log(format!("{what}; retrying keyboard mode in {delay:?}"));
    }

    fn child_exited(&mut self, now: Time, id: ChildId, ok: bool, config: Option<u8>) {
        self.alive.remove(&id);
        let mode = match &self.child {
            Some(c) if c.id == id => c.mode,
            _ => {
                self.log("abandoned mode switch finished; result ignored");
                // It may still have changed the configuration behind us.
                self.observed(now, config, true);
                return;
            }
        };
        self.child = None;
        match mode {
            Mode::Keyboard if ok && config == Some(1) => {
                self.usb = Usb::Keyboard;
                self.keyboard.reset();
                self.out.push(Action::Backlight(BacklightLevel::On));
                self.log("keyboard mode (firmware keys)");
            }
            Mode::Keyboard => self.keyboard_failed(now, "keyboard mode failed"),
            Mode::Display if ok && config == Some(2) => {
                self.usb = Usb::Display;
                self.log("display mode");
            }
            Mode::Display => {
                self.display_failed(now, RevokeReason::ModeSwitchFailed, "display mode failed")
            }
        }
    }

    fn opened(&mut self, now: Time, result: Opened) {
        let Dev::Opening { until, .. } = self.dev else {
            if result == Opened::Ok {
                self.out.push(Action::Revoke);
            }
            return;
        };
        match result {
            Opened::Ok => {
                let client = self.client.as_ref().map(|c| c.id);
                match client {
                    Some(client) if self.wants_display() && self.usb == Usb::Display => {
                        self.dev = Dev::Granted(Grant {
                            since: now,
                            last_pong: now,
                            next_ping: now + PING_INTERVAL,
                            seq: 0,
                            fn_sent: None,
                        });
                        self.grace_until = None;
                        self.out.push(Action::Grant { client });
                        self.out.push(Action::Backlight(BacklightLevel::On));
                        self.out.push(Action::WatchFn(true));
                        self.log("devices handed over");
                    }
                    _ => {
                        self.dev = Dev::Closed;
                        self.out.push(Action::Revoke);
                    }
                }
            }
            Opened::NotYet if now < until => {
                self.dev = Dev::Opening {
                    until,
                    retry_at: Some(now + OPEN_RETRY),
                }
            }
            Opened::NotYet => self.display_failed(
                now,
                RevokeReason::ModeSwitchFailed,
                "display devices did not appear",
            ),
            Opened::Failed => self.display_failed(
                now,
                RevokeReason::ModeSwitchFailed,
                "could not take the display devices",
            ),
        }
    }

    fn observed(&mut self, now: Time, config: Option<u8>, devices_present: bool) {
        if self.child.is_some() {
            return;
        }
        match self.usb {
            Usb::Keyboard if config != Some(1) => {
                self.log("Touch Bar is no longer in keyboard mode");
                self.usb = Usb::Unknown;
            }
            Usb::Display if config != Some(2) || (self.granted() && !devices_present) => {
                self.display_failed(now, RevokeReason::DeviceLost, "display device gone")
            }
            _ => {}
        }
    }

    fn shutdown(&mut self, now: Time) {
        self.stopping = true;
        self.revoke(now);
        self.child = None;
        for id in std::mem::take(&mut self.alive) {
            self.out.push(Action::Kill { id });
        }
        let clients = self.pending.drain(..).map(|p| p.id);
        let clients: Vec<_> = clients.chain(self.client.take().map(|c| c.id)).collect();
        for client in clients {
            self.out.push(Action::Disconnect { client });
        }
    }

    fn timers(&mut self, now: Time) {
        if self.child.as_ref().is_some_and(|c| now >= c.deadline) {
            let child = self.child.take().unwrap();
            self.out.push(Action::Kill { id: child.id });
            match child.mode {
                Mode::Keyboard => self.keyboard_failed(now, "keyboard switch timed out"),
                Mode::Display => self.display_failed(
                    now,
                    RevokeReason::ModeSwitchFailed,
                    "display switch timed out",
                ),
            }
        }

        let mut expired = Vec::new();
        self.pending.retain(|p| {
            let keep = now < p.deadline;
            if !keep {
                expired.push(p.id);
            }
            keep
        });
        for client in expired {
            self.log("client sent no hello");
            self.out.push(Action::Disconnect { client });
        }

        let client = self.client.as_ref().map(|c| c.id);
        if let (Dev::Granted(g), Some(client)) = (&mut self.dev, client) {
            if now >= g.last_pong + PONG_TIMEOUT {
                self.drop_client(now, Drop::Hung);
            } else if now >= g.next_ping {
                g.seq += 1;
                g.next_ping = now + PING_INTERVAL;
                let seq = g.seq;
                self.out.push(Action::Send {
                    client,
                    msg: ServerMsg::Ping { seq },
                });
            }
        }

        if let Dev::Opening {
            until,
            retry_at: Some(t),
        } = self.dev
        {
            if now >= t {
                self.dev = Dev::Opening {
                    until,
                    retry_at: None,
                };
                self.out.push(Action::OpenDevices);
            }
        }

        if self.grace_until.is_some_and(|t| now >= t) {
            self.grace_until = None;
            if self.client.is_none() {
                self.log("no client came back");
            }
        }
    }

    fn reconcile(&mut self, now: Time) {
        if self.stopping {
            return;
        }
        let desired = self.desired(now);
        if desired != Some(Mode::Display) {
            self.revoke(now);
        }
        if let Some(child) = &self.child {
            if child.mode == Mode::Display && desired == Some(Mode::Keyboard) {
                let id = child.id;
                self.child = None;
                self.usb = Usb::Unknown;
                self.out.push(Action::Kill { id });
                self.log("keyboard mode wanted; abandoning the display switch");
            } else {
                return;
            }
        }
        match desired {
            Some(Mode::Keyboard) if self.usb != Usb::Keyboard && now >= self.keyboard.until => {
                self.spawn(now, Mode::Keyboard)
            }
            Some(Mode::Display) if self.usb != Usb::Display => self.spawn(now, Mode::Display),
            Some(Mode::Display) if matches!(self.dev, Dev::Closed) => {
                self.dev = Dev::Opening {
                    until: now + OPEN_TIMEOUT,
                    retry_at: None,
                };
                self.out.push(Action::OpenDevices);
            }
            _ => {}
        }
    }

    fn spawn(&mut self, now: Time, mode: Mode) {
        if self.alive.len() >= MAX_CHILDREN {
            if !self.starved {
                self.starved = true;
                self.log("earlier mode switches are still stuck; waiting for them");
            }
            return;
        }
        self.starved = false;
        let id = self.next_child;
        self.next_child += 1;
        self.alive.insert(id);
        let timeout = match mode {
            Mode::Keyboard => KEYBOARD_TIMEOUT,
            Mode::Display => DISPLAY_TIMEOUT,
        };
        self.child = Some(InFlight {
            id,
            mode,
            deadline: now + timeout,
        });
        self.out.push(Action::Spawn { id, mode });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: ClientId = 100;
    const B: ClientId = 101;

    struct H {
        m: Machine,
        now: Time,
    }

    impl H {
        /// Started, keyboard mode confirmed.
        fn ready() -> H {
            let mut h = H {
                m: Machine::new(),
                now: Duration::from_secs(1000),
            };
            let out = h.ev(Event::Tick);
            let id = spawned(&out, Mode::Keyboard).expect("keyboard first");
            h.exit(id, 1);
            assert_eq!(h.m.next_deadline(h.now), None, "no idle wakeups");
            h
        }

        fn ev(&mut self, event: Event) -> Vec<Action> {
            self.m.handle(self.now, event)
        }

        fn at(&mut self, millis: u64) -> Vec<Action> {
            self.now += ms(millis);
            self.ev(Event::Tick)
        }

        fn exit(&mut self, id: ChildId, config: u8) -> Vec<Action> {
            self.ev(Event::ChildExited {
                id,
                ok: true,
                config: Some(config),
            })
        }

        fn msg(&mut self, id: ClientId, msg: ClientMsg) -> Vec<Action> {
            self.ev(Event::Message { id, msg })
        }

        fn connect(&mut self, id: ClientId) -> Vec<Action> {
            let out = self.ev(Event::Connected {
                id,
                standing: Standing::Active,
            });
            assert!(sent(&out, id, &ServerMsg::Hello { version: 1 }));
            self.msg(id, ClientMsg::Hello { version: 1 })
        }

        /// Client `id` connected, acquired, display mode, devices handed over.
        fn granted(id: ClientId) -> H {
            let mut h = H::ready();
            h.connect(id);
            let out = h.msg(id, ClientMsg::Acquire);
            let child = spawned(&out, Mode::Display).expect("display switch");
            h.grant_after(child, id);
            h
        }

        fn grant_after(&mut self, child: ChildId, id: ClientId) {
            let out = self.exit(child, 2);
            assert!(out.contains(&Action::OpenDevices), "{out:?}");
            let out = self.ev(Event::Opened(Opened::Ok));
            assert!(out.contains(&Action::Grant { client: id }), "{out:?}");
        }

        /// Answer pings for `secs` seconds.
        fn alive_for(&mut self, id: ClientId, secs: u64) {
            for _ in 0..secs {
                let out = self.at(1000);
                for a in out {
                    if let Action::Send {
                        msg: ServerMsg::Ping { seq },
                        ..
                    } = a
                    {
                        self.msg(id, ClientMsg::Pong { seq });
                    }
                }
            }
        }
    }

    fn spawned(out: &[Action], mode: Mode) -> Option<ChildId> {
        out.iter().find_map(|a| match a {
            Action::Spawn { id, mode: m } if *m == mode => Some(*id),
            _ => None,
        })
    }

    fn any_spawn(out: &[Action]) -> bool {
        out.iter().any(|a| matches!(a, Action::Spawn { .. }))
    }

    fn sent(out: &[Action], client: ClientId, msg: &ServerMsg) -> bool {
        out.contains(&Action::Send {
            client,
            msg: msg.clone(),
        })
    }

    fn revoked(out: &[Action], reason: RevokeReason) -> bool {
        out.iter().any(|a| {
            matches!(a, Action::Send { msg: ServerMsg::Revoked { reason: r }, .. } if *r == reason)
        })
    }

    #[test]
    fn starts_in_keyboard_mode_and_needs_acquire_for_display() {
        let mut h = H::ready();
        assert!(!any_spawn(&h.connect(A)));
        assert!(!any_spawn(&h.at(10_000)));
        assert_eq!(h.m.status(), "keyboard mode (firmware keys)");
    }

    #[test]
    fn keyboard_retries_forever_with_backoff() {
        let mut h = H {
            m: Machine::new(),
            now: Duration::ZERO,
        };
        let mut id = spawned(&h.ev(Event::Tick), Mode::Keyboard).unwrap();
        let mut delays = Vec::new();
        for _ in 0..12 {
            h.ev(Event::ChildExited {
                id,
                ok: false,
                config: Some(0),
            });
            let start = h.now;
            loop {
                let next = h.m.next_deadline(h.now).expect("retry is scheduled");
                h.now = next;
                if let Some(next_id) = spawned(&h.ev(Event::Tick), Mode::Keyboard) {
                    id = next_id;
                    break;
                }
            }
            delays.push((h.now - start).as_millis());
        }
        assert_eq!(&delays[..7], &[500, 1000, 2000, 4000, 8000, 16000, 30000]);
        assert_eq!(*delays.last().unwrap(), 30000);
        h.exit(id, 1);
        assert_eq!(h.m.next_deadline(h.now), None);
    }

    #[test]
    fn keyboard_success_is_verified_by_config() {
        let mut h = H {
            m: Machine::new(),
            now: Duration::ZERO,
        };
        let id = spawned(&h.ev(Event::Tick), Mode::Keyboard).unwrap();
        // Script said ok, but the device is still in display mode.
        h.exit(id, 2);
        assert_eq!(h.m.usb, Usb::Unknown);
        assert!(spawned(&h.at(500), Mode::Keyboard).is_some());
    }

    #[test]
    fn absent_touch_bar_counts_as_keyboard_failure() {
        let mut h = H {
            m: Machine::new(),
            now: Duration::ZERO,
        };
        let id = spawned(&h.ev(Event::Tick), Mode::Keyboard).unwrap();
        h.ev(Event::ChildExited {
            id,
            ok: true,
            config: None,
        });
        assert!(spawned(&h.at(500), Mode::Keyboard).is_some());
    }

    #[test]
    fn acquire_switches_hands_over_and_sends_fn() {
        let mut h = H::ready();
        h.connect(A);
        let out = h.msg(A, ClientMsg::Acquire);
        let child = spawned(&out, Mode::Display).unwrap();
        let out = h.exit(child, 2);
        assert!(out.contains(&Action::OpenDevices));
        let out = h.ev(Event::Opened(Opened::Ok));
        assert!(out.contains(&Action::Grant { client: A }));
        assert!(out.contains(&Action::Backlight(BacklightLevel::On)));
        assert!(out.contains(&Action::WatchFn(true)));
        let out = h.ev(Event::Fn(false));
        assert!(sent(&out, A, &ServerMsg::Fn { pressed: false }));
        assert!(h.ev(Event::Fn(false)).is_empty());
        let out = h.ev(Event::Fn(true));
        assert!(sent(&out, A, &ServerMsg::Fn { pressed: true }));
        // Acquire is idempotent.
        assert!(h.msg(A, ClientMsg::Acquire).is_empty());
    }

    #[test]
    fn release_means_keyboard_now() {
        let mut h = H::granted(A);
        let out = h.msg(A, ClientMsg::Release);
        assert!(out.contains(&Action::Revoke));
        assert!(out.contains(&Action::WatchFn(false)));
        let child = spawned(&out, Mode::Keyboard).expect("no grace on release");
        let out = h.exit(child, 1);
        assert!(out.contains(&Action::Backlight(BacklightLevel::On)));
        assert_eq!(h.m.next_deadline(h.now), None);
    }

    #[test]
    fn acquire_right_after_release_waits() {
        let mut h = H::granted(A);
        let child = spawned(&h.msg(A, ClientMsg::Release), Mode::Keyboard).unwrap();
        h.msg(A, ClientMsg::Acquire);
        assert!(!any_spawn(&h.exit(child, 1)));
        assert!(h.m.next_deadline(h.now).is_some());
        assert!(spawned(&h.at(3_000), Mode::Display).is_some());
    }

    #[test]
    fn disconnect_gets_a_grace_then_keyboard() {
        let mut h = H::granted(A);
        let out = h.ev(Event::Disconnected { id: A });
        assert!(out.contains(&Action::Revoke));
        assert!(!any_spawn(&out));
        assert!(!any_spawn(&h.at(2_999)));
        assert!(spawned(&h.at(1), Mode::Keyboard).is_some());
    }

    #[test]
    fn reconnect_within_grace_needs_no_mode_switch() {
        let mut h = H::granted(A);
        h.ev(Event::Disconnected { id: A });
        h.at(2_000);
        h.connect(B);
        let out = h.msg(B, ClientMsg::Acquire);
        assert!(!any_spawn(&out));
        assert!(out.contains(&Action::OpenDevices));
        let out = h.ev(Event::Opened(Opened::Ok));
        assert!(out.contains(&Action::Grant { client: B }));
        // The grace is over once handed over; nothing fires at its end.
        assert!(!any_spawn(&h.at(1_500)));
    }

    #[test]
    fn reconnect_without_acquire_still_ends_in_keyboard() {
        let mut h = H::granted(A);
        h.ev(Event::Disconnected { id: A });
        h.connect(B);
        assert!(spawned(&h.at(3_000), Mode::Keyboard).is_some());
    }

    #[test]
    fn at_most_two_graces_per_minute() {
        let mut h = H::granted(A);
        let mut id = A;
        for _ in 0..2 {
            assert!(!any_spawn(&h.ev(Event::Disconnected { id })));
            h.at(1_000);
            id += 1;
            h.connect(id);
            h.msg(id, ClientMsg::Acquire);
            h.ev(Event::Opened(Opened::Ok));
        }
        // Third disconnect within 60 s: keyboard immediately.
        let out = h.ev(Event::Disconnected { id });
        assert!(spawned(&out, Mode::Keyboard).is_some(), "{out:?}");
    }

    #[test]
    fn graces_come_back_after_the_window() {
        let mut h = H::granted(A);
        let mut id = A;
        for round in 0..3 {
            h.ev(Event::Disconnected { id });
            h.at(1_000);
            id += 1;
            h.connect(id);
            h.msg(id, ClientMsg::Acquire);
            let out = h.ev(Event::Opened(Opened::Ok));
            assert!(out.contains(&Action::Grant { client: id }), "round {round}");
            h.alive_for(id, 31);
        }
    }

    #[test]
    fn hung_client_by_missing_pongs() {
        let mut h = H::granted(A);
        h.msg(
            A,
            ClientMsg::Key {
                code: 30,
                pressed: true,
            },
        );
        let out = h.at(1_000);
        assert!(sent(&out, A, &ServerMsg::Ping { seq: 1 }));
        h.at(1_000);
        h.at(1_000);
        let out = h.at(999);
        assert!(!out.contains(&Action::Revoke));
        let out = h.at(1);
        assert!(out.contains(&Action::Disconnect { client: A }));
        assert!(out.contains(&Action::Revoke));
        assert!(out.contains(&Action::Key {
            code: 30,
            pressed: false
        }));
        assert!(
            spawned(&out, Mode::Keyboard).is_some(),
            "no grace when hung"
        );
    }

    #[test]
    fn pongs_keep_the_grant_and_stale_seqs_dont_count() {
        let mut h = H::granted(A);
        h.alive_for(A, 20);
        assert!(h.m.granted());
        // A pong for a ping never sent doesn't count.
        h.msg(A, ClientMsg::Pong { seq: 999 });
        for _ in 0..4 {
            h.at(1_000);
        }
        assert!(!h.m.granted());
    }

    #[test]
    fn blocked_send_is_a_hang() {
        let mut h = H::granted(A);
        let out = h.ev(Event::Hung { id: A });
        assert!(out.contains(&Action::Revoke));
        assert!(spawned(&out, Mode::Keyboard).is_some());
    }

    #[test]
    fn hang_holds_off_the_next_display_mode() {
        let mut h = H::granted(A);
        let out = h.ev(Event::Hung { id: A });
        let kb = spawned(&out, Mode::Keyboard).unwrap();
        h.exit(kb, 1);
        h.connect(B);
        assert!(!any_spawn(&h.msg(B, ClientMsg::Acquire)));
        assert!(spawned(&h.at(1_000), Mode::Display).is_some());
    }

    #[test]
    fn session_inactive_revokes_then_regrants() {
        let mut h = H::granted(A);
        let out = h.ev(Event::Standing {
            id: A,
            standing: Standing::Waiting,
        });
        assert!(out.contains(&Action::Revoke));
        assert!(revoked(&out, RevokeReason::SessionInactive));
        let kb = spawned(&out, Mode::Keyboard).expect("keyboard now");
        h.exit(kb, 1);
        assert!(!any_spawn(&h.at(10_000)), "no pings or switches while away");
        let out = h.ev(Event::Standing {
            id: A,
            standing: Standing::Active,
        });
        let child = spawned(&out, Mode::Display).expect("acquire stays in force");
        h.grant_after(child, A);
    }

    #[test]
    fn user_leaving_seat_drops_the_client_without_grace() {
        let mut h = H::granted(A);
        let out = h.ev(Event::Standing {
            id: A,
            standing: Standing::Refused,
        });
        assert!(out.contains(&Action::Disconnect { client: A }));
        assert!(spawned(&out, Mode::Keyboard).is_some());
    }

    #[test]
    fn device_lost_revokes_and_reswitches_with_backoff() {
        let mut h = H::granted(A);
        let out = h.ev(Event::Observed {
            config: Some(2),
            devices_present: false,
        });
        assert!(out.contains(&Action::Revoke));
        assert!(revoked(&out, RevokeReason::DeviceLost));
        let kb = spawned(&out, Mode::Keyboard).unwrap();
        assert!(!any_spawn(&h.exit(kb, 1)));
        assert!(!any_spawn(&h.at(999)));
        let child = spawned(&h.at(1), Mode::Display).unwrap();
        h.grant_after(child, A);
        // Lost again soon: the backoff doubles.
        let out = h.ev(Event::Observed {
            config: Some(1),
            devices_present: true,
        });
        let kb = spawned(&out, Mode::Keyboard).unwrap();
        h.exit(kb, 1);
        assert!(!any_spawn(&h.at(1_999)));
        assert!(spawned(&h.at(1), Mode::Display).is_some());
    }

    #[test]
    fn stable_grant_forgets_earlier_failures() {
        let mut h = H::granted(A);
        h.m.display.failures = 5;
        h.alive_for(A, 31);
        let out = h.ev(Event::Observed {
            config: Some(1),
            devices_present: true,
        });
        let kb = spawned(&out, Mode::Keyboard).unwrap();
        h.exit(kb, 1);
        assert!(spawned(&h.at(1_000), Mode::Display).is_some());
    }

    #[test]
    fn display_switch_failure_goes_to_keyboard_and_retries() {
        let mut h = H::ready();
        h.connect(A);
        let mut child = spawned(&h.msg(A, ClientMsg::Acquire), Mode::Display).unwrap();
        for wait in [1_000, 2_000, 4_000] {
            let out = h.ev(Event::ChildExited {
                id: child,
                ok: false,
                config: Some(1),
            });
            assert!(revoked(&out, RevokeReason::ModeSwitchFailed));
            let kb = spawned(&out, Mode::Keyboard).expect("keyboard after failure");
            h.exit(kb, 1);
            assert!(!any_spawn(&h.at(wait - 1)));
            child = spawned(&h.at(1), Mode::Display).unwrap();
        }
    }

    #[test]
    fn touch_node_may_lag_the_card() {
        let mut h = H::ready();
        h.connect(A);
        let child = spawned(&h.msg(A, ClientMsg::Acquire), Mode::Display).unwrap();
        h.exit(child, 2);
        assert!(h.ev(Event::Opened(Opened::NotYet)).is_empty());
        assert_eq!(h.at(99), vec![]);
        assert_eq!(h.at(1), vec![Action::OpenDevices]);
        let out = h.ev(Event::Opened(Opened::Ok));
        assert!(out.contains(&Action::Grant { client: A }));
    }

    #[test]
    fn devices_that_never_appear_are_a_failure() {
        let mut h = H::ready();
        h.connect(A);
        let child = spawned(&h.msg(A, ClientMsg::Acquire), Mode::Display).unwrap();
        h.exit(child, 2);
        let mut out = h.ev(Event::Opened(Opened::NotYet));
        for _ in 0..60 {
            out = h.at(100);
            if out.contains(&Action::OpenDevices) {
                out = h.ev(Event::Opened(Opened::NotYet));
            }
            if any_spawn(&out) {
                break;
            }
        }
        assert!(revoked(&out, RevokeReason::ModeSwitchFailed));
        assert!(spawned(&out, Mode::Keyboard).is_some());
    }

    #[test]
    fn busy_card_is_a_failure_with_backoff() {
        let mut h = H::ready();
        h.connect(A);
        let child = spawned(&h.msg(A, ClientMsg::Acquire), Mode::Display).unwrap();
        h.exit(child, 2);
        let out = h.ev(Event::Opened(Opened::Failed));
        assert!(revoked(&out, RevokeReason::ModeSwitchFailed));
        let kb = spawned(&out, Mode::Keyboard).unwrap();
        h.exit(kb, 1);
        assert!(spawned(&h.at(1_000), Mode::Display).is_some());
    }

    #[test]
    fn keyboard_request_preempts_a_display_switch() {
        let mut h = H::ready();
        h.connect(A);
        let display = spawned(&h.msg(A, ClientMsg::Acquire), Mode::Display).unwrap();
        let out = h.msg(A, ClientMsg::Release);
        assert!(out.contains(&Action::Kill { id: display }));
        let kb = spawned(&out, Mode::Keyboard).expect("keyboard without waiting");
        // The killed display child's late result changes nothing.
        let out = h.exit(display, 2);
        assert!(out.iter().all(|a| matches!(a, Action::Log(_))), "{out:?}");
        h.exit(kb, 1);
        assert_eq!(h.m.usb, Usb::Keyboard);
    }

    #[test]
    fn late_abandoned_switch_that_left_display_mode_is_undone() {
        let mut h = H::ready();
        h.connect(A);
        let display = spawned(&h.msg(A, ClientMsg::Acquire), Mode::Display).unwrap();
        let kb = spawned(&h.msg(A, ClientMsg::Release), Mode::Keyboard).unwrap();
        h.exit(kb, 1);
        // The killed display switch was stuck in the kernel and lands last.
        let out = h.exit(display, 2);
        assert!(spawned(&out, Mode::Keyboard).is_some());
    }

    #[test]
    fn session_change_during_a_switch() {
        let mut h = H::ready();
        h.connect(A);
        let display = spawned(&h.msg(A, ClientMsg::Acquire), Mode::Display).unwrap();
        let out = h.ev(Event::Standing {
            id: A,
            standing: Standing::Waiting,
        });
        assert!(out.contains(&Action::Kill { id: display }));
        let kb = spawned(&out, Mode::Keyboard).unwrap();
        // Back before keyboard mode is confirmed: keyboard isn't interrupted.
        let out = h.ev(Event::Standing {
            id: A,
            standing: Standing::Active,
        });
        assert!(!any_spawn(&out));
        let child = spawned(&h.exit(kb, 1), Mode::Display).unwrap();
        h.grant_after(child, A);
    }

    #[test]
    fn disconnect_during_a_switch_uses_the_grace() {
        let mut h = H::ready();
        h.connect(A);
        let display = spawned(&h.msg(A, ClientMsg::Acquire), Mode::Display).unwrap();
        assert!(h
            .ev(Event::Disconnected { id: A })
            .iter()
            .all(|a| !matches!(a, Action::Kill { .. })));
        h.at(1_000);
        h.exit(display, 2);
        let out = h.at(2_000);
        assert!(spawned(&out, Mode::Keyboard).is_some());
    }

    #[test]
    fn grace_expiry_during_a_switch_kills_it() {
        let mut h = H::ready();
        h.connect(A);
        let display = spawned(&h.msg(A, ClientMsg::Acquire), Mode::Display).unwrap();
        h.ev(Event::Disconnected { id: A });
        let out = h.at(3_000);
        assert!(out.contains(&Action::Kill { id: display }));
        assert!(spawned(&out, Mode::Keyboard).is_some());
    }

    #[test]
    fn device_lost_during_a_switch_is_judged_by_the_result() {
        let mut h = H::ready();
        h.connect(A);
        let display = spawned(&h.msg(A, ClientMsg::Acquire), Mode::Display).unwrap();
        let out = h.ev(Event::Observed {
            config: None,
            devices_present: false,
        });
        assert!(!out
            .iter()
            .any(|a| matches!(a, Action::Kill { .. } | Action::Spawn { .. })));
        let out = h.ev(Event::ChildExited {
            id: display,
            ok: true,
            config: None,
        });
        assert!(revoked(&out, RevokeReason::ModeSwitchFailed));
        assert!(spawned(&out, Mode::Keyboard).is_some());
    }

    #[test]
    fn hung_children_are_killed_and_bounded() {
        let mut h = H {
            m: Machine::new(),
            now: Duration::ZERO,
        };
        let mut kills = Vec::new();
        let mut spawns = vec![spawned(&h.ev(Event::Tick), Mode::Keyboard).unwrap()];
        for _ in 0..20 {
            let out = h.at(10_000);
            kills.extend(
                out.iter()
                    .filter(|a| matches!(a, Action::Kill { .. }))
                    .cloned(),
            );
            spawns.extend(spawned(&out, Mode::Keyboard));
        }
        assert_eq!(spawns.len(), MAX_CHILDREN);
        assert_eq!(kills.len(), MAX_CHILDREN);
        // One of them finally dies: room for another attempt.
        let out = h.ev(Event::ChildExited {
            id: spawns[0],
            ok: false,
            config: None,
        });
        let id = spawned(&out, Mode::Keyboard).expect("retry after a reap");
        h.exit(id, 1);
        assert_eq!(h.m.usb, Usb::Keyboard);
    }

    #[test]
    fn display_child_timeout_is_a_display_failure() {
        let mut h = H::ready();
        h.connect(A);
        let display = spawned(&h.msg(A, ClientMsg::Acquire), Mode::Display).unwrap();
        let out = h.at(DISPLAY_TIMEOUT.as_millis() as u64);
        assert!(out.contains(&Action::Kill { id: display }));
        assert!(revoked(&out, RevokeReason::ModeSwitchFailed));
        assert!(spawned(&out, Mode::Keyboard).is_some());
    }

    #[test]
    fn replacement_client_takes_over_without_a_switch() {
        let mut h = H::granted(A);
        h.msg(
            A,
            ClientMsg::Key {
                code: 42,
                pressed: true,
            },
        );
        h.ev(Event::Connected {
            id: B,
            standing: Standing::Active,
        });
        let out = h.msg(B, ClientMsg::Hello { version: 1 });
        assert!(out.contains(&Action::Disconnect { client: A }));
        assert!(out.contains(&Action::Revoke));
        assert!(out.contains(&Action::Key {
            code: 42,
            pressed: false
        }));
        assert!(!any_spawn(&out));
        let out = h.msg(B, ClientMsg::Acquire);
        assert!(out.contains(&Action::OpenDevices));
        h.ev(Event::Opened(Opened::Ok));
        // Replacement doesn't use up the disconnect graces.
        assert!(h.m.graces.is_empty());
        // Messages from the old connection are ignored.
        assert!(h.msg(A, ClientMsg::Release).is_empty());
    }

    #[test]
    fn replacement_that_never_acquires_ends_in_keyboard() {
        let mut h = H::granted(A);
        h.connect(B);
        assert!(spawned(&h.at(3_000), Mode::Keyboard).is_some());
    }

    #[test]
    fn admission() {
        let mut h = H::ready();
        let out = h.ev(Event::Connected {
            id: 1,
            standing: Standing::Refused,
        });
        assert_eq!(out[1], Action::Disconnect { client: 1 });
        for id in 2..2 + MAX_PENDING as u64 {
            h.ev(Event::Connected {
                id,
                standing: Standing::Waiting,
            });
        }
        let out = h.ev(Event::Connected {
            id: 99,
            standing: Standing::Active,
        });
        assert!(out.contains(&Action::Disconnect { client: 99 }));
        // Pending connections without hello time out.
        let out = h.at(2_000);
        assert_eq!(
            out.iter()
                .filter(|a| matches!(a, Action::Disconnect { .. }))
                .count(),
            MAX_PENDING
        );
        // Wrong version or a message before hello: disconnected.
        h.ev(Event::Connected {
            id: 7,
            standing: Standing::Active,
        });
        assert!(h
            .msg(7, ClientMsg::Hello { version: 2 })
            .contains(&Action::Disconnect { client: 7 }));
        h.ev(Event::Connected {
            id: 8,
            standing: Standing::Active,
        });
        assert!(h
            .msg(8, ClientMsg::Acquire)
            .contains(&Action::Disconnect { client: 8 }));
    }

    #[test]
    fn waiting_client_acquires_when_its_session_becomes_active() {
        let mut h = H::ready();
        h.ev(Event::Connected {
            id: A,
            standing: Standing::Waiting,
        });
        h.msg(A, ClientMsg::Hello { version: 1 });
        assert!(!any_spawn(&h.msg(A, ClientMsg::Acquire)));
        let out = h.ev(Event::Standing {
            id: A,
            standing: Standing::Active,
        });
        assert!(spawned(&out, Mode::Display).is_some());
    }

    #[test]
    fn keys() {
        let mut h = H::ready();
        h.connect(A);
        let press = |code| ClientMsg::Key {
            code,
            pressed: true,
        };
        // Not granted yet.
        assert!(h.msg(A, press(30)).is_empty());
        assert!(h.m.held.is_empty());
        let mut h = H::granted(A);
        assert_eq!(
            h.msg(A, press(30)),
            vec![Action::Key {
                code: 30,
                pressed: true
            }]
        );
        assert!(h.msg(A, press(30)).is_empty(), "already held");
        assert!(h.msg(A, press(KEY_SYSRQ)).is_empty());
        assert!(h.msg(A, press(0x110)).is_empty(), "BTN_LEFT");
        assert!(h.msg(A, press(0)).is_empty());
        assert!(h.msg(A, press(0x2ff)).is_empty());
        assert!(h
            .msg(
                A,
                ClientMsg::Key {
                    code: 31,
                    pressed: false
                }
            )
            .is_empty());
        h.msg(A, press(0x1d0));
        let out = h.ev(Event::Disconnected { id: A });
        let released: Vec<_> = out
            .iter()
            .filter(|a| matches!(a, Action::Key { pressed: false, .. }))
            .collect();
        assert_eq!(released.len(), 2);
    }

    #[test]
    fn key_table() {
        assert!(key_exists(1) && key_exists(0x2bd) && key_exists(0x1d0));
        assert!(!key_exists(0x100) && !key_exists(0x2c0) && !key_exists(84));
        assert!(!key_allowed(KEY_SYSRQ));
    }

    #[test]
    fn backlight_only_from_a_granted_client() {
        let mut h = H::ready();
        h.connect(A);
        let dim = ClientMsg::Backlight {
            level: BacklightLevel::Dim,
        };
        assert!(h.msg(A, dim.clone()).is_empty());
        let mut h = H::granted(A);
        assert_eq!(h.msg(A, dim), vec![Action::Backlight(BacklightLevel::Dim)]);
    }

    #[test]
    fn resume_does_not_count_as_missed_pongs() {
        let mut h = H::granted(A);
        h.at(3_500);
        let out = h.ev(Event::Resumed);
        assert!(sent(&out, A, &ServerMsg::Ping { seq: 2 }));
        assert!(h.m.granted());
        h.msg(A, ClientMsg::Pong { seq: 2 });
        h.at(3_999);
        assert!(h.m.granted());
    }

    #[test]
    fn config_drift_in_keyboard_mode_is_corrected() {
        let mut h = H::ready();
        let out = h.ev(Event::Observed {
            config: Some(2),
            devices_present: true,
        });
        assert!(spawned(&out, Mode::Keyboard).is_some());
    }

    #[test]
    fn hotplug_cuts_the_keyboard_backoff_short() {
        let mut h = H {
            m: Machine::new(),
            now: Duration::ZERO,
        };
        let id = spawned(&h.ev(Event::Tick), Mode::Keyboard).unwrap();
        h.ev(Event::ChildExited {
            id,
            ok: false,
            config: None,
        });
        assert!(spawned(&h.ev(Event::Hotplug), Mode::Keyboard).is_some());
    }

    #[test]
    fn shutdown_revokes_and_kills_without_new_switches() {
        let mut h = H::granted(A);
        h.msg(
            A,
            ClientMsg::Key {
                code: 30,
                pressed: true,
            },
        );
        let out = h.ev(Event::Shutdown);
        assert!(out.contains(&Action::Revoke));
        assert!(out.contains(&Action::Key {
            code: 30,
            pressed: false
        }));
        assert!(out.contains(&Action::Disconnect { client: A }));
        assert!(!any_spawn(&out));
        assert!(!any_spawn(&h.at(10_000)));
    }

    #[test]
    fn late_open_result_after_release_is_revoked() {
        let mut h = H::ready();
        h.connect(A);
        let child = spawned(&h.msg(A, ClientMsg::Acquire), Mode::Display).unwrap();
        h.exit(child, 2);
        h.msg(A, ClientMsg::Release);
        let out = h.ev(Event::Opened(Opened::Ok));
        assert!(out.contains(&Action::Revoke));
        assert!(!out.iter().any(|a| matches!(a, Action::Grant { .. })));
    }
}
