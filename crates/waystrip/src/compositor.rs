//! Wayland protocol handlers, rendering and hit testing.

use std::time::Duration;

use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::pixman::PixmanRenderer;
use smithay::backend::renderer::utils::{on_commit_buffer_handler, with_renderer_surface_state};
use smithay::backend::renderer::Bind;
use smithay::desktop::{
    layer_map_for_output, space::render_output, LayerSurface, PopupKind, PopupManager, Window,
    WindowSurfaceType,
};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::output::Output;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::protocol::{
    wl_buffer::WlBuffer, wl_output::WlOutput, wl_seat::WlSeat, wl_surface::WlSurface,
};
use smithay::reexports::wayland_server::Client;
use smithay::utils::{Logical, Point, Serial};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    add_pre_commit_hook, get_parent, get_role, is_sync_subsurface, with_states,
    CompositorClientState, CompositorHandler, CompositorState,
};
use smithay::wayland::fractional_scale::{with_fractional_scale, FractionalScaleHandler};
use smithay::wayland::output::OutputHandler;
use smithay::wayland::shell::wlr_layer::{
    Anchor, Layer, LayerSurface as WlrLayerSurface, LayerSurfaceCachedState, LayerSurfaceData,
    WlrLayerShellHandler, WlrLayerShellState, LAYER_SURFACE_ROLE,
};
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ShellClient, ToplevelSurface, XdgShellHandler, XdgShellState,
    XdgToplevelSurfaceData,
};
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::{
    delegate_compositor, delegate_fractional_scale, delegate_layer_shell, delegate_output,
    delegate_seat, delegate_shm, delegate_viewporter, delegate_xdg_shell,
};

use crate::rotate::Rect;
use crate::state::{ClientState, State};

impl State {
    pub fn output_size(&self) -> (i32, i32) {
        let mode = self.output.current_mode().expect("output has a mode");
        (mode.size.w, mode.size.h)
    }

    /// Topmost surface under `point`, with its origin, in stacking order.
    pub fn surface_under(
        &self,
        point: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        let map = layer_map_for_output(&self.output);
        let in_layer = |layer| {
            let surface = map.layer_under(layer, point)?;
            let origin = map.layer_geometry(surface)?.loc;
            let (wl, location) =
                surface.surface_under(point - origin.to_f64(), WindowSurfaceType::ALL)?;
            Some((wl, (location + origin).to_f64()))
        };
        in_layer(Layer::Overlay)
            .or_else(|| in_layer(Layer::Top))
            .or_else(|| {
                let (window, origin) = self.space.element_under(point)?;
                let (wl, location) =
                    window.surface_under(point - origin.to_f64(), WindowSurfaceType::ALL)?;
                Some((wl, (location + origin).to_f64()))
            })
            .or_else(|| in_layer(Layer::Bottom))
            .or_else(|| in_layer(Layer::Background))
    }

    /// Whether any shell surface has a buffer, i.e. there is something to show.
    pub fn has_content(&self) -> bool {
        let has_buffer = |surface: &WlSurface| {
            with_renderer_surface_state(surface, |s| s.buffer().is_some()).unwrap_or(false)
        };
        layer_map_for_output(&self.output)
            .layers()
            .any(|layer| has_buffer(layer.wl_surface()))
            || self
                .space
                .elements()
                .any(|w| w.toplevel().is_some_and(|t| has_buffer(t.wl_surface())))
    }

    /// Renders into the landscape frame and returns the damaged rectangles.
    pub fn render(&mut self) -> anyhow::Result<Vec<Rect>> {
        let damage = {
            let mut target = self.renderer.bind(&mut self.frame)?;
            render_output::<_, WaylandSurfaceRenderElement<PixmanRenderer>, _, _>(
                &self.output,
                &mut self.renderer,
                &mut target,
                1.0,
                1,
                [&self.space],
                &[],
                &mut self.damage_tracker,
                [0.0, 0.0, 0.0, 1.0],
            )
            .map_err(|error| anyhow::anyhow!("rendering failed: {error:?}"))?
            .damage
            .cloned()
            .unwrap_or_default()
        };
        Ok(damage
            .iter()
            .filter(|r| r.size.w > 0 && r.size.h > 0)
            .map(|r| {
                Rect::new(
                    r.loc.x.max(0) as usize,
                    r.loc.y.max(0) as usize,
                    r.size.w as usize,
                    r.size.h as usize,
                )
            })
            .collect())
    }

