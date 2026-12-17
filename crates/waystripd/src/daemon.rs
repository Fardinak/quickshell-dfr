//! The I/O shell around [`Machine`]: one epoll loop that turns sockets,
//! uevents, logind, child exits and timers into events and executes the
//! resulting actions. Nothing here blocks; mode switches run as children.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, Permissions};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use nix::errno::Errno;
use nix::sys::epoll::{Epoll, EpollCreateFlags, EpollEvent, EpollFlags, EpollTimeout};
use nix::sys::socket::{
    accept4, bind, getsockopt, listen, socket, sockopt, AddressFamily, Backlog, SockFlag, SockType,
    UnixAddr,
};
use nix::time::{clock_gettime, ClockId};
use waystrip_proto::{BacklightLevel, ClientMsg, Received, ServerMsg};

use crate::devices::{self, Held, Open, Paths};
use crate::fnkey::FnWatch;
use crate::kernel::Kernel;
use crate::logind::Seat;
use crate::machine::{Action, ChildId, ClientId, Event, Machine, Opened, Standing, Time};
use crate::notify::Notifier;
use crate::uevent;

pub const MODE_SCRIPT: &str = "/usr/lib/waystrip/waystrip-touchbar-mode";
pub const MODE_SCRIPT_ENV: &str = "WAYSTRIP_MODE_SCRIPT";

#[derive(Debug, Clone)]
pub struct Config {
    pub socket: PathBuf,
    pub mode_script: PathBuf,
    pub paths: Paths,
}

impl Config {
    pub fn from_env() -> Self {
        let env = |name, default: &str| {
            std::env::var_os(name).map_or_else(|| PathBuf::from(default), PathBuf::from)
        };
        Config {
            socket: env(waystrip_proto::SOCKET_ENV, waystrip_proto::SOCKET_PATH),
            mode_script: env(MODE_SCRIPT_ENV, MODE_SCRIPT),
            paths: Paths::default(),
        }
    }
}

/// Everything privileged or global, so tests can substitute fakes.
pub struct Platform {
    pub seat: Box<dyn Seat>,
    pub kernel: Box<dyn Kernel>,
    /// Kernel uevents (netlink), or anything that delivers them as datagrams.
    pub uevents: OwnedFd,
    /// Becomes readable when the daemon should stop (a signalfd).
    pub stop: OwnedFd,
    pub notifier: Notifier,
}

const LISTENER: u64 = 1;
const STOP: u64 = 2;
const UEVENTS: u64 = 3;
const SEAT: u64 = 4;
const KIND: u64 = 0xff << 56;
const CLIENT: u64 = 1 << 56;
const CHILD: u64 = 2 << 56;
const FN: u64 = 3 << 56;

pub fn monotonic() -> Time {
    clock(ClockId::CLOCK_MONOTONIC)
}

fn clock(id: ClockId) -> Time {
    let ts = clock_gettime(id).expect("clock_gettime");
    Duration::new(ts.tv_sec() as u64, ts.tv_nsec() as u32)
}

/// Suspended time: `CLOCK_BOOTTIME` counts it, `CLOCK_MONOTONIC` doesn't.
fn suspended() -> Time {
    clock(ClockId::CLOCK_BOOTTIME).saturating_sub(monotonic())
}

struct Conn {
    fd: OwnedFd,
    uid: u32,
}

struct Proc {
    child: Child,
    _pidfd: OwnedFd,
}

pub fn run(config: Config, platform: Platform) -> Result<()> {
    Daemon::new(config, platform)?.run()
}

struct Daemon {
    cfg: Config,
    seat: Box<dyn Seat>,
    kernel: Box<dyn Kernel>,
    uevents: OwnedFd,
    _stop: OwnedFd,
    notifier: Notifier,
    epoll: Epoll,
    _listener: OwnedFd,
    listener_fd: RawFd,
    clients: HashMap<ClientId, Conn>,
    next_client: ClientId,
    children: HashMap<ChildId, Proc>,
    held: Option<Held>,
    backlight: Sender<BacklightLevel>,
    fn_watch: FnWatch,
    machine: Machine,
    queue: VecDeque<Event>,
    status: &'static str,
    suspended: Time,
    next_watchdog: Option<Time>,
    last_refusal_log: Option<Time>,
    stopping: bool,
}

/// Clients have no reason to pass us fds, and closing a hostile one (a file on
/// the client's own FUSE mount) could block the loop. Accepted sockets inherit
/// this. Needs Linux 6.16.
fn refuse_fds(socket: &OwnedFd) {
    const SO_PASSRIGHTS: libc::c_int = 83;
    let off: libc::c_int = 0;
    // SAFETY: a valid fd and a c_int option value.
    let r = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            SO_PASSRIGHTS,
            (&raw const off).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if r < 0 {
        eprintln!("SO_PASSRIGHTS: {}", io::Error::last_os_error());
    }
}

