//! Everything the event loop owns, and the glue between its parts:
//! session with `waystripd`, devices, frame clock, control socket, shell.

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use calloop::generic::Generic;
use calloop::timer::{TimeoutAction, Timer};
use calloop::{Interest, LoopHandle, LoopSignal, Mode, PostAction, RegistrationToken};
use nix::sys::signal::Signal;
use smithay::backend::input::TouchSlot;
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::pixman::PixmanRenderer;
use smithay::desktop::{PopupManager, Space, Window};
use smithay::input::touch::{DownEvent, MotionEvent, ShapeEvent, UpEvent};
use smithay::input::{Seat, SeatState};
use smithay::output::{Mode as OutputMode, Output};
use smithay::reexports::pixman;
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::DisplayHandle;
use smithay::utils::{Clock, Monotonic, SERIAL_COUNTER};
use smithay::wayland::compositor::{CompositorClientState, CompositorState};
use smithay::wayland::shell::wlr_layer::WlrLayerShellState;
use smithay::wayland::shell::xdg::{ShellClient, XdgShellState};
use smithay::wayland::shm::ShmState;
use waystrip_proto::{ClientMsg, ServerMsg};

use crate::compositor::{FRAME, IDLE_FRAME};
use crate::config::{self, Dirs, ShellChoice};
use crate::control::{self, Effect, Held, LineBuffer};
use crate::panel::Panel;
use crate::rotate::Rect;
use crate::session::{self, Incoming, Retry};
use crate::shell::{self, Backoff, Environment, Running};
use crate::touch::{ReadOutcome, TouchDevice, TouchEvent};

/// Nothing mapped for this long: give the bar back to the firmware.
const RELEASE_AFTER: Duration = Duration::from_secs(2);
/// A client that doesn't answer an xdg_wm_base ping for this long is hung.
const PING_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONTROL_CONNS: usize = 16;
/// How long after losing the devices `waystripd`'s `Revoked` may take to arrive
/// before we conclude that they failed on their own.
const REVOKE_LAG: Duration = Duration::from_secs(1);

pub struct ClientState {
    pub compositor: CompositorClientState,
    pub pid: Option<i32>,
    pub gone: Arc<Mutex<Vec<i32>>>,
}

impl ClientData for ClientState {
    fn disconnected(&self, _id: ClientId, reason: DisconnectReason) {
        match reason {
            DisconnectReason::ConnectionClosed => tracing::debug!("client disconnected"),
            DisconnectReason::ProtocolError(error) => {
                tracing::warn!("client disconnected for a protocol error: {error}")
            }
        }
        if let (Some(pid), Ok(mut gone)) = (self.pid, self.gone.lock()) {
            gone.push(pid);
        }
    }
}

struct ControlConn {
    stream: UnixStream,
    buffer: LineBuffer,
    held: Held,
    token: RegistrationToken,
}

pub struct State {
    pub handle: LoopHandle<'static, State>,
    pub signal: LoopSignal,
    pub display_handle: DisplayHandle,
    pub clock: Clock<Monotonic>,
    pub fake_devices: bool,

    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub layer_shell_state: WlrLayerShellState,
    pub shm_state: ShmState,
    pub seat_state: SeatState<State>,
    pub seat: Seat<State>,
    pub output: Output,
    pub space: Space<Window>,
    pub popups: PopupManager,
    pub shell_clients: Vec<(ShellClient, Option<Instant>)>,
    pub gone_clients: Arc<Mutex<Vec<i32>>>,

    pub renderer: PixmanRenderer,
    pub frame: pixman::Image<'static, 'static>,
    pub damage_tracker: OutputDamageTracker,
    frame_timer: Option<RegistrationToken>,
    last_frame: Instant,
    present_all: bool,

    panel: Option<Panel>,
    touch: Option<(TouchDevice, RegistrationToken)>,
    fn_pressed: bool,
    /// `Devices` received and neither revoked nor released since.
    granted: bool,
    device_failures: u32,
    suspended: Duration,

    session: Option<(OwnedFd, RegistrationToken)>,
    retry: Retry,
    acquired: bool,
    mapped: bool,
    release_timer: Option<RegistrationToken>,

    control_listener: UnixListener,
    pub control_path: PathBuf,
    control: HashMap<u64, ControlConn>,
    next_conn: u64,

