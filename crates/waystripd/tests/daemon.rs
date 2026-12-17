//! The real event loop against a fake sysfs/dev tree, a fake mode script,
//! a fake logind and fake ioctls.

use std::fs;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nix::sys::socket::{
    connect, setsockopt, socket, socketpair, sockopt, AddressFamily, SockFlag, SockType, UnixAddr,
};
use nix::sys::time::TimeVal;
use waystrip_proto::{ClientMsg, Received, RevokeReason, ServerMsg};
use waystripd::devices::Paths;
use waystripd::kernel::Kernel;
use waystripd::logind::Seat;
use waystripd::machine::{Standing, Time};
use waystripd::notify::Notifier;
use waystripd::{Config, Platform};

const KEY_FN: u16 = 0x1d0;

fn pipe() -> (OwnedFd, OwnedFd) {
    let mut fds = [0; 2];
    // SAFETY: fds is a valid out array.
    assert_eq!(
        unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) },
        0
    );
    // SAFETY: fresh fds from pipe2.
    unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
}

struct FakeSeat {
    changes: OwnedFd,
    standing: Arc<Mutex<Standing>>,
}

impl Seat for FakeSeat {
    fn fd(&self) -> RawFd {
        self.changes.as_raw_fd()
    }
    fn timeout(&self) -> Option<Time> {
        None
    }
    fn flush(&mut self) {
        let mut buf = [0u8; 64];
        // SAFETY: reading into a local buffer.
        while unsafe { libc::read(self.changes.as_raw_fd(), buf.as_mut_ptr().cast(), 64) } > 0 {}
    }
    fn standing(&self, _uid: u32, _connecting: bool) -> Standing {
        *self.standing.lock().unwrap()
    }
}

type Log = Arc<Mutex<Vec<String>>>;

struct FakeKernel(Log);

impl Kernel for FakeKernel {
    fn set_master(&self, _: std::os::fd::BorrowedFd) -> std::io::Result<()> {
        self.0.lock().unwrap().push("set_master".into());
        Ok(())
    }
    fn drop_master(&self, _: std::os::fd::BorrowedFd) -> std::io::Result<()> {
        self.0.lock().unwrap().push("drop_master".into());
        Ok(())
    }
    fn revoke(&self, _: std::os::fd::BorrowedFd) -> std::io::Result<()> {
        self.0.lock().unwrap().push("revoke".into());
        Ok(())
    }
    fn key_down(&self, _: std::os::fd::BorrowedFd, _: u16) -> std::io::Result<bool> {
        Ok(false)
    }
    fn emit(&mut self, code: u16, pressed: bool) -> std::io::Result<()> {
        self.0.lock().unwrap().push(format!("key {code} {pressed}"));
        Ok(())
    }
}

/// Simulates the kernel's side of a mode switch in the fake tree.
const MODE_SCRIPT: &str = r#"#!/bin/sh
R=@ROOT@
U=$R/devices/usb5/5-6
E=$U/5-6:2.0/0003:05AC:8302.0001/input/input9
echo "$1" >>"$R/switches"
[ -e "$R/hang-$1" ] && exec sleep 1000
[ -e "$R/fail-$1" ] && exit 1
case "$1" in
keyboard)
    rm -rf "$U/5-6:2.0" "$U/5-6:2.1" "$R/class/input/event5" "$R/dev/input/event5" "$R"/dev/dri/card*
    mkdir -p "$U/5-6:1.0"
    echo 1 >"$U/bConfigurationValue" ;;
display)
    rm -rf "$U/5-6:1.0"
    n=$(( $(cat "$R/cards" 2>/dev/null || echo 0) + 1 )); echo $n >"$R/cards"
    mkdir -p "$U/5-6:2.1/drm/card$n" "$E/event5"
    ln -s "$R/drivers/appletbdrm" "$U/5-6:2.1/driver"
    echo "Apple Inc. Touch Bar Display Touchpad" >"$E/name"
    ln -s .. "$E/event5/device"
    ln -s "$E/event5" "$R/class/input/event5"
    touch "$R/dev/dri/card$n" "$R/dev/input/event5"
    echo 2 >"$U/bConfigurationValue" ;;
esac
"#;

struct Rig {
    root: PathBuf,
    socket: PathBuf,
    standing: Arc<Mutex<Standing>>,
    seat_tx: OwnedFd,
    uevent_tx: OwnedFd,
    stop_tx: OwnedFd,
    kernel: Log,
    fn_writer: fs::File,
    thread: Option<JoinHandle<anyhow::Result<()>>>,
}

