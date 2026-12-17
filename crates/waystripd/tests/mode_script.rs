//! `scripts/waystrip-touchbar-mode` against a fake sysfs tree.

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// As root the script ignores the fake tree and would touch the real device.
fn unsafe_to_run() -> bool {
    // SAFETY: plain getter.
    let root = unsafe { libc::geteuid() } == 0;
    if root {
        eprintln!("skipped: never run the mode script tests as root");
    }
    root
}

struct Tree {
    root: PathBuf,
    dev: PathBuf,
}

impl Tree {
    fn new(name: &str, config: u8) -> Tree {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("mode-{name}"));
        let _ = fs::remove_dir_all(&root);
        let dev = root.join("devices/usb5/5-6");
        fs::create_dir_all(&dev).unwrap();
        fs::write(dev.join("idVendor"), "05ac\n").unwrap();
        fs::write(dev.join("idProduct"), "8302\n").unwrap();
        fs::write(dev.join("bConfigurationValue"), format!("{config}\n")).unwrap();
        fs::create_dir_all(root.join("bus/usb/devices")).unwrap();
        symlink(
            "../../../devices/usb5/5-6",
            root.join("bus/usb/devices/5-6"),
        )
        .unwrap();
        Tree { root, dev }
    }

    fn bind(&self, dir: &str, driver: &str) {
        let target = self.root.join("drivers").join(driver);
        fs::create_dir_all(&target).unwrap();
        let dir = self.dev.join(dir);
        fs::create_dir_all(&dir).unwrap();
        symlink(target, dir.join("driver")).unwrap();
    }

    fn config(&self) -> String {
        fs::read_to_string(self.dev.join("bConfigurationValue"))
            .unwrap()
            .trim()
            .to_owned()
    }

    fn run(&self, mode: &str) -> Output {
        Command::new("sh")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/waystrip-touchbar-mode"))
            .arg(mode)
            .env("WAYSTRIP_TEST_SYSFS", &self.root)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn keyboard_from_display_mode() {
    if unsafe_to_run() {
        return;
    }
    let tree = Tree::new("kbd", 2);
    tree.bind("5-6:1.0/0003:05AC:8302.0001", "hid-appletb-kbd");
    let out = tree.run("keyboard");
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(tree.config(), "1");
    assert!(!stderr(&out).contains("warning"));
}

#[test]
fn keyboard_without_its_driver_warns_but_succeeds() {
    if unsafe_to_run() {
        return;
    }
    let tree = Tree::new("kbd-nodriver", 1);
    let out = tree.run("keyboard");
    assert!(out.status.success());
    assert!(stderr(&out).contains("hid-appletb-kbd is not bound"));
}

#[test]
fn keyboard_retries_then_fails_when_stuck() {
    if unsafe_to_run() {
        return;
    }
    let tree = Tree::new("kbd-stuck", 2);
    let config = tree.dev.join("bConfigurationValue");
    fs::set_permissions(&config, fs::Permissions::from_mode(0o444)).unwrap();
    let out = tree.run("keyboard");
    assert!(!out.status.success());
    let log = stderr(&out);
    assert!(log.contains("keyboard mode attempt 5 failed"), "{log}");
    assert!(log.contains("could not switch to keyboard mode"));
}

#[test]
fn display_with_any_card_number() {
    if unsafe_to_run() {
        return;
    }
    let tree = Tree::new("display", 1);
    tree.bind("5-6:2.3", "appletbdrm");
    fs::create_dir_all(tree.dev.join("5-6:2.3/drm/card7")).unwrap();
    let out = tree.run("display");
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(tree.config(), "2");
}

#[test]
fn failed_display_restores_keyboard() {
    if unsafe_to_run() {
        return;
    }
    let tree = Tree::new("display-fail", 1);
    let out = tree.run("display");
    assert!(!out.status.success());
    assert_eq!(tree.config(), "1");
    assert!(stderr(&out).contains("restoring firmware keys"));
}

#[test]
fn no_touch_bar_is_not_an_error() {
    if unsafe_to_run() {
        return;
    }
    let tree = Tree::new("none", 1);
    fs::remove_dir_all(tree.root.join("bus")).unwrap();
    assert!(tree.run("keyboard").status.success());
    assert!(tree.run("display").status.success());
}

#[test]
fn keyboard_goes_ahead_without_the_lock_but_display_does_not() {
    if unsafe_to_run() || Command::new("flock").arg("-V").output().is_err() {
        return;
    }
    let tree = Tree::new("locked", 2);
    let lock = tree.root.join("touchbar-mode.lock");
    let mut holder = Command::new("flock")
        .arg(&lock)
        .args(["sleep", "30"])
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !lock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(100));

    let out = tree.run("display");
    assert!(!out.status.success());
    assert_eq!(tree.config(), "2", "display must not run unlocked");

    let started = Instant::now();
    let out = tree.run("keyboard");
    assert!(out.status.success());
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(stderr(&out).contains("switching to keyboard mode anyway"));
    assert_eq!(tree.config(), "1");
    holder.kill().unwrap();
    holder.wait().unwrap();
}
