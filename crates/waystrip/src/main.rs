//! waystrip: a single-output Wayland compositor for the Touch Bar.
//! See docs/architecture.md.
//!
//! Environment (all optional):
//! - `WAYSTRIP_SESSION_SOCKET`: waystripd's socket instead of `/run/waystrip/session.sock`
//! - `WAYSTRIP_WAYLAND_DISPLAY`: our socket name instead of `waystrip-0`
//! - `WAYSTRIP_DATA_DIR`: instead of `/usr/share/waystrip` (the default shell)
//! - `WAYSTRIP_FAKE_DEVICES=1`: test mode, see `tests/harness.rs`
//! - `RUST_LOG`: log filter, default `info`

mod compositor;
mod config;
mod control;
mod keys;
mod panel;
mod rotate;
mod session;
mod shell;
mod state;
mod touch;

use std::io::IsTerminal;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use calloop::generic::Generic;
use calloop::signals::{Signal, Signals};
use calloop::timer::{TimeoutAction, Timer};
use calloop::{EventLoop, Interest, Mode, PostAction};
use smithay::reexports::wayland_server::Display;
use smithay::wayland::socket::ListeningSocketSource;

use crate::state::{Init, State};

/// Our Wayland socket in `$XDG_RUNTIME_DIR`; `WAYSTRIP_WAYLAND_DISPLAY` overrides.
const WAYLAND_NAME: &str = "waystrip-0";
/// Test hook: `Devices` carries a memfd "panel" and a pipe of raw
/// `input_event`s instead of a DRM card and an evdev node.
const FAKE_DEVICES_ENV: &str = "WAYSTRIP_FAKE_DEVICES";

fn main() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .without_time()
        .init();
    if std::env::args()
        .nth(1)
        .is_some_and(|arg| arg == "--version")
    {
        println!("waystrip {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if let Err(error) = run() {
        tracing::error!("{error:#}");
        std::process::exit(1);
    }
}

fn runtime_dir() -> Result<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
    Ok(PathBuf::from(dir))
}

/// `$XDG_RUNTIME_DIR/waystrip/control.sock`, private to us. Call only while
/// holding the Wayland socket lock, which makes any old socket stale.
fn control_listener(runtime: &std::path::Path) -> Result<(UnixListener, PathBuf)> {
    let dir = runtime.join("waystrip");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    let path = dir.join("control.sock");
    let _ = std::fs::remove_file(&path);
    let listener =
        UnixListener::bind(&path).with_context(|| format!("binding {}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    Ok((listener, path))
}

fn run() -> Result<()> {
    let runtime = runtime_dir()?;
    let fake_devices = std::env::var_os(FAKE_DEVICES_ENV).is_some_and(|v| v == "1");
    let name = std::env::var("WAYSTRIP_WAYLAND_DISPLAY").unwrap_or_else(|_| WAYLAND_NAME.into());

    let mut event_loop: EventLoop<'static, State> = EventLoop::try_new()?;
    let handle = event_loop.handle();
    let display: Display<State> = Display::new()?;
    let display_handle = display.handle();

    // Binding takes `$XDG_RUNTIME_DIR/<name>.lock` and removes a stale
    // socket; failure means another instance is running.
    let socket = ListeningSocketSource::with_name(&name)
        .with_context(|| format!("cannot listen on {name}; is waystrip already running?"))?;
    std::fs::set_permissions(runtime.join(&name), std::fs::Permissions::from_mode(0o600))?;
    let (control, control_path) = control_listener(&runtime)?;
    let control_fd = control.try_clone()?;

    let mut state = State::new(Init {
        handle: handle.clone(),
        signal: event_loop.get_signal(),
        display_handle: display_handle.clone(),
        wayland_display: name.clone(),
        control_listener: control,
        control_path,
        fake_devices,
    })?;

    handle
        .insert_source(socket, |stream, _, state| {
            let pid =
                nix::sys::socket::getsockopt(&stream, nix::sys::socket::sockopt::PeerCredentials)
                    .ok()
                    .map(|creds| creds.pid());
            let data = Arc::new(state.client_state(pid));
            if let Err(error) = state.display_handle.insert_client(stream, data) {
                tracing::warn!("rejected a client: {error}");
            }
        })
        .map_err(|e| e.error)?;
    handle
        .insert_source(
            Generic::new(display, Interest::READ, Mode::Level),
            |_, display, state| {
                // SAFETY: the display is not dropped while the loop runs.
                unsafe { display.get_mut().dispatch_clients(state)? };
                Ok(PostAction::Continue)
            },
        )
        .map_err(|e| e.error)?;
    handle
        .insert_source(
            Generic::new(control_fd, Interest::READ, Mode::Level),
            |_, _, state| Ok(state.control_accept()),
        )
        .map_err(|e| e.error)?;
    handle
        .insert_source(
            Signals::new(&[Signal::SIGTERM, Signal::SIGINT])?,
            |event, _, state| {
                tracing::info!("{:?}: exiting", event.signal());
                state.signal.stop();
            },
        )
        .map_err(|e| e.error)?;
    let watchdog = Duration::from_secs(1);
    handle
        .insert_source(Timer::from_duration(watchdog), move |_, _, state| {
            state.watchdog();
            TimeoutAction::ToDuration(watchdog)
        })
        .map_err(|e| e.error)?;

    tracing::info!(
        "listening on {name}{}",
        if fake_devices { " (fake devices)" } else { "" }
    );
    state.session_connect();
    state.shell_start();

    let result = event_loop.run(None, &mut state, |state| {
        let _ = state.display_handle.flush_clients();
    });
    state.shutdown();
    if let Err(error) = result {
        bail!("event loop: {error}");
    }
    Ok(())
}