fn listen_at(path: &Path) -> Result<OwnedFd> {
    let fd = socket(
        AddressFamily::Unix,
        SockType::SeqPacket,
        SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC,
        None,
    )?;
    refuse_fds(&fd);
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    bind(fd.as_raw_fd(), &UnixAddr::new(path)?).with_context(|| format!("binding {path:?}"))?;
    // Anyone may connect; peers are checked with SO_PEERCRED and logind.
    fs::set_permissions(path, Permissions::from_mode(0o666))?;
    listen(&fd, Backlog::new(16)?)?;
    Ok(fd)
}

fn pidfd_open(pid: u32) -> io::Result<OwnedFd> {
    // SAFETY: plain syscall; returns a new fd we own.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the kernel just gave us this fd.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

/// Backlight writes are USB requests that can block for seconds, so a worker
/// thread does them, skipping to the latest level.
fn backlight_worker(paths: Paths) -> Sender<BacklightLevel> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        while let Ok(mut level) = rx.recv() {
            while let Ok(newer) = rx.try_recv() {
                level = newer;
            }
            if let Err(e) = devices::set_backlight(&paths, level) {
                eprintln!("backlight: {e}");
            }
        }
    });
    tx
}

impl Daemon {
    fn new(cfg: Config, p: Platform) -> Result<Self> {
        let epoll = Epoll::new(EpollCreateFlags::EPOLL_CLOEXEC)?;
        let listener = listen_at(&cfg.socket)?;
        let watch =
            |fd: BorrowedFd, token| epoll.add(fd, EpollEvent::new(EpollFlags::EPOLLIN, token));
        watch(listener.as_fd(), LISTENER)?;
        watch(p.stop.as_fd(), STOP)?;
        watch(p.uevents.as_fd(), UEVENTS)?;
        // SAFETY: the seat's fd lives as long as the seat, which outlives the loop.
        watch(unsafe { BorrowedFd::borrow_raw(p.seat.fd()) }, SEAT)?;
        let now = monotonic();
        Ok(Daemon {
            listener_fd: listener.as_raw_fd(),
            _listener: listener,
            next_watchdog: p.notifier.watchdog.map(|_| now),
            backlight: backlight_worker(cfg.paths.clone()),
            cfg,
            seat: p.seat,
            kernel: p.kernel,
            uevents: p.uevents,
            _stop: p.stop,
            notifier: p.notifier,
            epoll,
            clients: HashMap::new(),
            next_client: 1,
            children: HashMap::new(),
            held: None,
            fn_watch: FnWatch::default(),
            machine: Machine::new(),
            queue: VecDeque::from([Event::Tick]),
            status: "",
            suspended: suspended(),
            last_refusal_log: None,
            stopping: false,
        })
    }

    fn run(mut self) -> Result<()> {
        eprintln!("listening on {}", self.cfg.socket.display());
        self.notifier.send("READY=1");
        let mut events = [EpollEvent::empty(); 32];
        loop {
            let now = monotonic();
            self.process(now);
            if self.stopping {
                break;
            }
            let status = self.machine.status();
            if status != self.status {
                self.status = status;
                self.notifier.send(&format!("STATUS={status}"));
            }
            let n = match self.epoll.wait(&mut events, self.timeout(now)) {
                Ok(n) => n,
                Err(Errno::EINTR) => 0,
                Err(e) => return Err(e.into()),
            };
            let now = monotonic();
            self.housekeeping(now);
            for event in &events[..n] {
                self.ready(event.data(), now);
            }
            self.queue.push_back(Event::Tick);
        }
        self.notifier.send("STOPPING=1");
        eprintln!("stopped");
        Ok(())
    }

    fn timeout(&self, now: Time) -> EpollTimeout {
        let deadline = [
            self.machine.next_deadline(now),
            self.next_watchdog,
            self.seat.timeout(),
        ]
        .into_iter()
        .flatten()
        .min();
        match deadline {
            None => EpollTimeout::NONE,
            Some(t) => {
                let ms = t.saturating_sub(now).as_nanos().div_ceil(1_000_000);
                EpollTimeout::try_from(ms.min(i32::MAX as u128) as i32).unwrap_or(EpollTimeout::MAX)
            }
        }
    }

