use crate::{
    backend::{WinitBackend, frame::FrameState},
    layout::LayoutState,
    window::WindowRegistry,
};
use smithay::{
    desktop::{PopupManager, Space, Window},
    input::{Seat, SeatState},
    reexports::{
        calloop::{EventLoop, LoopSignal},
        wayland_server::{Display, DisplayHandle},
    },
    utils::{ClockSource, Monotonic},
    wayland::{
        compositor::CompositorState, output::OutputManagerState, presentation::PresentationState,
        selection::data_device::DataDeviceState, shell::xdg::XdgShellState, shm::ShmState,
    },
};
use std::{
    cell::{Cell, RefCell},
    ffi::OsString,
    rc::Rc,
    sync::{Arc, atomic::AtomicBool},
    time::Instant,
};
pub struct Nagi {
    pub display_handle: DisplayHandle,
    pub benchmark: Option<crate::benchmark::metrics::BenchmarkMetrics>,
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
}