    pub wayland_display: String,
    shell: Option<(Running, RegistrationToken)>,
    shell_origin: Option<ShellChoice>,
    backoff: Backoff,
}

pub struct Init {
    pub handle: LoopHandle<'static, State>,
    pub signal: LoopSignal,
    pub display_handle: DisplayHandle,
    pub wayland_display: String,
    pub control_listener: UnixListener,
    pub control_path: PathBuf,
    pub fake_devices: bool,
}

fn mode(size: (usize, usize)) -> OutputMode {
    OutputMode {
        size: (size.0 as i32, size.1 as i32).into(),
        refresh: 60_000,
    }
}

impl State {
    pub fn new(init: Init) -> anyhow::Result<State> {
        use smithay::wayland::{
            fractional_scale::FractionalScaleManagerState, output::OutputManagerState,
            viewporter::ViewporterState,
        };
        let dh = &init.display_handle;
        let mut seat_state = SeatState::new();
        let seat = crate::compositor::seat(&mut seat_state, dh);
        // These register globals; the states themselves need no storage.
        OutputManagerState::new_with_xdg_output::<State>(dh);
        ViewporterState::new::<State>(dh);
        FractionalScaleManagerState::new::<State>(dh);

        let output = crate::compositor::new_output();
        let _global = output.create_global::<State>(dh);
        let size = crate::panel::FAKE_SIZE;
        output.change_current_state(
            Some(mode(size)),
            Some(smithay::utils::Transform::Normal),
            Some(smithay::output::Scale::Integer(1)),
            Some((0, 0).into()),
        );
        output.set_preferred(mode(size));
        let mut space = Space::default();
        space.map_output(&output, (0, 0));

        Ok(State {
            compositor_state: CompositorState::new::<State>(dh),
            xdg_shell_state: XdgShellState::new::<State>(dh),
            layer_shell_state: WlrLayerShellState::new::<State>(dh),
            shm_state: ShmState::new::<State>(dh, vec![]),
            seat_state,
            seat,
            damage_tracker: OutputDamageTracker::from_output(&output),
            frame: new_frame(size)?,
            output,
            space,
            popups: crate::compositor::popups(),
            shell_clients: Vec::new(),
            gone_clients: Arc::default(),
            renderer: PixmanRenderer::new()?,
            frame_timer: None,
            last_frame: Instant::now(),
            present_all: false,
            panel: None,
            touch: None,
            fn_pressed: false,
            granted: false,
            device_failures: 0,
            suspended: suspended(),
            session: None,
            retry: Retry::default(),
            acquired: false,
            mapped: false,
            release_timer: None,
            control_listener: init.control_listener,
            control_path: init.control_path,
            control: HashMap::new(),
            next_conn: 0,
            wayland_display: init.wayland_display,
            shell: None,
            shell_origin: None,
            backoff: Backoff::default(),
            clock: Clock::new(),
            handle: init.handle,
            signal: init.signal,
            display_handle: init.display_handle,
            fake_devices: init.fake_devices,
        })
    }

    pub fn client_state(&self, pid: Option<i32>) -> ClientState {
        ClientState {
            compositor: CompositorClientState::default(),
            pid,
            gone: self.gone_clients.clone(),
        }
    }

    // ---- frame clock -------------------------------------------------

    /// Arms the frame timer, paced to one tick per frame interval. Only
    /// commits (and device changes) call this, so an idle shell costs nothing.
    pub fn schedule_frame(&mut self) {
        if self.frame_timer.is_some() {
            return;
        }
        let interval = if self.panel.is_some() {
            FRAME
        } else {
            IDLE_FRAME
        };
        let delay = (self.last_frame + interval).saturating_duration_since(Instant::now());
        let timer = Timer::from_duration(delay);
        let token = self.handle.insert_source(timer, |_, _, state| {
            state.frame_timer = None;
            state.tick();
            TimeoutAction::Drop
        });
        self.frame_timer = token.ok();
    }

    fn schedule_frame_now(&mut self) {
        if let Some(token) = self.frame_timer.take() {
            self.handle.remove(token);
        }
        self.last_frame = Instant::now() - IDLE_FRAME;
        self.schedule_frame();
    }