    fn housekeeping(&mut self, now: Time) {
        let suspended = suspended();
        if suspended > self.suspended + Duration::from_secs(1) {
            eprintln!("resumed from suspend; checking the Touch Bar");
            self.queue.push_back(Event::Resumed);
            self.queue.push_back(self.observe());
        }
        self.suspended = suspended;

        if let (Some(due), Some(interval)) = (self.next_watchdog, self.notifier.watchdog) {
            if now >= due {
                self.notifier.send("WATCHDOG=1");
                self.next_watchdog = Some(now + interval);
                // Cheap, and catches anything uevents didn't tell us.
                self.queue.push_back(self.observe());
            }
        }
        if self.seat.timeout().is_some_and(|t| now >= t) {
            self.seat_changed();
        }
    }

    fn observe(&self) -> Event {
        Event::Observed {
            config: devices::read_config(&self.cfg.paths),
            devices_present: self.held.as_ref().is_none_or(Held::present),
        }
    }

    fn process(&mut self, now: Time) {
        while let Some(event) = self.queue.pop_front() {
            for action in self.machine.handle(now, event) {
                self.execute(action);
            }
        }
    }

    fn ready(&mut self, token: u64, now: Time) {
        let id = token & !KIND;
        match token & KIND {
            CLIENT => self.client_ready(id),
            CHILD => self.child_ready(id),
            FN => {
                self.fn_watch.read(id, self.kernel.as_ref());
                self.queue.push_back(Event::Fn(self.fn_watch.pressed()));
            }
            _ => match token {
                LISTENER => self.accept(now),
                STOP => {
                    eprintln!("stopping");
                    self.stopping = true;
                    self.queue.push_back(Event::Shutdown);
                }
                UEVENTS => self.uevents(),
                SEAT => self.seat_changed(),
                _ => {}
            },
        }
    }

    fn accept(&mut self, now: Time) {
        for _ in 0..16 {
            let fd = match accept4(
                self.listener_fd,
                SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC,
            ) {
                // SAFETY: accept4 returned a new fd we own.
                Ok(fd) => unsafe { OwnedFd::from_raw_fd(fd) },
                Err(Errno::EINTR | Errno::ECONNABORTED) => continue,
                Err(Errno::EAGAIN) => return,
                Err(e) => {
                    eprintln!("accept failed: {e}");
                    return;
                }
            };
            let Ok(uid) = getsockopt(&fd, sockopt::PeerCredentials).map(|c| c.uid()) else {
                continue;
            };
            let standing = self.seat.standing(uid, true);
            if standing == Standing::Refused {
                // Closed right away, and logged at most every 10 s, so local
                // users can't make us hold fds or flood the journal.
                if self
                    .last_refusal_log
                    .is_none_or(|t| now >= t + Duration::from_secs(10))
                {
                    self.last_refusal_log = Some(now);
                    eprintln!("refused a connection from uid {uid}: not seat0's user");
                }
                continue;
            }
            let id = self.next_client;
            self.next_client += 1;
            let token = CLIENT | id;
            if let Err(e) = self
                .epoll
                .add(fd.as_fd(), EpollEvent::new(EpollFlags::EPOLLIN, token))
            {
                eprintln!("epoll: {e}");
                continue;
            }
            self.clients.insert(id, Conn { fd, uid });
            self.queue.push_back(Event::Connected { id, standing });
        }
    }

    fn client_ready(&mut self, id: ClientId) {
        for _ in 0..32 {
            let Some(conn) = self.clients.get(&id) else {
                return;
            };
            match waystrip_proto::recv::<ClientMsg>(conn.fd.as_raw_fd()) {
                Ok(Received::Message(msg, _fds)) => {
                    self.queue.push_back(Event::Message { id, msg })
                }
                Ok(Received::Empty) => return,
                Ok(Received::Closed) | Err(_) => {
                    self.clients.remove(&id);
                    self.queue.push_back(Event::Disconnected { id });
                    return;
                }
            }
        }
    }

    fn child_ready(&mut self, id: ChildId) {
        let Some(proc) = self.children.get_mut(&id) else {
            return;
        };
        let ok = match proc.child.try_wait() {
            Ok(Some(status)) => status.success(),
            Ok(None) => return,
            Err(_) => false,
        };
        self.children.remove(&id);
        let config = devices::read_config(&self.cfg.paths);
        self.queue.push_back(Event::ChildExited { id, ok, config });
    }

    fn uevents(&mut self) {
        let summary = uevent::drain(&self.uevents);
        if summary.relevant {
            self.queue.push_back(self.observe());
        }
        if summary.touch_bar_added {
            self.queue.push_back(Event::Hotplug);
        }
        if summary.input_added && self.fn_watch.active() {
            self.scan_fn();
        }
    }

