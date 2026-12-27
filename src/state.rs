use std::{
    cell::{Cell, RefCell},
    ffi::OsString,
    rc::Rc,
    sync::Arc,
    time::Instant,
};

use smithay::{
    desktop::{PopupManager, Space, Window, WindowSurfaceType},
    input::{Seat, SeatState},
    reexports::{
        calloop::{EventLoop, Interest, LoopSignal, Mode, PostAction, generic::Generic},
        wayland_server::{
            Display, DisplayHandle,
            backend::{ClientData, ClientId, DisconnectReason},
            protocol::wl_surface::WlSurface,
        },
    },
    utils::{Logical, Point, Size},
    wayland::{
        compositor::{CompositorClientState, CompositorState},
        output::OutputManagerState,
        seat::WaylandFocus,
        selection::data_device::DataDeviceState,
        shell::xdg::XdgShellState,
        shm::ShmState,
        socket::ListeningSocketSource,
    },
};

use crate::{backend::WinitBackend, layout::LayoutState, window::WindowRegistry};

pub struct Nagi {
    pub display_handle: DisplayHandle,
    pub benchmark: Option<crate::benchmark::BenchmarkMetrics>,
    pub socket_name: OsString,
    pub start_time: Instant,
    pub loop_signal: LoopSignal,
    pub redraw_sender: Option<smithay::reexports::calloop::channel::Sender<()>>,
    pub redraw_pending: Rc<Cell<bool>>,
    pub winit_backend: Option<Rc<RefCell<WinitBackend>>>,
    pub dmabuf_state: smithay::wayland::dmabuf::DmabufState,
    pub dmabuf_global: Option<smithay::wayland::dmabuf::DmabufGlobal>,
    pub space: Space<Window>,
    pub windows: WindowRegistry,
    pub layout: LayoutState,
    pub popups: PopupManager,
    pub popup_grab: Option<smithay::desktop::PopupGrab<Self>>,
    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub shm_state: ShmState,
    #[allow(dead_code)]
    pub output_manager_state: OutputManagerState,
    pub data_device_state: DataDeviceState,
    pub seat_state: SeatState<Self>,
    #[allow(dead_code)]
    pub seat: Seat<Self>,
}

impl Nagi {
    pub fn new(event_loop: &mut EventLoop<Self>, display: Display<Self>) -> Self {
        let display_handle = display.handle();
        let socket_name = Self::init_wayland_listener(display, event_loop);
        let mut seat_state = SeatState::new();
        let mut seat = seat_state.new_wl_seat(&display_handle, "seat0");
        seat.add_keyboard(Default::default(), 200, 25)
            .expect("keyboard setup");
        seat.add_pointer();

        Self {
            display_handle: display_handle.clone(),
            benchmark: None,
            socket_name,
            start_time: Instant::now(),
            loop_signal: event_loop.get_signal(),
            redraw_sender: None,
            redraw_pending: Rc::new(Cell::new(false)),
            winit_backend: None,
            dmabuf_state: smithay::wayland::dmabuf::DmabufState::new(),
            dmabuf_global: None,
            space: Space::default(),
            windows: WindowRegistry::default(),
            layout: LayoutState::default(),
            popups: PopupManager::default(),
            popup_grab: None,
            compositor_state: CompositorState::new::<Self>(&display_handle),
            xdg_shell_state: XdgShellState::new::<Self>(&display_handle),
            shm_state: ShmState::new::<Self>(&display_handle, vec![]),
            output_manager_state: OutputManagerState::new_with_xdg_output::<Self>(&display_handle),
            data_device_state: DataDeviceState::new::<Self>(&display_handle),
            seat_state,
            seat,
        }
    }

    fn init_wayland_listener(display: Display<Self>, event_loop: &mut EventLoop<Self>) -> OsString {
        let listening_socket = ListeningSocketSource::new_auto().expect("Wayland socket");
        let socket_name = listening_socket.socket_name().to_os_string();
        let handle = event_loop.handle();

        handle
            .insert_source(listening_socket, move |stream, _, state| {
                state
                    .display_handle
                    .insert_client(stream, Arc::new(ClientState::default()))
                    .expect("Wayland client insertion");
            })
            .expect("Wayland socket source");

        handle
            .insert_source(
                Generic::new(display, Interest::READ, Mode::Level),
                |_, display, state| {
                    unsafe { display.get_mut().dispatch_clients(state).unwrap() };
                    state.display_handle.flush_clients().unwrap();
                    Ok(PostAction::Continue)
                },
            )
            .expect("Wayland display source");

        socket_name
    }

    pub fn surface_under(
        &self,
        position: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        self.space
            .element_under(position)
            .and_then(|(window, location)| {
                window
                    .surface_under(position - location.to_f64(), WindowSurfaceType::ALL)
                    .map(|(surface, surface_position)| {
                        (surface, (surface_position + location).to_f64())
                    })
            })
    }

    pub fn set_viewport(&mut self, viewport: Size<f64, Logical>) {
        self.layout.set_viewport(viewport);
        self.relayout();
    }

    pub fn relayout(&mut self) {
        let placements = self
            .space
            .elements()
            .filter_map(|window| {
                let surface = window.wl_surface()?;
                let id = self.windows.id_for_surface(&surface)?;
                let geometry = self.layout.geometry(id)?;
                Some((
                    window.clone(),
                    geometry.loc.to_i32_round(),
                    geometry.size.to_i32_round(),
                ))
            })
            .collect::<Vec<_>>();

        for (window, location, size) in placements {
            if let Some(toplevel) = window.toplevel() {
                toplevel.with_pending_state(|state| state.size = Some(size));
                toplevel.send_pending_configure();
            }
            self.space.map_element(window, location, false);
        }
        self.space.refresh();
    }

    pub fn sync_window_lifecycle(&mut self) -> bool {
        let mapped = self
            .space
            .elements()
            .filter_map(|window| {
                window
                    .wl_surface()
                    .as_ref()
                    .and_then(|surface| self.windows.id_for_surface(surface))
            })
            .collect::<Vec<_>>();
        let stale = self
            .windows
            .ids()
            .filter(|id| !mapped.contains(id))
            .collect::<Vec<_>>();
        if stale.is_empty() {
            return false;
        }

        for id in stale {
            self.layout.remove_window(id);
            self.windows.remove(id);
        }
        self.relayout();
        if let Some(id) = self.layout.focused_window() {
            self.focus_window(id);
        } else if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.set_focus(self, None, smithay::utils::SERIAL_COUNTER.next_serial());
        }
        true
    }

    pub fn set_redraw_sender(&mut self, sender: smithay::reexports::calloop::channel::Sender<()>) {
        self.redraw_sender = Some(sender);
    }

    pub fn request_redraw(&self) {
        if !self.redraw_pending.replace(true)
            && let Some(sender) = &self.redraw_sender
        {
            let _ = sender.send(());
        }
    }
}

#[derive(Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}