    fn draw(&mut self) -> anyhow::Result<()> {
        if self.panel.is_none() {
            return Ok(());
        }
        let mut damage = self.render()?;
        if std::mem::take(&mut self.present_all) {
            let (w, h) = self.output_size();
            damage = vec![Rect::new(0, 0, w as usize, h as usize)];
        }
        let (pixels, stride) = crate::compositor::pixels(&self.frame);
        match &mut self.panel {
            Some(panel) if !damage.is_empty() => panel.present(pixels, stride, &damage),
            _ => Ok(()),
        }
    }

    fn tick(&mut self) {
        self.last_frame = Instant::now();
        if let Err(error) = self.draw() {
            tracing::info!("display lost: {error:#}");
            self.devices_failed();
        }
        self.send_frame_callbacks();
        self.refresh_surfaces();
    }

    fn set_output_size(&mut self, size: (usize, usize)) {
        tracing::info!("output size now {}x{}", size.0, size.1);
        self.output
            .change_current_state(Some(mode(size)), None, None, None);
        self.output.set_preferred(mode(size));
        match new_frame(size) {
            Ok(frame) => self.frame = frame,
            Err(error) => tracing::error!("{error}"),
        }
        self.damage_tracker = OutputDamageTracker::from_output(&self.output);
        if let Some((touch, _)) = &mut self.touch {
            touch.parser.set_size((size.0 as f64, size.1 as f64));
        }
        self.reconfigure_all();
    }

    // ---- devices -----------------------------------------------------

    fn display_active(&self) -> bool {
        self.panel.is_some()
    }

    fn attach_devices(&mut self, mut fds: Vec<OwnedFd>) {
        self.detach_devices();
        if fds.len() != 2 {
            tracing::warn!("waystripd sent {} fds instead of 2", fds.len());
            return self.devices_failed();
        }
        let touch_fd = fds.pop().expect("two fds");
        let card_fd = fds.pop().expect("two fds");
        let panel = if self.fake_devices {
            Panel::open_fake(card_fd)
        } else {
            Panel::open_drm(card_fd)
        };
        let panel = match panel {
            Ok(panel) => panel,
            Err(error) => {
                tracing::info!("display setup failed: {error:#}");
                return self.devices_failed();
            }
        };
        let (w, h) = self.output_size();
        if panel.size != (w as usize, h as usize) {
            self.set_output_size(panel.size);
        }
        let size = (panel.size.0 as f64, panel.size.1 as f64);
        self.panel = Some(panel);
        let touch = touch_fd
            .try_clone()
            .map_err(anyhow::Error::from)
            .and_then(|clone| {
                let device = TouchDevice::open(touch_fd, size, self.fake_devices)?;
                let source = Generic::new(clone, Interest::READ, Mode::Level);
                let token = self
                    .handle
                    .insert_source(source, |_, _, state| Ok(state.touch_readable()))
                    .map_err(|error| error.error)?;
                Ok((device, token))
            });
        match touch {
            Ok(touch) => self.touch = Some(touch),
            Err(error) => {
                // A bar without touch has no Esc; the firmware keys do.
                tracing::warn!("touch device unusable: {error:#}");
                return self.devices_failed();
            }
        }
        tracing::info!("display active");
        self.present_all = true;
        self.broadcast_state();
        self.schedule_frame_now();
    }

    /// The devices stopped working. Normally they were revoked and `Revoked`
    /// is on its way. If it doesn't come, `waystripd` believes we are drawing
    /// while the bar is dark: release it so the firmware keys return, and ask
    /// again later.
    fn devices_failed(&mut self) {
        self.detach_devices();
        let _ = self
            .handle
            .insert_source(Timer::from_duration(REVOKE_LAG), |_, _, state| {
                if state.granted && state.panel.is_none() {
                    state.device_failures += 1;
                    let delay = Duration::from_secs(5 << state.device_failures.min(4));
                    tracing::warn!(
                        "cannot use the Touch Bar's devices; releasing it, next try in {} s",
                        delay.as_secs()
                    );
                    state.release();
                    state.acquire_in(delay);
                }
                TimeoutAction::Drop
            });
    }

    fn acquire_in(&mut self, delay: Duration) {
        let _ = self
            .handle
            .insert_source(Timer::from_duration(delay), |_, _, state| {
                state.acquire_if_mapped();
                TimeoutAction::Drop
            });
    }