    fn seat_changed(&mut self) {
        self.seat.flush();
        for (&id, conn) in &self.clients {
            let standing = self.seat.standing(conn.uid, false);
            self.queue.push_back(Event::Standing { id, standing });
        }
    }

    fn scan_fn(&mut self) {
        for (id, fd) in self.fn_watch.scan(&self.cfg.paths, self.kernel.as_ref()) {
            // SAFETY: FnWatch keeps the file open until it's dropped, which
            // also removes it from the epoll set.
            let fd = unsafe { BorrowedFd::borrow_raw(fd) };
            if let Err(e) = self
                .epoll
                .add(fd, EpollEvent::new(EpollFlags::EPOLLIN, FN | id))
            {
                eprintln!("epoll: {e}");
            }
        }
        self.queue.push_back(Event::Fn(self.fn_watch.pressed()));
    }

    fn send(&mut self, client: ClientId, msg: &ServerMsg, fds: &[RawFd]) {
        let Some(conn) = self.clients.get(&client) else {
            return;
        };
        if let Err(e) = waystrip_proto::send(conn.fd.as_raw_fd(), msg, fds) {
            let hung = e.downcast_ref::<Errno>() == Some(&Errno::EAGAIN);
            self.clients.remove(&client);
            self.queue.push_back(if hung {
                Event::Hung { id: client }
            } else {
                Event::Disconnected { id: client }
            });
        }
    }

    fn spawn(&mut self, id: ChildId, mode: crate::machine::Mode) {
        let spawned = Command::new(&self.cfg.mode_script)
            .arg(mode.arg())
            .stdin(Stdio::null())
            .env_remove("NOTIFY_SOCKET")
            .env_remove("WATCHDOG_USEC")
            .env_remove("WATCHDOG_PID")
            .spawn();
        let result = spawned.and_then(|mut child| match pidfd_open(child.id()) {
            Ok(pidfd) => Ok((child, pidfd)),
            Err(e) => {
                let _ = child.kill();
                Err(e)
            }
        });
        match result {
            Ok((child, pidfd)) => {
                let event = EpollEvent::new(EpollFlags::EPOLLIN, CHILD | id);
                if let Err(e) = self.epoll.add(pidfd.as_fd(), event) {
                    eprintln!("epoll: {e}");
                }
                self.children.insert(
                    id,
                    Proc {
                        child,
                        _pidfd: pidfd,
                    },
                );
            }
            Err(e) => {
                eprintln!("can't run {}: {e}", self.cfg.mode_script.display());
                let config = devices::read_config(&self.cfg.paths);
                self.queue.push_back(Event::ChildExited {
                    id,
                    ok: false,
                    config,
                });
            }
        }
    }

    fn execute(&mut self, action: Action) {
        match action {
            Action::Spawn { id, mode } => self.spawn(id, mode),
            Action::Kill { id } => {
                if let Some(proc) = self.children.get_mut(&id) {
                    let _ = proc.child.kill();
                }
            }
            Action::OpenDevices => {
                if let Some(old) = self.held.take() {
                    old.revoke(self.kernel.as_ref());
                }
                let result = match devices::open(&self.cfg.paths, self.kernel.as_ref()) {
                    Open::Ok(held) => {
                        self.held = Some(held);
                        Opened::Ok
                    }
                    Open::NotYet(_) => Opened::NotYet,
                    Open::Failed(e) => {
                        eprintln!("{e}");
                        Opened::Failed
                    }
                };
                self.queue.push_back(Event::Opened(result));
            }
            Action::Grant { client } => {
                if let Some(held) = &self.held {
                    let fds = [held.card.as_raw_fd(), held.touch.as_raw_fd()];
                    self.send(client, &ServerMsg::Devices, &fds);
                }
            }
            Action::Revoke => {
                if let Some(held) = self.held.take() {
                    held.revoke(self.kernel.as_ref());
                    eprintln!("devices revoked");
                }
            }
            Action::Send { client, msg } => self.send(client, &msg, &[]),
            Action::Disconnect { client } => {
                self.clients.remove(&client);
            }
            Action::Key { code, pressed } => {
                if let Err(e) = self.kernel.emit(code, pressed) {
                    eprintln!("virtual keyboard: {e}");
                }
            }
            Action::Backlight(level) => {
                let _ = self.backlight.send(level);
            }
            Action::WatchFn(true) => self.scan_fn(),
            Action::WatchFn(false) => self.fn_watch.stop(),
            Action::Log(message) => eprintln!("{message}"),
        }
    }
}
