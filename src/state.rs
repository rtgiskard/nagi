use crate::{backend::Backend, input::PointerState, scene::Scene};
use smithay::{
    desktop::{PopupGrab, PopupManager},
    input::{Seat, SeatState},
    reexports::{
        calloop::{EventLoop, LoopHandle, LoopSignal},
        wayland_protocols::xdg::shell::server::xdg_toplevel::WmCapabilities,
        wayland_server::{Display, DisplayHandle, protocol::wl_surface::WlSurface},
    },
    utils::{ClockSource, Monotonic},
    wayland::{
        compositor::CompositorState, output::OutputManagerState, presentation::PresentationState,
        selection::data_device::DataDeviceState, shell::xdg::XdgShellState, shm::ShmState,
        xdg_activation::XdgActivationState,
    },
};
use std::{ffi::OsString, time::Instant};

pub struct Nagi {
    pub display_handle: DisplayHandle,
    #[cfg(feature = "benchmark")]
    pub benchmark: Option<crate::benchmark::metrics::BenchmarkMetrics>,
    pub socket_name: OsString,
    #[cfg(feature = "xwayland")]
    pub(crate) xwayland: Option<crate::session::xwayland::Satellite>,
    pub start_time: Instant,
    pub loop_signal: LoopSignal,
    pub(crate) stopping: bool,
    pub(crate) input_method: Option<Box<crate::session::InputMethod>>,
    pub events: LoopHandle<'static, Self>,
    pub(crate) nagi_shell: crate::protocol::nagi_shell::Shell,
    pub(crate) output_management: crate::protocol::output_management::OutputManagement,
    pub frame_clock: crate::backend::FrameClock,
    pub(crate) output_frame_clocks:
        std::collections::HashMap<smithay::output::Output, crate::backend::FrameClock>,
    pub backend: Option<Backend>,
    pub failure: Option<Box<dyn std::error::Error>>,
    pub dmabuf_state: smithay::wayland::dmabuf::DmabufState,
    pub(crate) drm_syncobj_state: Option<smithay::wayland::drm_syncobj::DrmSyncobjState>,
    pub(crate) drm_syncobj_sources:
        std::collections::HashMap<u32, Vec<(u64, smithay::reexports::calloop::RegistrationToken)>>,
    pub(crate) next_drm_syncobj_source: u64,
    pub(crate) screencopy: crate::protocol::screencopy::Screencopy,
    pub(crate) capture: crate::protocol::capture::Capture,
    pub(crate) session_lock_state: smithay::wayland::session_lock::SessionLockManagerState,
    pub(crate) session_lock: crate::protocol::session_lock::SessionLock,
    pub(crate) idle: crate::protocol::idle::Idle,
    pub scene: Scene,
    pub pointer_state: PointerState,
    pub(crate) client_input: crate::protocol::pointer::ClientInput,
    pub popups: PopupManager,
    pub popup_grab: Option<PopupGrab<Self>>,
    pub(crate) input_trigger: Option<crate::input::InputTrigger>,
    pub(crate) keyboard_root: Option<crate::scene::Target>,
    pub(crate) selected_layer: Option<WlSurface>,
    pub(crate) deferred_focus: Option<crate::protocol::DeferredFocus>,
    pub(crate) layer_shell: smithay::wayland::shell::wlr_layer::WlrLayerShellState,
    pub(crate) drag: Option<crate::protocol::SeatDrag>,
    pub(crate) contacts: crate::input::Contacts,
    pub(crate) completed_touches: Vec<smithay::reexports::wayland_server::Client>,
    pub(crate) touch_drag_dirty: bool,
    pub compositor_state: CompositorState,
    pub fractional_surfaces: std::collections::HashSet<WlSurface>,
    pub xdg_shell_state: XdgShellState,
    pub(crate) _xdg_decoration:
        Option<smithay::wayland::shell::xdg::decoration::XdgDecorationState>,
    pub(crate) activation: XdgActivationState,
    pub shm_state: ShmState,
    pub data_device_state: DataDeviceState,
    pub(crate) selections: crate::protocol::Selections,
    pub seat_state: SeatState<Self>,
    pub seat: Seat<Self>,
    pub consumed_keys: Vec<smithay::backend::input::Keycode>,
    pub(crate) key_repeat: Option<crate::input::KeyRepeat>,
    pub(crate) ime_keys: Option<crate::input::ImeKeys>,
    pub(crate) environment: crate::session::Environment,
    pub(crate) desktop_session: crate::session::DesktopSession,
    pub keybinds: crate::input::Keybinds,
    pub cursor_config: crate::config::CursorConfig,
}

impl Nagi {
    pub(crate) fn desktop_changed(&mut self) {
        self.nagi_shell.changed();
    }

