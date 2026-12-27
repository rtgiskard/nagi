use crate::{backend::Backend, layout::LayoutState, window::WindowRegistry};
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
    ffi::OsString,
    sync::{Arc, atomic::AtomicBool},
    time::Instant,
};

pub struct Nagi {
    pub display_handle: DisplayHandle,
    pub benchmark: Option<crate::benchmark::metrics::BenchmarkMetrics>,
    pub socket_name: OsString,
    pub start_time: Instant,
    pub loop_signal: LoopSignal,
    pub lifecycle_dirty: Arc<AtomicBool>,
    pub backend: Option<Backend>,
    pub failure: Option<Box<dyn std::error::Error>>,
    pub dmabuf_state: smithay::wayland::dmabuf::DmabufState,
    pub presentation_sequence: u64,
    pub space: Space<Window>,
    pub windows: WindowRegistry,
    pub layout: LayoutState,
    pub popups: PopupManager,
    pub popup_grab: Option<smithay::desktop::PopupGrab<Self>>,
    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub shm_state: ShmState,
    pub data_device_state: DataDeviceState,
    pub seat_state: SeatState<Self>,
    pub seat: Seat<Self>,
    pub consumed_keys: Vec<smithay::backend::input::Keycode>,
}

impl Nagi {
    pub fn new(event_loop: &mut EventLoop<Self>, display: Display<Self>) -> crate::Result<Self> {
        let display_handle = display.handle();
        let lifecycle_dirty = Arc::new(AtomicBool::new(false));
        let socket_name =
            Self::init_wayland_listener(display, event_loop, lifecycle_dirty.clone())?;
        let mut seat_state = SeatState::new();
        let mut seat = seat_state.new_wl_seat(&display_handle, "seat0");
        seat.add_keyboard(Default::default(), 200, 25)?;
        seat.add_pointer();
        PresentationState::new::<Self>(&display_handle, Monotonic::ID as u32);
        OutputManagerState::new_with_xdg_output::<Self>(&display_handle);

        Ok(Self {
            display_handle: display_handle.clone(),
            benchmark: None,
            socket_name,
            start_time: Instant::now(),
            loop_signal: event_loop.get_signal(),
            lifecycle_dirty,
            backend: None,
            failure: None,
            dmabuf_state: smithay::wayland::dmabuf::DmabufState::new(),
            presentation_sequence: 0,
            space: Space::default(),
            windows: WindowRegistry::default(),
            layout: LayoutState::default(),
            popups: PopupManager::default(),
            popup_grab: None,
            compositor_state: CompositorState::new::<Self>(&display_handle),
            xdg_shell_state: XdgShellState::new::<Self>(&display_handle),
            shm_state: ShmState::new::<Self>(&display_handle, vec![]),
            data_device_state: DataDeviceState::new::<Self>(&display_handle),
            seat_state,
            seat,
            consumed_keys: Vec::new(),
        })
    }
}
