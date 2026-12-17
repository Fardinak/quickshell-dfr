//! A fake `waystripd` speaking the real session protocol to the real `waystrip`
//! binary, with fake devices (`WAYSTRIP_FAKE_DEVICES=1`): a memfd laid out
//! like the panel's dumb buffer, and a pipe of raw `input_event`s.
//!
//! Tests that need `/usr/bin/quickshell` are `#[ignore]`d; run them with
//! `cargo test -p waystrip --test harness -- --ignored --test-threads=1`.
//! Screenshots go to `$WAYSTRIP_TEST_OUT` (default: the target directory).

use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use nix::sys::signal::{kill, Signal};
use nix::sys::socket::{
    accept, bind, listen, socket, AddressFamily, Backlog, SockFlag, SockType, UnixAddr,
};
use nix::unistd::Pid;
use waystrip_proto::{ClientMsg, Received, ServerMsg, PROTOCOL_VERSION};

const WIDTH: usize = 2008;
const HEIGHT: usize = 60;
const PITCH: usize = 64;

const KEY_ESC: u16 = 1;
const KEY_F1: u16 = 59;
const KEY_F12: u16 = 88;
const KEY_VOLUMEUP: u16 = 115;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn have_quickshell() -> bool {
    Command::new("quickshell")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

pub fn out_dir() -> PathBuf {
    let dir = std::env::var_os("WAYSTRIP_TEST_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_TARGET_TMPDIR")).to_path_buf());
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct Harness {
    dir: PathBuf,
    listener: OwnedFd,
    conn: Option<OwnedFd>,
    child: Child,
    panel: Option<OwnedFd>,
    touch: Option<OwnedFd>,
    ping: u64,
}

impl Harness {
    /// Starts waystrip in a private runtime dir. `config` is config.toml.
    fn start(config: Option<&str>) -> Harness {
        let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR"));
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = runtime.join(format!("qwt-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        std::fs::create_dir_all(dir.join("config/waystrip")).unwrap();
        if let Some(config) = config {
            std::fs::write(dir.join("config/waystrip/config.toml"), config).unwrap();
        }
        let session = dir.join("s.sock");
        let listener = socket(
            AddressFamily::Unix,
            SockType::SeqPacket,
            SockFlag::SOCK_CLOEXEC,
            None,
        )
        .unwrap();
        bind(listener.as_raw_fd(), &UnixAddr::new(&session).unwrap()).unwrap();
        listen(&listener, Backlog::new(4).unwrap()).unwrap();

        let log = std::fs::File::create(dir.join("waystrip.log")).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_waystrip"))
            .env("XDG_RUNTIME_DIR", &dir)
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("WAYSTRIP_DATA_DIR", repo().join("share/waystrip"))
            .env(waystrip_proto::SOCKET_ENV, &session)
            .env("WAYSTRIP_FAKE_DEVICES", "1")
            .env("RUST_LOG", "info")
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        Harness {
            dir,
            listener,
            conn: None,
            child,
            panel: None,
            touch: None,
            ping: 0,
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("waystrip.log")).unwrap_or_default()
    }

    fn pid(&self) -> i32 {
        self.child.id() as i32
    }

    fn accept(&mut self) {
        assert!(
            readable(self.listener.as_fd(), Duration::from_secs(10)),
            "waystrip never connected\n{}",
            self.log()
        );
        let fd = accept(self.listener.as_raw_fd()).unwrap();
        // SAFETY: accept returned a new fd.
        let fd = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) };
        self.conn = Some(fd);
        assert_eq!(
            self.recv(Duration::from_secs(5)),
            Some(ClientMsg::Hello {
                version: PROTOCOL_VERSION
            })
        );
        self.send(
            &ServerMsg::Hello {
                version: PROTOCOL_VERSION,
            },
            &[],
        );
    }

    fn send(&self, message: &ServerMsg, fds: &[i32]) {
        waystrip_proto::send(self.conn.as_ref().unwrap().as_raw_fd(), message, fds).unwrap();
    }