    fn detach_devices(&mut self) {
        if let Some((device, token)) = self.touch.take() {
            self.handle.remove(token);
            let down = device.parser.down_slots();
            if let (false, Some(touch)) = (down.is_empty(), self.seat.get_touch()) {
                // smithay 0.7 drops a cancel that directly follows a frame;
                // a shape event (discarded by the cancel) re-arms it.
                for slot in down {
                    let event = ShapeEvent {
                        slot: TouchSlot::from(Some(slot)),
                        major: 0.0,
                        minor: 0.0,
                    };
                    touch.shape(self, &event);
                }
                touch.cancel(self);
            }
        }
        if self.panel.take().is_some() {
            tracing::info!("display inactive");
            // waystripd releases every key on revoke, and stops reporting Fn.
            for conn in self.control.values_mut() {
                conn.held.clear();
            }
            self.fn_pressed = false;
            self.broadcast_state();
        }
    }

    fn touch_readable(&mut self) -> PostAction {
        let Some((device, _)) = &mut self.touch else {
            return PostAction::Remove;
        };
        let mut events = Vec::new();
        let outcome = device.read(&mut events);
        self.deliver_touch(&events);
        if let ReadOutcome::Gone = outcome {
            tracing::info!("touch device gone");
            self.devices_failed();
        }
        PostAction::Continue
    }

    fn deliver_touch(&mut self, events: &[TouchEvent]) {
        let Some(touch) = self.seat.get_touch() else {
            return;
        };
        let time = self.clock.now().as_millis();
        for &event in events {
            match event {
                TouchEvent::Down { slot, x, y } => {
                    let location = (x, y).into();
                    let focus = self.surface_under(location);
                    let serial = SERIAL_COUNTER.next_serial();
                    touch.down(
                        self,
                        focus,
                        &DownEvent {
                            slot: TouchSlot::from(Some(slot)),
                            location,
                            serial,
                            time,
                        },
                    );
                }
                TouchEvent::Motion { slot, x, y } => {
                    let event = MotionEvent {
                        slot: TouchSlot::from(Some(slot)),
                        location: (x, y).into(),
                        time,
                    };
                    touch.motion(self, None, &event);
                }
                TouchEvent::Up { slot } => {
                    let serial = SERIAL_COUNTER.next_serial();
                    touch.up(
                        self,
                        &UpEvent {
                            slot: TouchSlot::from(Some(slot)),
                            serial,
                            time,
                        },
                    );
                }
                TouchEvent::Frame => touch.frame(self),
            }
        }
    }

    // ---- what is shown -------------------------------------------------

    /// Acquire as soon as something is mapped; release once nothing has
    /// been for a while, so a quick shell restart doesn't flap the bar.
    pub fn surfaces_changed(&mut self) {
        let mapped = self.has_content();
        if mapped == self.mapped {
            return;
        }
        self.mapped = mapped;
        if mapped {
            if self.shell_clients.is_empty() {
                tracing::warn!("the shell hasn't bound xdg_wm_base; a hang won't be detected");
            }
            if let Some(token) = self.release_timer.take() {
                self.handle.remove(token);
            }
            self.acquire_if_mapped();
        } else if self.release_timer.is_none() {
            let timer = Timer::from_duration(RELEASE_AFTER);
            let token = self.handle.insert_source(timer, |_, _, state| {
                state.release_timer = None;
                if !state.mapped && state.acquired {
                    tracing::info!("nothing to show; releasing the Touch Bar");
                    state.release();
                }
                TimeoutAction::Drop
            });
            self.release_timer = token.ok();
        }
    }

    fn acquire_if_mapped(&mut self) {
        if self.mapped && !self.acquired {
            tracing::info!("shell surface mapped; acquiring the Touch Bar");
            self.acquired = true;
            self.session_send(&ClientMsg::Acquire);
        }
    }

    fn release(&mut self) {
        self.acquired = false;
        self.granted = false;
        self.session_send(&ClientMsg::Release);
        self.detach_devices();
    }

    // ---- session with waystripd ------------------------------------------