impl Rig {
    fn start(name: &str) -> Rig {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("daemon-{name}"));
        let _ = fs::remove_dir_all(&root);
        let usb = root.join("devices/usb5/5-6");
        for dir in [
            &usb,
            &root.join("bus/usb/devices"),
            &root.join("drivers/appletbdrm"),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        for dir in [
            "class/input",
            "dev/dri",
            "dev/input",
            "class/backlight/appletb_backlight",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(usb.join("idVendor"), "05ac\n").unwrap();
        fs::write(usb.join("idProduct"), "8302\n").unwrap();
        // Left in display mode by a crashed predecessor.
        fs::write(usb.join("bConfigurationValue"), "2\n").unwrap();
        fs::create_dir_all(usb.join("5-6:2.0")).unwrap();
        symlink(
            "../../../devices/usb5/5-6",
            root.join("bus/usb/devices/5-6"),
        )
        .unwrap();
        fs::write(
            root.join("class/backlight/appletb_backlight/brightness"),
            "0",
        )
        .unwrap();

        // The internal keyboard, with Fn, as a FIFO we can feed events into.
        let kbd = root.join("devices/kbd/input/input2");
        fs::create_dir_all(kbd.join("event2")).unwrap();
        fs::create_dir_all(kbd.join("id")).unwrap();
        fs::create_dir_all(kbd.join("capabilities")).unwrap();
        fs::write(kbd.join("id/vendor"), "05ac\n").unwrap();
        fs::write(kbd.join("name"), "Apple Internal Keyboard / Trackpad\n").unwrap();
        fs::write(
            kbd.join("capabilities/key"),
            "10000 0 0 0 0 0 0 fffffffffffffffe\n",
        )
        .unwrap();
        fs::write(kbd.join("event2/dev"), "13:66\n").unwrap();
        symlink("..", kbd.join("event2/device")).unwrap();
        symlink(kbd.join("event2"), root.join("class/input/event2")).unwrap();
        let fifo = root.join("dev/input/event2");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: valid C string.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let fn_writer = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fifo)
            .unwrap();

        let script = root.join("mode.sh");
        fs::write(
            &script,
            MODE_SCRIPT.replace("@ROOT@", root.to_str().unwrap()),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        // sun_path is short: keep the socket out of the (long) target dir.
        let socket =
            std::env::temp_dir().join(format!("waystripd-{}-{name}.sock", std::process::id()));
        let config = Config {
            socket: socket.clone(),
            mode_script: script,
            paths: Paths {
                sysfs: root.clone(),
                dev: root.join("dev"),
                udev_data: root.join("udev"),
            },
        };
        let standing = Arc::new(Mutex::new(Standing::Active));
        let (seat_rx, seat_tx) = pipe();
        let (stop_rx, stop_tx) = pipe();
        let (uevent_rx, uevent_tx) = socketpair(
            AddressFamily::Unix,
            SockType::Datagram,
            None,
            SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC,
        )
        .unwrap();
        let kernel = Log::default();
        let (seat_standing, kernel_log) = (standing.clone(), kernel.clone());
        let thread = thread::spawn(move || {
            waystripd::run(
                config,
                Platform {
                    seat: Box::new(FakeSeat {
                        changes: seat_rx,
                        standing: seat_standing,
                    }),
                    kernel: Box::new(FakeKernel(kernel_log)),
                    uevents: uevent_rx,
                    stop: stop_rx,
                    notifier: Notifier::default(),
                },
            )
        });
        let rig = Rig {
            root,
            socket,
            standing,
            seat_tx,
            uevent_tx,
            stop_tx,
            kernel,
            fn_writer,
            thread: Some(thread),
        };
        rig.wait_for("startup keyboard mode", || {
            if rig.thread.as_ref().unwrap().is_finished() {
                panic!("daemon exited early");
            }
            rig.config() == "1"
        });
        rig
    }

    fn config(&self) -> String {
        fs::read_to_string(self.root.join("devices/usb5/5-6/bConfigurationValue"))
            .unwrap_or_default()
            .trim()
            .to_owned()
    }

    fn switches(&self) -> Vec<String> {
        fs::read_to_string(self.root.join("switches"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn kernel_log(&self) -> Vec<String> {
        self.kernel.lock().unwrap().clone()
    }

    fn wait_for(&self, what: &str, mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn set_standing(&self, standing: Standing) {
        *self.standing.lock().unwrap() = standing;
        nix::unistd::write(&self.seat_tx, b"x").unwrap();
    }

    fn uevent(&self, action: &str, subsystem: &str) {
        let packet = format!("{action}@/devices/x\0ACTION={action}\0SUBSYSTEM={subsystem}\0");
        nix::sys::socket::send(
            self.uevent_tx.as_raw_fd(),
            packet.as_bytes(),
            nix::sys::socket::MsgFlags::empty(),
        )
        .unwrap();
    }

    fn press_fn(&mut self, pressed: bool) {
        // struct input_event on 64-bit: timeval, type, code, value.
        let mut event = [0u8; 24];
        event[16..18].copy_from_slice(&1u16.to_ne_bytes());
        event[18..20].copy_from_slice(&KEY_FN.to_ne_bytes());
        event[20..24].copy_from_slice(&(pressed as i32).to_ne_bytes());
        self.fn_writer.write_all(&event).unwrap();
    }

    fn connect(&self) -> Client {
        let fd = socket(
            AddressFamily::Unix,
            SockType::SeqPacket,
            SockFlag::SOCK_CLOEXEC,
            None,
        )
        .unwrap();
        setsockopt(&fd, sockopt::ReceiveTimeout, &TimeVal::new(10, 0)).unwrap();
        connect(fd.as_raw_fd(), &UnixAddr::new(&self.socket).unwrap()).unwrap();
        Client { fd }
    }

    /// Connected, hello exchanged, acquired, devices received.
    fn granted(&self) -> Client {
        let mut client = self.connect();
        assert_eq!(client.next(), ServerMsg::Hello { version: 1 });
        client.send(ClientMsg::Hello { version: 1 });
        client.send(ClientMsg::Acquire);
        let fds = client.devices();
        assert_eq!(fds, 2);
        assert_eq!(client.next(), ServerMsg::Fn { pressed: false });
        client
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = nix::unistd::write(&self.stop_tx, b"x");
        if let Some(thread) = self.thread.take() {
            let result = thread.join().unwrap();
            if !thread::panicking() {
                result.unwrap();
            } else if let Err(e) = result {
                eprintln!("daemon failed: {e:#}");
            }
        }
        let _ = fs::remove_file(&self.socket);
    }
}

struct Client {
    fd: OwnedFd,
}

impl Client {
    fn send(&self, msg: ClientMsg) {
        waystrip_proto::send(self.fd.as_raw_fd(), &msg, &[]).unwrap();
    }

    fn recv(&mut self) -> Option<(ServerMsg, usize)> {
        match waystrip_proto::recv::<ServerMsg>(self.fd.as_raw_fd()).unwrap() {
            Received::Message(msg, fds) => Some((msg, fds.len())),
            Received::Closed => None,
            Received::Empty => panic!("no message within 10 s"),
        }
    }

    /// The next message that isn't a ping (pings are answered).
    fn next(&mut self) -> ServerMsg {
        loop {
            match self.recv().expect("connection closed") {
                (ServerMsg::Ping { seq }, _) => self.send(ClientMsg::Pong { seq }),
                (msg, _) => return msg,
            }
        }
    }

    fn devices(&mut self) -> usize {
        loop {
            match self.recv().expect("connection closed") {
                (ServerMsg::Ping { seq }, _) => self.send(ClientMsg::Pong { seq }),
                (ServerMsg::Devices, fds) => return fds,
                (other, _) => panic!("expected devices, got {other:?}"),
            }
        }
    }

    /// Reads (without answering pings) until the daemon hangs up.
    fn wait_closed(&mut self) -> Duration {
        let started = Instant::now();
        while self.recv().is_some() {}
        started.elapsed()
    }
}

#[test]
fn hung_client_is_dropped_and_keys_released() {
    let mut rig = Rig::start("hang");
    assert_eq!(rig.switches(), ["keyboard"]);
    let mut client = rig.granted();
    assert_eq!(rig.config(), "2");
    let backlight = rig
        .root
        .join("class/backlight/appletb_backlight/brightness");
    rig.wait_for("backlight on", || {
        fs::read_to_string(&backlight).unwrap() == "2"
    });
    assert!(rig.kernel_log().contains(&"set_master".to_owned()));

    client.send(ClientMsg::Key {
        code: 30,
        pressed: true,
    });
    client.send(ClientMsg::Key {
        code: 99, // SysRq
        pressed: true,
    });
    rig.press_fn(true);
    assert_eq!(client.next(), ServerMsg::Fn { pressed: true });
    rig.press_fn(false);
    assert_eq!(client.next(), ServerMsg::Fn { pressed: false });
    assert!(rig.kernel_log().contains(&"key 30 true".to_owned()));

    // Stop answering pings.
    let took = client.wait_closed();
    assert!(
        took > Duration::from_secs(3) && took < Duration::from_secs(6),
        "{took:?}"
    );
    rig.wait_for("keyboard mode", || rig.config() == "1");
    let log = rig.kernel_log();
    assert!(log.contains(&"key 30 false".to_owned()));
    assert!(!log.iter().any(|l| l.starts_with("key 99")));
    assert!(log.contains(&"drop_master".to_owned()) && log.contains(&"revoke".to_owned()));
}

#[test]
fn release_restores_keyboard_at_once() {
    let rig = Rig::start("release");
    let client = rig.granted();
    client.send(ClientMsg::Release);
    let started = Instant::now();
    rig.wait_for("keyboard mode", || rig.config() == "1");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(rig.switches(), ["keyboard", "display", "keyboard"]);
}

#[test]
fn disconnect_waits_for_a_reconnect() {
    let rig = Rig::start("grace");
    drop(rig.granted());
    thread::sleep(Duration::from_millis(1500));
    assert_eq!(rig.config(), "2", "grace period");
    // A new client within the grace gets the same card, no mode switch.
    let client = rig.granted();
    assert_eq!(rig.switches(), ["keyboard", "display"]);
    drop(client);
    let gone = Instant::now();
    rig.wait_for("keyboard mode", || rig.config() == "1");
    assert!(gone.elapsed() > Duration::from_millis(2500));
}

#[test]
fn lost_device_is_revoked_and_display_comes_back() {
    let rig = Rig::start("lost");
    let mut client = rig.granted();
    // The card goes away (e.g. the T2 reset the Touch Bar).
    fs::remove_dir_all(rig.root.join("devices/usb5/5-6/5-6:2.1/drm")).unwrap();
    rig.uevent("remove", "drm");
    assert_eq!(
        client.next(),
        ServerMsg::Revoked {
            reason: RevokeReason::DeviceLost
        }
    );
    // Acquire stays in force: after keyboard mode and a backoff, a new card.
    assert_eq!(client.devices(), 2);
    assert_eq!(
        rig.switches(),
        ["keyboard", "display", "keyboard", "display"]
    );
    assert!(rig.root.join("dev/dri/card2").exists());
}

#[test]
fn inactive_session_revokes_and_active_session_regrants() {
    let rig = Rig::start("session");
    let mut client = rig.granted();
    rig.set_standing(Standing::Waiting);
    assert_eq!(
        client.next(),
        ServerMsg::Revoked {
            reason: RevokeReason::SessionInactive
        }
    );
    rig.wait_for("keyboard mode", || rig.config() == "1");
    rig.set_standing(Standing::Active);
    assert_eq!(client.devices(), 2);
}

#[test]
fn keyboard_preempts_a_hanging_display_switch() {
    let rig = Rig::start("preempt");
    fs::write(rig.root.join("hang-display"), "").unwrap();
    let mut client = rig.connect();
    assert_eq!(client.next(), ServerMsg::Hello { version: 1 });
    client.send(ClientMsg::Hello { version: 1 });
    client.send(ClientMsg::Acquire);
    rig.wait_for("display switch", || rig.switches().len() == 2);
    client.send(ClientMsg::Release);
    rig.wait_for("keyboard switch", || rig.switches().len() == 3);
    assert_eq!(rig.switches()[2], "keyboard");
    assert_eq!(rig.config(), "1");
}

#[test]
fn other_users_are_refused() {
    let rig = Rig::start("refused");
    rig.set_standing(Standing::Refused);
    let mut client = rig.connect();
    assert!(client.recv().is_none(), "closed without hello");
}

#[test]
fn clients_cannot_pass_fds() {
    let rig = Rig::start("no-fds");
    let client = rig.connect();
    let file = fs::File::open("/dev/null").unwrap();
    let hello = ClientMsg::Hello { version: 1 };
    let sent = waystrip_proto::send(client.fd.as_raw_fd(), &hello, &[file.as_raw_fd()]);
    assert!(sent.is_err(), "fd reached waystripd");
}
