use std::os::fd::{FromRawFd, OwnedFd};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result};
use waystripd::devices::{find_usb, Paths};
use waystripd::kernel::Linux;
use waystripd::logind::Logind;
use waystripd::notify::Notifier;
use waystripd::{run, uevent, Config, Platform};

/// The Touch Bar may enumerate long after we start. Ends early only by SIGTERM,
/// which still has its default action here.
fn wait_for_touch_bar(paths: &Paths, notifier: &Notifier) {
    if find_usb(paths).is_some() {
        return;
    }
    eprintln!("no T2 Touch Bar (USB 05ac:8302) yet; waiting");
    // Ready now so boot doesn't wait for us.
    notifier.send("READY=1\nSTATUS=Waiting for a T2 Touch Bar");
    while find_usb(paths).is_none() {
        std::thread::sleep(Duration::from_secs(2));
        notifier.send("WATCHDOG=1");
    }
}

fn stop_signals() -> Result<OwnedFd> {
    // SAFETY: plain libc signal-mask calls on a zeroed sigset.
    unsafe {
        let mut mask = std::mem::zeroed();
        libc::sigemptyset(&mut mask);
        libc::sigaddset(&mut mask, libc::SIGTERM);
        libc::sigaddset(&mut mask, libc::SIGINT);
        libc::sigprocmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut());
        let fd = libc::signalfd(-1, &mask, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC);
        if fd < 0 {
            return Err(std::io::Error::last_os_error()).context("signalfd");
        }
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

fn platform(notifier: Notifier) -> Result<Platform> {
    Ok(Platform {
        stop: stop_signals()?,
        seat: Box::new(Logind::new().context("sd-login monitor")?),
        kernel: Box::new(
            Linux::new("/dev/uinput".as_ref()).context("creating the virtual keyboard")?,
        ),
        uevents: uevent::open().context("uevent socket")?,
        notifier,
    })
}

fn main() -> ExitCode {
    let config = Config::from_env();
    let notifier = Notifier::from_env();
    wait_for_touch_bar(&config.paths, &notifier);
    match platform(notifier).and_then(|platform| run(config, platform)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("waystripd: {e:#}");
            ExitCode::FAILURE
        }
    }
}