    pub fn session_connect(&mut self) {
        let path = session::socket_path();
        let connected = session::connect_to(&path).and_then(|fd| {
            let source = Generic::new(fd.try_clone()?, Interest::READ, Mode::Level);
            let token = self
                .handle
                .insert_source(source, |_, _, state| Ok(state.session_readable()))?;
            Ok((fd, token))
        });
        match connected {
            Ok(session) => {
                tracing::info!("connected to waystripd at {}", path.display());
                self.session = Some(session);
                if self.acquired {
                    self.session_send(&ClientMsg::Acquire);
                }
            }
            Err(error) => {
                let delay = self.retry.failed();
                if self.retry.first() {
                    tracing::info!(
                        "waystripd not available at {} ({error:#}); retrying",
                        path.display()
                    );
                } else {
                    tracing::debug!("waystripd still not available: {error:#}");
                }
                self.session_reconnect_in(delay);
            }
        }
    }

    fn session_reconnect_in(&mut self, delay: Duration) {
        let _ = self
            .handle
            .insert_source(Timer::from_duration(delay), |_, _, state| {
                state.session_connect();
                TimeoutAction::Drop
            });
    }

    fn session_lost(&mut self, reason: &anyhow::Error) {
        if let Some((_, token)) = self.session.take() {
            self.handle.remove(token);
        }
        self.granted = false;
        self.detach_devices();
        let delay = self.retry.failed();
        // A server that keeps refusing us (no Hello) is only logged once.
        if self.retry.first() {
            tracing::info!("lost waystripd: {reason:#}");
        } else {
            tracing::debug!("lost waystripd: {reason:#}");
        }
        self.session_reconnect_in(delay);
    }

    fn session_send(&mut self, message: &ClientMsg) -> bool {
        let Some((fd, _)) = &self.session else {
            return false;
        };
        match session::send(fd, message) {
            Ok(()) => true,
            Err(error) => {
                self.session_lost(&error);
                false
            }
        }
    }

    fn session_readable(&mut self) -> PostAction {
        loop {
            let Some((fd, _)) = &self.session else {
                return PostAction::Remove;
            };
            match session::recv(fd) {
                Ok(Incoming::Message(message, fds)) => self.on_server_message(message, fds),
                Ok(Incoming::Empty) => return PostAction::Continue,
                Err(error) => {
                    self.session_lost(&error);
                    return PostAction::Continue;
                }
            }
        }
    }

    fn on_server_message(&mut self, message: ServerMsg, fds: Vec<OwnedFd>) {
        match message {
            ServerMsg::Hello { .. } => self.retry.succeeded(),
            ServerMsg::Devices => {
                if self.acquired {
                    self.granted = true;
                    self.attach_devices(fds);
                }
            }
            ServerMsg::Revoked { reason } => {
                tracing::info!("waystripd revoked the devices: {reason:?}");
                self.granted = false;
                self.device_failures = 0;
                self.detach_devices();
            }
            ServerMsg::Ping { seq } => {
                self.session_send(&ClientMsg::Pong { seq });
            }
            ServerMsg::Fn { pressed } => {
                if self.fn_pressed != pressed {
                    self.fn_pressed = pressed;
                    self.broadcast_state();
                }
            }
        }
    }

    // ---- control socket ----------------------------------------------

    pub fn control_accept(&mut self) -> PostAction {
        loop {
            let stream = match self.control_listener.accept() {
                Ok((stream, _)) => stream,
                Err(error) if error.kind() == ErrorKind::WouldBlock => return PostAction::Continue,
                Err(error) => {
                    tracing::warn!("control socket: {error}");
                    return PostAction::Continue;
                }
            };
            if self.control.len() >= MAX_CONTROL_CONNS {
                tracing::warn!("too many control connections; refused one");
                continue;
            }
            let id = self.next_conn;
            self.next_conn += 1;
            let registered = stream
                .set_nonblocking(true)
                .and_then(|()| stream.try_clone())
                .map(|clone| {
                    let source = Generic::new(clone, Interest::READ, Mode::Level);
                    self.handle
                        .insert_source(source, move |_, _, state| Ok(state.control_readable(id)))
                });
            let Ok(Ok(token)) = registered else {
                continue;
            };
            self.control.insert(
                id,
                ControlConn {
                    stream,
                    buffer: LineBuffer::default(),
                    held: Held::default(),
                    token,
                },
            );
            let line = control::state_line(self.fn_pressed, self.display_active());
            self.control_write(id, &line);
        }
    }