    pub fn send_frame_callbacks(&mut self) {
        let time = self.clock.now();
        let output = self.output.clone();
        for window in self.space.elements() {
            window.send_frame(&output, time, None, |_, _| Some(output.clone()));
        }
        for layer in layer_map_for_output(&output).layers() {
            layer.send_frame(&output, time, None, |_, _| Some(output.clone()));
        }
    }

    pub fn refresh_surfaces(&mut self) {
        self.space.refresh();
        self.popups.cleanup();
        layer_map_for_output(&self.output).cleanup();
    }

    fn configure_toplevel(&self, toplevel: &ToplevelSurface) {
        let (w, h) = self.output_size();
        toplevel.with_pending_state(|state| {
            state.states.set(xdg_toplevel::State::Fullscreen);
            state.states.set(xdg_toplevel::State::Activated);
            state.size = Some((w, h).into());
        });
    }

    /// After an output size change: tell every surface.
    pub fn reconfigure_all(&mut self) {
        layer_map_for_output(&self.output).arrange();
        for window in self.space.elements() {
            if let Some(toplevel) = window.toplevel() {
                self.configure_toplevel(toplevel);
                if toplevel.is_initial_configure_sent() {
                    toplevel.send_pending_configure();
                }
            }
        }
    }

    fn initial_configures(&mut self, surface: &WlSurface) {
        if let Some(window) = self
            .space
            .elements()
            .find(|w| w.toplevel().is_some_and(|t| t.wl_surface() == surface))
        {
            let toplevel = window.toplevel().expect("wayland window");
            let sent = with_states(surface, |states| {
                states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .is_some_and(|data| {
                        data.lock()
                            .map(|data| data.initial_configure_sent)
                            .unwrap_or(true)
                    })
            });
            if !sent {
                toplevel.send_configure();
            }
        }

        if let Some(PopupKind::Xdg(popup)) = self.popups.find_popup(surface) {
            if !popup.is_initial_configure_sent() {
                let _ = popup.send_configure();
            }
        }

        let mut map = layer_map_for_output(&self.output);
        if map
            .layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
            .is_some()
        {
            let sent = with_states(surface, |states| {
                states
                    .data_map
                    .get::<LayerSurfaceData>()
                    .is_some_and(|data| {
                        data.lock()
                            .map(|data| data.initial_configure_sent)
                            .unwrap_or(true)
                    })
            });
            map.arrange();
            if !sent {
                if let Some(layer) = map.layer_for_surface(surface, WindowSurfaceType::TOPLEVEL) {
                    layer.layer_surface().send_configure();
                }
            }
        }
    }
}

fn set_pending_anchor(surface: &WlSurface, anchor: Anchor) {
    with_states(surface, |states| {
        states
            .cached_state
            .get::<LayerSurfaceCachedState>()
            .pending()
            .anchor = anchor;
    });
}

impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client
            .get_data::<ClientState>()
            .expect("our client data")
            .compositor
    }

    /// Qt closes a window by destroying the layer surface and then committing
    /// the bare wl_surface. smithay 0.7.1 has reset the size and anchors by
    /// then, finds them invalid and disconnects the client, e.g. whenever
    /// Quickshell reloads. This hook runs before smithay's and gives such a
    /// commit anchors that pass.
    fn new_surface(&mut self, surface: &WlSurface) {
        add_pre_commit_hook::<State, _>(surface, |state, _, surface| {
            if get_role(surface) != Some(LAYER_SURFACE_ROLE)
                || layer_map_for_output(&state.output)
                    .layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
                    .is_some()
            {
                return;
            }
            set_pending_anchor(surface, Anchor::all());
        });
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        if !is_sync_subsurface(surface) {
            let mut root = surface.clone();
            while let Some(parent) = get_parent(&root) {
                root = parent;
            }
            if let Some(window) = self
                .space
                .elements()
                .find(|w| w.toplevel().is_some_and(|t| t.wl_surface() == &root))
            {
                window.on_commit();
            }
        }
        self.popups.commit(surface);
        self.initial_configures(surface);
        self.surfaces_changed();
        self.schedule_frame();
    }
}

impl BufferHandler for State {
    fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
}

impl ShmHandler for State {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl SeatHandler for State {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }
}

impl OutputHandler for State {}

impl FractionalScaleHandler for State {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        with_states(&surface, |states| {
            with_fractional_scale(states, |scale| scale.set_preferred_scale(1.0))
        });
    }
}

