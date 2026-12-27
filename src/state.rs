use std::{
    cell::{Cell, RefCell},
    ffi::OsString,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use smithay::{
    backend::renderer::element::{RenderElementStates, default_primary_scanout_output_compare},
    desktop::{
        PopupManager, Space, Window, WindowSurfaceType,
        utils::{
            OutputPresentationFeedback, surface_presentation_feedback_flags_from_states,
            surface_primary_scanout_output, update_surface_primary_scanout_output,
        },
    },
    input::{Seat, SeatState},
    output::Output,
    reexports::{
        calloop::{EventLoop, Interest, LoopSignal, Mode, PostAction, generic::Generic},
        wayland_server::{
            Display, DisplayHandle, Resource,
            backend::{ClientData, ClientId, DisconnectReason},
            protocol::wl_surface::WlSurface,
        },
    },
    utils::{Clock, ClockSource, Logical, Monotonic, Point, Size},
    wayland::{
        compositor::{CompositorClientState, CompositorState},
        output::OutputManagerState,
        presentation::{PresentationState, Refresh},
        seat::WaylandFocus,
        selection::data_device::DataDeviceState,
        shell::xdg::XdgShellState,
        shm::ShmState,
        socket::ListeningSocketSource,
    },
};

use crate::{backend::WinitBackend, layout::LayoutState, window::WindowRegistry};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameState {
    Idle,
    Queued,
    Requested,
    Rendering,
    NeedsRedraw,
    Submitted,
    QueuedAfterSubmit,
}

pub struct Nagi {
    pub display_handle: DisplayHandle,
    pub benchmark: Option<crate::benchmark::BenchmarkMetrics>,
    pub socket_name: OsString,
    pub start_time: Instant,
    pub loop_signal: LoopSignal,
    pub redraw_sender: Option<smithay::reexports::calloop::channel::Sender<()>>,
    pub frame_state: Rc<Cell<FrameState>>,
    pub lifecycle_dirty: Arc<AtomicBool>,
    pub winit_backend: Option<Rc<RefCell<WinitBackend>>>,
    pub dmabuf_state: smithay::wayland::dmabuf::DmabufState,
    pub dmabuf_global: Option<smithay::wayland::dmabuf::DmabufGlobal>,
    #[allow(dead_code)]
    pub presentation_state: PresentationState,
    pub presentation_sequence: u64,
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
        let lifecycle_dirty = Arc::new(AtomicBool::new(false));
        let socket_name = Self::init_wayland_listener(display, event_loop, lifecycle_dirty.clone());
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
            frame_state: Rc::new(Cell::new(FrameState::Idle)),
            lifecycle_dirty,
            winit_backend: None,
            dmabuf_state: smithay::wayland::dmabuf::DmabufState::new(),
            dmabuf_global: None,
            presentation_state: PresentationState::new::<Self>(
                &display_handle,
                Monotonic::ID as u32,
            ),
            presentation_sequence: 0,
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

    fn init_wayland_listener(
        display: Display<Self>,
        event_loop: &mut EventLoop<Self>,
        lifecycle_dirty: Arc<AtomicBool>,
    ) -> OsString {
        let listening_socket = ListeningSocketSource::new_auto().expect("Wayland socket");
        let socket_name = listening_socket.socket_name().to_os_string();
        let handle = event_loop.handle();

        handle
            .insert_source(listening_socket, move |stream, _, state| {
                state
                    .display_handle
                    .insert_client(stream, Arc::new(ClientState::new(lifecycle_dirty.clone())))
                    .expect("Wayland client insertion");
            })
            .expect("Wayland socket source");

        handle
            .insert_source(
                Generic::new(display, Interest::READ, Mode::Level),
                |_, display, state| {
                    unsafe { display.get_mut().dispatch_clients(state).unwrap() };
                    if state.lifecycle_dirty.swap(false, Ordering::AcqRel)
                        && state.sync_window_lifecycle()
                    {
                        state.request_redraw();
                    }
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
            if let Some(toplevel) = window.toplevel()
                && window.geometry().size != size
            {
                toplevel.with_pending_state(|state| state.size = Some(size));
                toplevel.send_pending_configure();
            }
            self.space.map_element(window, location, false);
        }
        self.space.refresh();
    }

    pub fn sync_window_lifecycle(&mut self) -> bool {
        let dead_elements = self
            .space
            .elements()
            .filter(|window| {
                window.wl_surface().is_some_and(|surface| {
                    !surface.is_alive() || self.windows.id_for_surface(surface.as_ref()).is_none()
                })
            })
            .cloned()
            .collect::<Vec<_>>();
        let removed_elements = !dead_elements.is_empty();
        for window in dead_elements {
            self.space.unmap_elem(&window);
        }

        let mapped = self
            .space
            .elements()
            .filter_map(|window| {
                window
                    .wl_surface()
                    .as_ref()
                    .filter(|surface| surface.as_ref().is_alive())
                    .and_then(|surface| self.windows.id_for_surface(surface.as_ref()))
            })
            .collect::<Vec<_>>();
        let stale = self
            .windows
            .ids()
            .filter(|id| !mapped.contains(id))
            .collect::<Vec<_>>();
        if stale.is_empty() {
            if removed_elements {
                self.space.refresh();
            }
            return removed_elements;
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
        match self.frame_state.get() {
            FrameState::Idle => {
                self.frame_state.set(FrameState::Queued);
                if let Some(sender) = &self.redraw_sender {
                    let _ = sender.send(());
                }
            }
            FrameState::Rendering => self.frame_state.set(FrameState::NeedsRedraw),
            FrameState::Submitted => self.frame_state.set(FrameState::QueuedAfterSubmit),
            FrameState::Queued
            | FrameState::Requested
            | FrameState::NeedsRedraw
            | FrameState::QueuedAfterSubmit => {}
        }
    }

    pub fn update_primary_scanout(&self, output: &Output, render_states: &RenderElementStates) {
        self.space.elements().for_each(|window| {
            window.with_surfaces(|surface, states| {
                update_surface_primary_scanout_output(
                    surface,
                    output,
                    states,
                    render_states,
                    default_primary_scanout_output_compare,
                );
            });
        });
    }

    pub fn present_frame(&mut self, output: &Output, render_states: &RenderElementStates) {
        let mut feedback = OutputPresentationFeedback::new(output);
        self.space.elements().for_each(|window| {
            window.take_presentation_feedback(
                &mut feedback,
                surface_primary_scanout_output,
                |surface, _| {
                    surface_presentation_feedback_flags_from_states(surface, render_states)
                },
            );
        });
        feedback.presented::<_, Monotonic>(
            Clock::<Monotonic>::new().now(),
            Refresh::fixed(Duration::from_micros(16_667)),
            self.presentation_sequence,
            smithay::reexports::wayland_protocols::wp::presentation_time::server::
                wp_presentation_feedback::Kind::empty(),
        );
        self.presentation_sequence = self.presentation_sequence.wrapping_add(1);
    }
}

pub struct ClientState {
    pub compositor_state: CompositorClientState,
    lifecycle_dirty: Arc<AtomicBool>,
}

impl ClientState {
    fn new(lifecycle_dirty: Arc<AtomicBool>) -> Self {
        Self {
            compositor_state: CompositorClientState::default(),
            lifecycle_dirty,
        }
    }
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {
        self.lifecycle_dirty.store(true, Ordering::Release);
    }
}