    fn control_readable(&mut self, id: u64) -> PostAction {
        let mut bytes = [0u8; 4096];
        let Some(conn) = self.control.get_mut(&id) else {
            return PostAction::Remove;
        };
        let lines = match conn.stream.read(&mut bytes) {
            Ok(0) => {
                self.control_close(id);
                return PostAction::Remove;
            }
            Ok(len) => conn.buffer.push(&bytes[..len]),
            Err(error)
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
            {
                return PostAction::Continue;
            }
            Err(_) => {
                self.control_close(id);
                return PostAction::Remove;
            }
        };
        let Ok(lines) = lines else {
            self.control_write(id, &control::error_line("line too long"));
            self.control_close(id);
            return PostAction::Remove;
        };
        let display = self.display_active();
        for line in lines {
            let Some(conn) = self.control.get_mut(&id) else {
                break;
            };
            let result = control::handle_line(&line, &mut conn.held, display).and_then(|effects| {
                if self.apply(&effects) {
                    Ok(())
                } else {
                    Err("waystripd is not connected".into())
                }
            });
            if let Err(message) = result {
                self.control_write(id, &control::error_line(&message));
            }
        }
        if self.control.contains_key(&id) {
            PostAction::Continue
        } else {
            PostAction::Remove
        }
    }

    fn apply(&mut self, effects: &[Effect]) -> bool {
        effects.iter().all(|effect| match *effect {
            Effect::Key { code, pressed } => self.session_send(&ClientMsg::Key { code, pressed }),
            Effect::Backlight(level) => self.session_send(&ClientMsg::Backlight { level }),
        })
    }

    /// Messages are tiny and rare; a client whose buffer is full isn't
    /// reading, so it's dropped rather than buffered for.
    fn control_write(&mut self, id: u64, line: &str) {
        let Some(conn) = self.control.get_mut(&id) else {
            return;
        };
        match conn.stream.write(line.as_bytes()) {
            Ok(len) if len == line.len() => {}
            _ => self.control_close(id),
        }
    }

    fn control_close(&mut self, id: u64) {
        if let Some(mut conn) = self.control.remove(&id) {
            self.handle.remove(conn.token);
            let releases = conn.held.release_all();
            if self.display_active() {
                self.apply(&releases);
            }
        }
    }

    fn broadcast_state(&mut self) {
        let line = control::state_line(self.fn_pressed, self.display_active());
        let ids: Vec<u64> = self.control.keys().copied().collect();
        for id in ids {
            self.control_write(id, &line);
        }
    }

    // ---- the shell ---------------------------------------------------

    pub fn shell_start(&mut self) {
        let dirs = Dirs::from_env();
        let config = match config::load(&dirs.config_file()) {
            Ok(config) => config,
            Err(error) => {
                tracing::error!("config: {error:#}; not starting a shell until it is fixed");
                let delay = self.backoff.exited(Duration::ZERO);
                return self.shell_start_in(delay);
            }
        };
        let Some(choice) = config::choose_shell(&config, &dirs, |path| path.exists()) else {
            tracing::error!(
                "no shell: set `command` in {} or install {}",
                dirs.config_file().display(),
                dirs.data_dir.join("touchbar/shell.qml").display()
            );
            let delay = self.backoff.exited(Duration::ZERO);
            return self.shell_start_in(delay);
        };
        let environment = Environment {
            wayland_display: self.wayland_display.clone(),
            control_socket: self.control_path.display().to_string(),
            overrides: config.env,
        };
        let spawned = shell::spawn(&choice, &environment).and_then(|running| {
            let source = Generic::new(running.pidfd.try_clone()?, Interest::READ, Mode::Level);
            match self.handle.insert_source(source, |_, _, state| {
                state.shell_exited();
                Ok(PostAction::Remove)
            }) {
                Ok(token) => Ok((running, token)),
                Err(error) => {
                    shell::stop(running, Duration::ZERO);
                    Err(error.error.into())
                }
            }
        });
        match spawned {
            Ok((running, token)) => {
                tracing::info!(
                    "shell started: pid {} from {}",
                    running.pid(),
                    choice.origin
                );
                self.shell = Some((running, token));
                self.shell_origin = Some(choice);
            }
            Err(error) => {
                tracing::error!("{error:#}");
                let delay = self.backoff.exited(Duration::ZERO);
                self.shell_start_in(delay);
            }
        }
    }

    fn shell_start_in(&mut self, delay: Duration) {
        let _ = self
            .handle
            .insert_source(Timer::from_duration(delay), |_, _, state| {
                state.shell_start();
                TimeoutAction::Drop
            });
    }