    pub fn new(
        event_loop: &mut EventLoop<'static, Self>,
        display: Display<Self>,
        config: &mut crate::config::Config,
    ) -> crate::Result<Self> {
        let display_handle = display.handle();
        let socket_name = Self::init_wayland_listener(display, event_loop)?;
        Self::with_display(event_loop, display_handle, socket_name, config)
    }

    pub(crate) fn with_display(
        event_loop: &EventLoop<'static, Self>,
        display_handle: DisplayHandle,
        socket_name: OsString,
        config: &mut crate::config::Config,
    ) -> crate::Result<Self> {
        let mut seat_state = SeatState::new();
        let mut seat = seat_state.new_wl_seat(&display_handle, "seat0");
        let keyboard = &config.input.keyboard;
        seat.add_keyboard(
            keyboard.xkb_config(),
            keyboard.repeat_delay.into(),
            keyboard.repeat_rate.into(),
        )?;
        seat.add_pointer();
        crate::protocol::cursor::register(&display_handle);
        crate::protocol::nagi_shell::register::<Self>(&display_handle);
        let has_input_method = config.startup.input_method.is_some();
        if has_input_method {
            Self::register_input_method(&display_handle);
        }
        PresentationState::new::<Self>(&display_handle, Monotonic::ID as u32);
        OutputManagerState::new_with_xdg_output::<Self>(&display_handle);
        crate::protocol::screencopy::Screencopy::register(&display_handle);
        let capture = crate::protocol::capture::Capture::new(&display_handle);
        let session_lock_state = smithay::wayland::session_lock::SessionLockManagerState::new::<
            Self,
            _,
        >(&display_handle, |_| true);
        let idle = crate::protocol::idle::Idle::new(&display_handle, event_loop.handle());
        smithay::wayland::viewporter::ViewporterState::new::<Self>(&display_handle);
        smithay::wayland::fractional_scale::FractionalScaleManagerState::new::<Self>(
            &display_handle,
        );

        Ok(Self {
            display_handle: display_handle.clone(),
            #[cfg(feature = "benchmark")]
            benchmark: None,
            socket_name,
            #[cfg(feature = "xwayland")]
            xwayland: None,
            start_time: Instant::now(),
            loop_signal: event_loop.get_signal(),
            stopping: false,
            input_method: None,
            events: event_loop.handle(),
            nagi_shell: Default::default(),
            output_management: Default::default(),
            frame_clock: Default::default(),
            output_frame_clocks: Default::default(),
            backend: None,
            failure: None,
            dmabuf_state: smithay::wayland::dmabuf::DmabufState::new(),
            drm_syncobj_state: None,
            drm_syncobj_sources: std::collections::HashMap::new(),
            next_drm_syncobj_source: 0,
            screencopy: Default::default(),
            capture,
            session_lock_state,
            session_lock: Default::default(),
            idle,
            scene: {
                let mut scene = Scene::default();
                scene.overview.options = config.overview;
                scene.layer_rules = std::mem::take(&mut config.layers);
                scene
            },
            pointer_state: PointerState::default(),
            client_input: crate::protocol::pointer::ClientInput::new(&display_handle),
            popups: PopupManager::default(),
            popup_grab: None,
            input_trigger: None,
            keyboard_root: None,
            selected_layer: None,
            deferred_focus: None,
            layer_shell: smithay::wayland::shell::wlr_layer::WlrLayerShellState::new::<Self>(
                &display_handle,
            ),
            drag: None,
            contacts: Default::default(),
            completed_touches: Vec::new(),
            touch_drag_dirty: false,
            compositor_state: CompositorState::new::<Self>(&display_handle),
            fractional_surfaces: Default::default(),
            xdg_shell_state: XdgShellState::new_with_capabilities::<Self>(
                &display_handle,
                [WmCapabilities::Maximize, WmCapabilities::Fullscreen],
            ),
            _xdg_decoration: config.windows.prefer_no_csd.then(|| {
                smithay::wayland::shell::xdg::decoration::XdgDecorationState::new::<Self>(
                    &display_handle,
                )
            }),
            activation: XdgActivationState::new::<Self>(&display_handle),
            shm_state: ShmState::new::<Self>(&display_handle, vec![]),
            data_device_state: DataDeviceState::new::<Self>(&display_handle),
            selections: crate::protocol::Selections::new(&display_handle),
            seat_state,
            seat,
            consumed_keys: Vec::new(),
            key_repeat: None,
            ime_keys: has_input_method.then(Default::default),
            environment: std::mem::take(&mut config.environment).into(),
            desktop_session: crate::session::DesktopSession::AdHoc,
            keybinds: std::mem::take(&mut config.keybinds).with_navigation(),
            cursor_config: std::mem::take(&mut config.cursor),
        })
    }
}