    /// Next message other than Pong; None on timeout. Panics on EOF.
    fn recv(&mut self, timeout: Duration) -> Option<ClientMsg> {
        let deadline = Instant::now() + timeout;
        loop {
            let fd = self.conn.as_ref().unwrap();
            if !readable(
                fd.as_fd(),
                deadline.saturating_duration_since(Instant::now()),
            ) {
                return None;
            }
            match waystrip_proto::recv::<ClientMsg>(fd.as_raw_fd()).unwrap() {
                Received::Message(ClientMsg::Pong { .. }, _) => continue,
                Received::Message(message, _) => return Some(message),
                Received::Empty => continue,
                Received::Closed => panic!("waystrip disconnected\n{}", self.log()),
            }
        }
    }

    fn expect(&mut self, wanted: ClientMsg, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            match self.recv(deadline.saturating_duration_since(Instant::now())) {
                Some(message) if message == wanted => return,
                Some(other) => eprintln!("(skipping {other:?} while waiting for {wanted:?})"),
                None => panic!("no {wanted:?} within {timeout:?}\n{}", self.log()),
            }
        }
    }

    /// Asserts nothing but pongs arrive for `duration`.
    fn quiet(&mut self, duration: Duration) {
        if let Some(message) = self.recv(duration) {
            panic!("unexpected {message:?}\n{}", self.log());
        }
    }

    /// Pings and waits for the pong, as waystripd's hang detection does.
    fn ping(&mut self) {
        self.ping += 1;
        let seq = self.ping;
        self.send(&ServerMsg::Ping { seq }, &[]);
        let fd = self.conn.as_ref().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while readable(
            fd.as_fd(),
            deadline.saturating_duration_since(Instant::now()),
        ) {
            if let Received::Message(ClientMsg::Pong { seq: got }, _) =
                waystrip_proto::recv::<ClientMsg>(fd.as_raw_fd()).unwrap()
            {
                if got == seq {
                    return;
                }
            }
        }
        panic!("no pong");
    }

    /// Sends Devices: a fresh memfd panel and touch pipe.
    fn grant(&mut self) {
        let panel =
            nix::sys::memfd::memfd_create(c"panel", nix::sys::memfd::MemFdCreateFlag::MFD_CLOEXEC)
                .unwrap();
        nix::unistd::ftruncate(&panel, (PITCH * 4 * WIDTH) as i64).unwrap();
        let (touch_read, touch_write) = nix::unistd::pipe().unwrap();
        self.send(
            &ServerMsg::Devices,
            &[panel.as_raw_fd(), touch_read.as_raw_fd()],
        );
        self.panel = Some(panel);
        self.touch = Some(touch_write);
    }

    fn revoke(&mut self) {
        self.send(
            &ServerMsg::Revoked {
                reason: waystrip_proto::RevokeReason::SessionInactive,
            },
            &[],
        );
        self.touch = None;
    }

    /// The panel contents, rotated back to landscape XRGB.
    fn frame(&self) -> Vec<u32> {
        let mut bytes = vec![0u8; PITCH * 4 * WIDTH];
        nix::sys::uio::pread(self.panel.as_ref().unwrap(), &mut bytes, 0).unwrap();
        let portrait: Vec<u32> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        let mut frame = vec![0; WIDTH * HEIGHT];
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                frame[y * WIDTH + x] = portrait[x * PITCH + (HEIGHT - 1 - y)];
            }
        }
        frame
    }

    fn screenshot(&self, name: &str) -> (PathBuf, Vec<u32>) {
        let frame = self.frame();
        let path = out_dir().join(name);
        let file = std::fs::File::create(&path).unwrap();
        let mut encoder = png::Encoder::new(file, WIDTH as u32, HEIGHT as u32);
        encoder.set_color(png::ColorType::Rgb);
        let mut writer = encoder.write_header().unwrap();
        let rgb: Vec<u8> = frame
            .iter()
            .flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8])
            .collect();
        writer.write_image_data(&rgb).unwrap();
        eprintln!("screenshot: {}", path.display());
        (path, frame)
    }

    fn touch_events(&self, events: &[(u16, u16, i32)]) {
        let mut bytes = Vec::new();
        for &(kind, code, value) in events {
            bytes.extend_from_slice(&[0u8; 16]);
            bytes.extend_from_slice(&kind.to_ne_bytes());
            bytes.extend_from_slice(&code.to_ne_bytes());
            bytes.extend_from_slice(&value.to_ne_bytes());
        }
        nix::unistd::write(self.touch.as_ref().unwrap(), &bytes).unwrap();
    }

    fn touch_down(&self, slot: i32, x: i32, y: i32) {
        self.touch_events(&[
            (3, 0x2f, slot),
            (3, 0x39, slot + 100),
            (3, 0x35, x),
            (3, 0x36, y),
            (0, 0, 0),
        ]);
    }

    fn touch_move(&self, slot: i32, x: i32) {
        self.touch_events(&[(3, 0x2f, slot), (3, 0x35, x), (0, 0, 0)]);
    }

    fn touch_up(&self, slot: i32) {
        self.touch_events(&[(3, 0x2f, slot), (3, 0x39, -1), (0, 0, 0)]);
    }

    fn tap_expect(&mut self, x: i32, code: u16) {
        self.touch_down(0, x, 30);
        self.expect(
            ClientMsg::Key {
                code,
                pressed: true,
            },
            Duration::from_secs(3),
        );
        self.touch_up(0);
        self.expect(
            ClientMsg::Key {
                code,
                pressed: false,
            },
            Duration::from_secs(3),
        );
    }

    fn control(&self) -> BufReader<UnixStream> {
        let stream = UnixStream::connect(self.dir.join("waystrip/control.sock")).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        BufReader::new(stream)
    }

    /// The shell process (waystrip's only child).
    fn shell_pid(&self) -> Option<i32> {
        let children =
            std::fs::read_to_string(format!("/proc/{0}/task/{0}/children", self.pid())).ok()?;
        children.split_whitespace().next()?.parse().ok()
    }

    fn wait_for_shell(&self, not: Option<i32>, timeout: Duration) -> i32 {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(pid) = self.shell_pid().filter(|&pid| Some(pid) != not) {
                return pid;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("no (new) shell within {timeout:?}\n{}", self.log());
    }

    fn wait_for_content(&self, timeout: Duration) -> Vec<u32> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let frame = self.frame();
            if frame.iter().filter(|&&p| p & 0xffffff != 0).count() > 1000 {
                std::thread::sleep(Duration::from_millis(500));
                return self.frame();
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("panel stayed black\n{}", self.log());
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = kill(Pid::from_raw(self.pid()), Signal::SIGTERM);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && self.child.try_wait().ok().flatten().is_none() {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            eprintln!("--- waystrip log ---\n{}", self.log());
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn readable(fd: std::os::fd::BorrowedFd, timeout: Duration) -> bool {
    let mut fds = [PollFd::new(fd, PollFlags::POLLIN)];
    let timeout = PollTimeout::try_from(timeout.as_millis().min(60_000) as i32).unwrap();
    poll(&mut fds, timeout).unwrap_or(0) > 0
}

fn cpu_ticks(pid: i32) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    let fields: Vec<&str> = stat
        .rsplit_once(')')
        .map(|(_, rest)| rest.split_whitespace().collect())
        .unwrap_or_default();
    // utime and stime are fields 14 and 15; `rest` starts at field 3.
    fields
        .get(11)
        .and_then(|u| u.parse::<u64>().ok())
        .unwrap_or(0)
        + fields
            .get(12)
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
}

/// CPU use of each pid over `duration`, in percent of one core.
fn cpu_percent(pids: &[i32], duration: Duration) -> Vec<f64> {
    // SAFETY: sysconf has no preconditions.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    let before: Vec<u64> = pids.iter().map(|&p| cpu_ticks(p)).collect();
    std::thread::sleep(duration);
    pids.iter()
        .zip(before)
        .map(|(&p, b)| (cpu_ticks(p) - b) as f64 / hz / duration.as_secs_f64() * 100.0)
        .collect()
}

// ---- tests that need no shell -------------------------------------------

#[test]
fn without_a_surface_nothing_is_acquired_and_keys_are_refused() {
    let mut h = Harness::start(Some("command = [\"sleep\", \"1000\"]\n"));
    h.accept();
    h.ping();
    let mut control = h.control();
    let mut line = String::new();
    control.read_line(&mut line).unwrap();
    assert_eq!(
        line,
        "{\"type\":\"state\",\"fn\":false,\"display\":false}\n"
    );
    control
        .get_mut()
        .write_all(b"{\"type\":\"key\",\"key\":\"F1\"}\n")
        .unwrap();
    line.clear();
    control.read_line(&mut line).unwrap();
    assert!(line.contains("not active"), "{line}");
    control
        .get_mut()
        .write_all(b"{\"type\":\"backlight\",\"level\":\"dim\"}\n")
        .unwrap();
    line.clear();
    control.read_line(&mut line).unwrap();
    assert!(line.contains("not active"), "{line}");
    h.send(&ServerMsg::Fn { pressed: true }, &[]);
    line.clear();
    control.read_line(&mut line).unwrap();
    assert!(line.contains("\"fn\":true"), "{line}");
    h.quiet(Duration::from_millis(500));
}

#[test]
fn reconnects_when_waystripd_appears_late_and_after_it_restarts() {
    let mut h = Harness::start(Some("command = [\"sleep\", \"1000\"]\n"));
    std::thread::sleep(Duration::from_millis(1500));
    h.accept();
    h.conn = None; // waystripd "crashes"
    h.accept();
    h.ping();
}

#[test]
fn sigterm_exits_fast() {
    let mut h = Harness::start(Some("command = [\"sleep\", \"1000\"]\n"));
    h.accept();
    let shell = h.wait_for_shell(None, Duration::from_secs(5));
    let start = Instant::now();
    kill(Pid::from_raw(h.pid()), Signal::SIGTERM).unwrap();
    let status = h.child.wait().unwrap();
    assert!(status.success(), "{status}");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
    assert!(kill(Pid::from_raw(shell), None).is_err(), "shell survived");
}

// ---- tests that run the real Quickshell ---------------------------------

fn quickshell_harness() -> Option<Harness> {
    if !have_quickshell() {
        eprintln!("quickshell not installed; skipping");
        return None;
    }
    let mut h = Harness::start(std::env::var("WAYSTRIP_TEST_CONFIG").ok().as_deref());
    h.accept();
    h.expect(ClientMsg::Acquire, Duration::from_secs(20));
    h.grant();
    h.wait_for_content(Duration::from_secs(10));
    Some(h)
}

/// Centres of keys in the default shell (see share/waystrip/touchbar/shell.qml).
const ESC_X: i32 = 8 + 68;
const VOLUMEUP_X: i32 = 2008 - 8 - 52;
fn f_key_x(n: i32) -> i32 {
    let left = 8 + 136 + 8;
    let width = (2008 - 8 - left - 11 * 8) as f64 / 12.0;
    (left as f64 + (n - 1) as f64 * (width + 8.0) + width / 2.0) as i32
}

#[test]
#[ignore = "runs /usr/bin/quickshell"]
fn default_shell_renders_and_sends_keys() {
    let Some(mut h) = quickshell_harness() else {
        return;
    };
    assert!(
        h.log().contains("default") || h.log().contains("share/waystrip"),
        "{}",
        h.log()
    );
    let (_, normal) = h.screenshot("touchbar-normal.png");
    h.ping();

    h.tap_expect(ESC_X, KEY_ESC);
    h.tap_expect(VOLUMEUP_X, KEY_VOLUMEUP);

    // Sliding off a key releases it; the drag stays with the surface.
    h.touch_down(1, VOLUMEUP_X, 30);
    h.expect(
        ClientMsg::Key {
            code: KEY_VOLUMEUP,
            pressed: true,
        },
        Duration::from_secs(3),
    );
    h.touch_move(1, 1000);
    h.expect(
        ClientMsg::Key {
            code: KEY_VOLUMEUP,
            pressed: false,
        },
        Duration::from_secs(3),
    );
    h.touch_up(1);
    h.quiet(Duration::from_millis(300));

    h.send(&ServerMsg::Fn { pressed: true }, &[]);
    std::thread::sleep(Duration::from_millis(700));
    let (_, function) = h.screenshot("touchbar-fn.png");
    assert_ne!(normal, function, "Fn did not change the row");
    h.tap_expect(f_key_x(1), KEY_F1);
    h.tap_expect(f_key_x(12), KEY_F12);
    h.tap_expect(ESC_X, KEY_ESC);
    h.send(&ServerMsg::Fn { pressed: false }, &[]);
    std::thread::sleep(Duration::from_millis(700));
    h.tap_expect(VOLUMEUP_X, KEY_VOLUMEUP);

    // A held key is released when the display goes away; nothing more is sent.
    h.touch_down(0, VOLUMEUP_X, 30);
    h.expect(
        ClientMsg::Key {
            code: KEY_VOLUMEUP,
            pressed: true,
        },
        Duration::from_secs(3),
    );
    h.revoke();
    std::thread::sleep(Duration::from_millis(500));
    h.grant();
    let again = h.wait_for_content(Duration::from_secs(5));
    let differing: Vec<usize> = (0..again.len())
        // The clock and battery may change meanwhile.
        .filter(|&i| !(160..500).contains(&(i % WIDTH)) && again[i] != normal[i])
        .collect();
    if let (Some(first), Some(last)) = (differing.first(), differing.last()) {
        h.screenshot("touchbar-regrant.png");
        panic!(
            "{} pixels differ after the new device, x {}..{}",
            differing.len(),
            first % WIDTH,
            last % WIDTH
        );
    }
    h.quiet(Duration::from_millis(500));
}

#[test]
#[ignore = "runs /usr/bin/quickshell"]
fn killed_shell_restarts_then_crash_loop_releases() {
    let Some(mut h) = quickshell_harness() else {
        return;
    };
    let first = h.wait_for_shell(None, Duration::from_secs(1));
    kill(Pid::from_raw(first), Signal::SIGKILL).unwrap();
    let second = h.wait_for_shell(Some(first), Duration::from_secs(5));
    eprintln!("restarted: {first} -> {second}");
    // A single quick restart remaps before the release delay: no flapping.
    let start = Instant::now();
    loop {
        match h.recv(Duration::from_millis(200)) {
            None if start.elapsed() > Duration::from_secs(4) => break,
            None => continue,
            Some(ClientMsg::Release) => {
                // Slow machine: then it must come back.
                eprintln!("released during a single restart (slow start)");
                h.expect(ClientMsg::Acquire, Duration::from_secs(10));
                break;
            }
            Some(other) => panic!("unexpected {other:?}"),
        }
    }

    // Keep killing it: the restart delay grows past the release delay.
    let mut pid = second;
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
        if let Some(ClientMsg::Release) = h.recv(Duration::from_millis(100)) {
            break;
        }
        assert!(Instant::now() < deadline, "never released\n{}", h.log());
        if let Some(next) = h.shell_pid().filter(|&p| p != pid) {
            pid = next;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    eprintln!("released after the crash loop");
}

#[test]
#[ignore = "runs /usr/bin/quickshell"]
fn stopped_shell_is_detected_and_replaced() {
    let Some(mut h) = quickshell_harness() else {
        return;
    };
    let first = h.wait_for_shell(None, Duration::from_secs(1));
    assert!(
        h.log().contains("xdg_wm_base"),
        "Quickshell did not bind xdg_wm_base"
    );
    kill(Pid::from_raw(first), Signal::SIGSTOP).unwrap();
    let start = Instant::now();
    let second = h.wait_for_shell(Some(first), Duration::from_secs(15));
    eprintln!(
        "hung shell {first} replaced by {second} after {:.1} s",
        start.elapsed().as_secs_f64()
    );
    assert!(h.log().contains("hung"), "{}", h.log());
    h.ping();
    // It maps again (Acquire is still in force; maybe re-sent after a release).
    std::thread::sleep(Duration::from_secs(2));
    h.tap_expect(ESC_X, KEY_ESC);
}

#[test]
#[ignore = "runs /usr/bin/quickshell"]
fn sigterm_releases() {
    let Some(mut h) = quickshell_harness() else {
        return;
    };
    let shell = h.wait_for_shell(None, Duration::from_secs(1));
    let start = Instant::now();
    kill(Pid::from_raw(h.pid()), Signal::SIGTERM).unwrap();
    h.expect(ClientMsg::Release, Duration::from_secs(2));
    let status = h.child.wait().unwrap();
    assert!(status.success());
    eprintln!("exited {:?} after SIGTERM", start.elapsed());
    assert!(start.elapsed() < Duration::from_secs(2));
    std::thread::sleep(Duration::from_millis(100));
    assert!(kill(Pid::from_raw(shell), None).is_err(), "shell survived");
}

#[test]
#[ignore = "runs /usr/bin/quickshell"]
fn toplevel_is_fullscreen_and_gets_touch() {
    if !have_quickshell() {
        return;
    }
    let qml = repo().join("crates/waystrip/tests/toplevel.qml");
    let config = format!(
        "command = [\"quickshell\", \"-p\", \"{}\"]\n",
        qml.display()
    );
    let mut h = Harness::start(Some(&config));
    h.accept();
    h.expect(ClientMsg::Acquire, Duration::from_secs(20));
    h.grant();
    let frame = h.wait_for_content(Duration::from_secs(10));
    h.screenshot("touchbar-toplevel.png");
    let blue = 0x204080;
    let corners = [0, WIDTH - 1, (HEIGHT - 1) * WIDTH, HEIGHT * WIDTH - 1];
    for i in corners {
        assert_eq!(frame[i] & 0xffffff, blue, "pixel {i} not covered");
    }

    // Far outside the window's own 300x200, and in the last column.
    let probe = (HEIGHT / 2) * WIDTH + WIDTH - 1;
    let becomes = |h: &Harness, colour: u32| {
        let deadline = Instant::now() + Duration::from_secs(3);
        while h.frame()[probe] & 0xffffff != colour {
            assert!(Instant::now() < deadline, "never became {colour:06x}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    h.touch_down(0, WIDTH as i32 - 50, 30);
    becomes(&h, 0xc02020);
    h.touch_up(0);
    becomes(&h, blue);
}

/// Saving a bar makes Quickshell reload it in place.
#[test]
#[ignore = "runs /usr/bin/quickshell"]
fn editing_the_bar_reloads_without_a_restart() {
    if !have_quickshell() {
        return;
    }
    let bar = std::env::temp_dir().join(format!("waystrip-reload-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&bar);
    std::fs::create_dir_all(&bar).unwrap();
    let write = |colour: &str| {
        let qml = format!(
            "import Quickshell\nPanelWindow {{\n    anchors {{ left: true; right: true; top: true; bottom: true }}\n    color: \"#{colour}\"\n}}\n"
        );
        std::fs::write(bar.join("shell.qml"), qml).unwrap();
    };
    write("204080");
    let mut h = Harness::start(Some(&format!(
        "command = [\"quickshell\", \"-p\", \"{}/shell.qml\"]\n",
        bar.display()
    )));
    h.accept();
    h.expect(ClientMsg::Acquire, Duration::from_secs(20));
    h.grant();
    h.wait_for_content(Duration::from_secs(10));
    let shell = h.wait_for_shell(None, Duration::from_secs(1));
    for (colour, value) in [("c02020", 0xc02020), ("20c020", 0x20c020)] {
        // A broken version in between keeps the old bar up.
        write("\"; nonsense: \"");
        h.quiet(Duration::from_secs(6));
        assert_eq!(h.shell_pid(), Some(shell), "shell restarted:\n{}", h.log());
        write(colour);
        let deadline = Instant::now() + Duration::from_secs(5);
        while h.frame()[WIDTH * 30 + 1000] & 0xffffff != value {
            assert!(Instant::now() < deadline, "not reloaded:\n{}", h.log());
            std::thread::sleep(Duration::from_millis(20));
        }
        // Quickshell drops the old window a little later.
        h.quiet(Duration::from_secs(4));
        assert_eq!(h.shell_pid(), Some(shell), "shell restarted:\n{}", h.log());
    }
    let _ = std::fs::remove_dir_all(&bar);
}

/// Devices that don't work and aren't revoked would leave the bar dark.
#[test]
#[ignore = "runs /usr/bin/quickshell"]
fn unusable_devices_are_released_then_retried() {
    let Some(mut h) = quickshell_harness() else {
        return;
    };
    // The harness granted good devices; replace them with broken ones.
    let (read, _write) = nix::unistd::pipe().unwrap();
    h.send(&ServerMsg::Devices, &[read.as_raw_fd(), read.as_raw_fd()]);
    h.expect(ClientMsg::Release, Duration::from_secs(3));
    h.expect(ClientMsg::Acquire, Duration::from_secs(13));
    h.grant();
    h.wait_for_content(Duration::from_secs(5));
}

/// The same failure right before a revoke is normal and keeps the claim.
#[test]
#[ignore = "runs /usr/bin/quickshell"]
fn failure_followed_by_revoke_is_not_a_release() {
    let Some(mut h) = quickshell_harness() else {
        return;
    };
    let (read, _write) = nix::unistd::pipe().unwrap();
    h.send(&ServerMsg::Devices, &[read.as_raw_fd(), read.as_raw_fd()]);
    h.revoke();
    h.quiet(Duration::from_secs(2));
}

#[test]
#[ignore = "runs /usr/bin/quickshell; prints CPU use"]
fn cpu_idle_and_animating() {
    let Some(h) = quickshell_harness() else {
        return;
    };
    let shell = h.wait_for_shell(None, Duration::from_secs(1));
    std::thread::sleep(Duration::from_secs(2));
    let idle = cpu_percent(&[h.pid(), shell], Duration::from_secs(10));
    eprintln!(
        "idle, display active: waystrip {:.2}%  quickshell {:.2}%",
        idle[0], idle[1]
    );
    drop(h);

    let anim = repo().join("crates/waystrip/tests/anim.qml");
    let config = format!(
        "command = [\"quickshell\", \"-p\", \"{}\"]\n",
        anim.display()
    );
    let mut h = Harness::start(Some(&config));
    h.accept();
    h.expect(ClientMsg::Acquire, Duration::from_secs(20));
    h.grant();
    h.wait_for_content(Duration::from_secs(10));
    let shell = h.wait_for_shell(None, Duration::from_secs(1));
    std::thread::sleep(Duration::from_secs(2));
    let busy = cpu_percent(&[h.pid(), shell], Duration::from_secs(10));
    eprintln!(
        "60 fps animation: waystrip {:.2}%  quickshell {:.2}%",
        busy[0], busy[1]
    );
    h.screenshot("touchbar-anim.png");
    h.revoke();
    std::thread::sleep(Duration::from_secs(1));
    let revoked = cpu_percent(&[h.pid(), shell], Duration::from_secs(5));
    eprintln!(
        "animation, display revoked: waystrip {:.2}%  quickshell {:.2}%",
        revoked[0], revoked[1]
    );
    let log = h.log();
    let fps: Vec<&str> = log.lines().filter(|l| l.contains("fps")).collect();
    eprintln!("{}", fps.join("\n"));
}
