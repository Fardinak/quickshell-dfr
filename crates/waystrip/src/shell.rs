//! Running the shell: environment, process group, restarts.

use std::collections::BTreeMap;
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;

use crate::config::ShellChoice;

/// A run shorter than this counts as a crash for the backoff.
const FAST_EXIT: Duration = Duration::from_secs(10);
/// Consecutive fast exits after which we stop trying hard.
pub const GIVE_UP_AFTER: u32 = 4;
const SLOW_RETRY: Duration = Duration::from_secs(60);

/// Restart delays: 0.5 s, 1 s, 2 s, 4 s, then once a minute.
#[derive(Debug, Default)]
pub struct Backoff {
    fast_exits: u32,
}

impl Backoff {
    /// Records an exit after `ran` and returns how long to wait.
    pub fn exited(&mut self, ran: Duration) -> Duration {
        if ran >= FAST_EXIT {
            self.fast_exits = 0;
        }
        self.fast_exits += 1;
        if self.fast_exits > GIVE_UP_AFTER {
            SLOW_RETRY
        } else {
            Duration::from_millis(250 << self.fast_exits)
        }
    }

    pub fn gave_up(&self) -> bool {
        self.fast_exits > GIVE_UP_AFTER
    }
}

pub struct Environment {
    pub wayland_display: String,
    pub control_socket: String,
    pub overrides: BTreeMap<String, String>,
}

pub struct Running {
    pub child: Child,
    pub pidfd: OwnedFd,
    pub started: Instant,
}

impl Running {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Signals the whole process group (the shell is its leader).
    pub fn signal(&self, signal: Signal) {
        let _ = killpg(Pid::from_raw(self.pid() as i32), signal);
    }
}

pub fn spawn(choice: &ShellChoice, environment: &Environment) -> Result<Running> {
    let mut command = Command::new(&choice.argv[0]);
    command
        .args(&choice.argv[1..])
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .env("WAYLAND_DISPLAY", &environment.wayland_display)
        // For launching apps on the desktop rather than on the Touch Bar.
        .env(
            "WAYSTRIP_DESKTOP_WAYLAND_DISPLAY",
            std::env::var_os("WAYLAND_DISPLAY").unwrap_or_default(),
        )
        .env("WAYSTRIP_SOCKET", &environment.control_socket)
        .env("QT_QPA_PLATFORM", "wayland")
        .env("QT_QUICK_BACKEND", "software")
        .envs(&environment.overrides)
        .process_group(0);
    let parent = std::process::id() as i32;
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        command.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            if libc::getppid() != parent {
                libc::_exit(1);
            }
            Ok(())
        });
    }
    let child = command
        .spawn()
        .with_context(|| format!("spawning {:?}", choice.argv))?;
    // SAFETY: pidfd_open takes a pid and flags and returns a new fd or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0) };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        let _ = killpg(Pid::from_raw(child.id() as i32), Signal::SIGKILL);
        return Err(error).context("pidfd_open");
    }
    // SAFETY: we own the fd just returned.
    let pidfd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    Ok(Running {
        child,
        pidfd,
        started: Instant::now(),
    })
}

/// SIGTERM the group, give it `grace`, then SIGKILL and reap.
pub fn stop(mut running: Running, grace: Duration) {
    running.signal(Signal::SIGTERM);
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        if let Ok(Some(_)) = running.child.try_wait() {
            // The leader is gone; stragglers in its group still get killed.
            running.signal(Signal::SIGKILL);
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    running.signal(Signal::SIGKILL);
    let _ = running.child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_then_gives_up_and_resets_after_a_good_run() {
        let mut backoff = Backoff::default();
        let quick = Duration::from_secs(1);
        let delays: Vec<_> = (0..6).map(|_| backoff.exited(quick).as_millis()).collect();
        assert_eq!(delays, [500, 1000, 2000, 4000, 60000, 60000]);
        assert!(backoff.gave_up());
        assert_eq!(backoff.exited(Duration::from_secs(60)).as_millis(), 500);
        assert!(!backoff.gave_up());
    }
}