impl XdgShellHandler for State {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_client(&mut self, client: ShellClient) {
        tracing::info!("a client bound xdg_wm_base; hangs will be detected");
        self.shell_clients.push((client, None));
    }

    fn client_pong(&mut self, client: ShellClient) {
        for (known, pending) in &mut self.shell_clients {
            if *known == client {
                *pending = None;
            }
        }
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        self.configure_toplevel(&surface);
        self.space
            .map_element(Window::new_wayland_window(surface), (0, 0), true);
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        let window = self
            .space
            .elements()
            .find(|w| w.toplevel() == Some(&surface))
            .cloned();
        if let Some(window) = window {
            self.space.unmap_elem(&window);
        }
        self.surfaces_changed();
        self.schedule_frame();
    }

    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        surface.with_pending_state(|state| state.geometry = positioner.get_geometry());
        if let Err(error) = self.popups.track_popup(PopupKind::Xdg(surface)) {
            tracing::warn!("popup: {error}");
        }
    }

    fn popup_destroyed(&mut self, _surface: PopupSurface) {
        self.schedule_frame();
    }

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        surface.with_pending_state(|state| {
            state.geometry = positioner.get_geometry();
            state.positioner = positioner;
        });
        surface.send_repositioned(token);
    }

    fn grab(&mut self, _surface: PopupSurface, _seat: WlSeat, _serial: Serial) {}

    // Everything is fullscreen already; just acknowledge.
    fn fullscreen_request(&mut self, surface: ToplevelSurface, _output: Option<WlOutput>) {
        self.configure_toplevel(&surface);
        if surface.is_initial_configure_sent() {
            surface.send_pending_configure();
        }
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        self.fullscreen_request(surface, None);
    }
}

impl WlrLayerShellHandler for State {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layer_shell_state
    }

    fn new_layer_surface(
        &mut self,
        surface: WlrLayerSurface,
        _output: Option<WlOutput>,
        _layer: Layer,
        namespace: String,
    ) {
        // The surface may have had a layer role before; see `new_surface`.
        set_pending_anchor(surface.wl_surface(), Anchor::empty());
        let mut map = layer_map_for_output(&self.output);
        if let Err(error) = map.map_layer(&LayerSurface::new(surface, namespace)) {
            tracing::warn!("layer surface: {error}");
        }
    }

    fn layer_destroyed(&mut self, surface: WlrLayerSurface) {
        {
            let mut map = layer_map_for_output(&self.output);
            let layer = map
                .layers()
                .find(|l| l.layer_surface() == &surface)
                .cloned();
            if let Some(layer) = layer {
                map.unmap_layer(&layer);
            }
        }
        self.surfaces_changed();
        self.schedule_frame();
    }

    fn new_popup(&mut self, _parent: WlrLayerSurface, _popup: PopupSurface) {}
}

/// A rendered frame's pixels, and its stride in pixels.
pub fn pixels<'a>(
    frame: &'a smithay::reexports::pixman::Image<'static, 'static>,
) -> (&'a [u32], usize) {
    let stride = frame.stride() / 4;
    // SAFETY: pixman owns `height * stride` pixels for the image's lifetime.
    let pixels = unsafe { std::slice::from_raw_parts(frame.data(), stride * frame.height()) };
    (pixels, stride)
}

/// How long a frame lasts while the display is ours.
pub const FRAME: Duration = Duration::from_nanos(16_666_667);
/// Frame callback pace while nothing is shown, to get surfaces mapped
/// without letting animations spin.
pub const IDLE_FRAME: Duration = Duration::from_millis(500);

pub fn seat(
    seat_state: &mut SeatState<State>,
    display: &smithay::reexports::wayland_server::DisplayHandle,
) -> Seat<State> {
    let mut seat = seat_state.new_wl_seat(display, "seat0");
    seat.add_touch();
    seat
}

pub fn popups() -> PopupManager {
    PopupManager::default()
}

pub fn new_output() -> Output {
    use smithay::output::{PhysicalProperties, Subpixel};
    Output::new(
        "TouchBar".into(),
        PhysicalProperties {
            // About 227 dpi.
            size: (225, 7).into(),
            subpixel: Subpixel::Unknown,
            make: "Apple".into(),
            model: "Touch Bar".into(),
        },
    )
}

delegate_compositor!(State);
delegate_shm!(State);
delegate_seat!(State);
delegate_output!(State);
delegate_xdg_shell!(State);
delegate_layer_shell!(State);
delegate_viewporter!(State);
delegate_fractional_scale!(State);