    fn shell_exited(&mut self) {
        let Some((mut running, _)) = self.shell.take() else {
            return;
        };
        let status = running
            .child
            .wait()
            .map(|s| s.to_string())
            .unwrap_or_else(|e| e.to_string());
        // Whatever the shell left behind in its group goes too.
        running.signal(Signal::SIGKILL);
        let ran = running.started.elapsed();
        let delay = self.backoff.exited(ran);
        tracing::warn!(
            "shell exited ({status}) after {:.1} s; restarting in {:.1} s",
            ran.as_secs_f64(),
            delay.as_secs_f64()
        );
        if self.backoff.gave_up() {
            let origin = self
                .shell_origin
                .as_ref()
                .map_or_else(String::new, |c| c.origin.clone());
            let hint = match &self.shell_origin {
                Some(choice) if !choice.is_default => {
                    " This is your own configuration; the default shell is NOT used in its place. \
                     Fix it, or remove it to get the default."
                }
                _ => "",
            };
            tracing::error!(
                "the shell from {origin} keeps exiting; the Touch Bar is back to its firmware keys.{hint} \
                 Retrying once a minute."
            );
        }
        self.shell_start_in(delay);
    }

    /// The panel may have lost its contents in suspend, and an idle shell
    /// wouldn't redraw them.
    fn redraw_after_resume(&mut self) {
        let suspended = suspended();
        if suspended > self.suspended + Duration::from_secs(1) {
            self.present_all = true;
            self.schedule_frame_now();
        }
        self.suspended = suspended;
    }

    /// Pings every client that bound xdg_wm_base; disconnects hung ones and
    /// kills the shell if it was one of them.
    pub fn watchdog(&mut self) {
        self.redraw_after_resume();
        // Disconnects of the past second; only needed right after a hang.
        let _ = self.gone_clients.lock().map(|mut gone| gone.clear());
        self.shell_clients.retain(|(client, _)| client.alive());
        let mut hung = false;
        for (client, pending) in &mut self.shell_clients {
            match pending {
                None => {
                    if client.send_ping(SERIAL_COUNTER.next_serial()).is_ok() {
                        *pending = Some(Instant::now());
                    }
                }
                Some(since) if since.elapsed() > PING_TIMEOUT => {
                    tracing::warn!(
                        "a client ignored pings for {} s; disconnecting it",
                        PING_TIMEOUT.as_secs()
                    );
                    // Disconnects synchronously, which records its pid.
                    let _ = client.unresponsive();
                    *pending = None;
                    hung = true;
                }
                Some(_) => {}
            }
        }
        let Some((running, _)) = &self.shell else {
            return;
        };
        let gone = self
            .gone_clients
            .lock()
            .map(|gone| gone.clone())
            .unwrap_or_default();
        let group = running.pid() as i32;
        let in_group = |pid: i32| {
            pid == group
                || nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(pid)))
                    .is_ok_and(|g| g.as_raw() == group)
        };
        if hung && gone.into_iter().any(in_group) {
            tracing::warn!("the shell is hung; killing it");
            running.signal(Signal::SIGKILL);
        }
    }

    pub fn shutdown(&mut self) {
        if self.acquired {
            self.release();
        }
        if let Some((running, token)) = self.shell.take() {
            self.handle.remove(token);
            shell::stop(running, Duration::from_millis(500));
        }
        let _ = std::fs::remove_file(&self.control_path);
    }
}

/// Time spent suspended: `CLOCK_BOOTTIME` counts it, `CLOCK_MONOTONIC` doesn't.
fn suspended() -> Duration {
    let clock = |id| {
        nix::time::clock_gettime(id).map_or(Duration::ZERO, |t| {
            Duration::new(t.tv_sec() as u64, t.tv_nsec() as u32)
        })
    };
    clock(nix::time::ClockId::CLOCK_BOOTTIME)
        .saturating_sub(clock(nix::time::ClockId::CLOCK_MONOTONIC))
}

fn new_frame(size: (usize, usize)) -> anyhow::Result<pixman::Image<'static, 'static>> {
    pixman::Image::new(pixman::FormatCode::X8R8G8B8, size.0, size.1, true)
        .map_err(|_| anyhow::anyhow!("cannot allocate a {}x{} frame", size.0, size.1))
}
