//! Drive both ends of the Wayland connection without a desktop or a GPU.

use crate::{config::Config, protocol::ClientState, state::Nagi};
use smithay::{
    backend::renderer::element::{
        Id, RenderElementPresentationState, RenderElementState, RenderElementStates,
    },
    output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
    reexports::{
        calloop::EventLoop,
        rustix::fs::{MemfdFlags, ftruncate, memfd_create},
        wayland_server::Display,
    },
};
use std::{
    collections::HashMap,
    os::{fd::AsFd, unix::net::UnixStream},
    sync::Arc,
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop,
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_data_device, wl_data_device_manager, wl_keyboard,
        wl_region, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_subcompositor, wl_subsurface,
        wl_surface, wl_touch,
    },
};
use wayland_protocols::{
    wp::fractional_scale::v1::client::{
        wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
        wp_fractional_scale_v1::{self as fractional, WpFractionalScaleV1},
    },
    wp::text_input::zv3::client::{
        zwp_text_input_manager_v3::ZwpTextInputManagerV3, zwp_text_input_v3::ZwpTextInputV3,
    },
    xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base::XdgWmBase},
};
use wayland_protocols_misc::{
    zwp_input_method_v2::client::{
        zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2,
        zwp_input_method_manager_v2::ZwpInputMethodManagerV2,
        zwp_input_method_v2::ZwpInputMethodV2, zwp_input_popup_surface_v2::ZwpInputPopupSurfaceV2,
    },
    zwp_virtual_keyboard_v1::client::{
        zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
        zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
    },
};

delegate_noop!(Events: ignore wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(Events: ignore wl_data_device::WlDataDevice);

#[derive(Default)]
pub(crate) struct Events {
    pub(super) globals: HashMap<String, u32>,
    pub(crate) frames: usize,
    pub(crate) toplevels: Vec<wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1>,
    pub(crate) keys: Vec<u32>,
    pub(crate) press_serial: Option<u32>,
    pub(crate) popup_done: bool,
    pub(crate) button_releases: usize,
    pub(super) key_states: Vec<wl_keyboard::KeyState>,
    pub(crate) entered_keys: Option<Vec<u8>>,
    pub(crate) depressed: u32,
    pub(crate) edits: Vec<Edit>,
    pub(crate) im_done: u32,
    pub(crate) grab_modifiers: Option<u32>,
    pub(crate) grab_locked: Option<u32>,
    pub(crate) grab_repeats: Vec<(u32, i32, i32)>,
    pub(super) rectangles: Vec<(i32, i32, i32, i32)>,
    pub(super) grab_keys: Vec<(u32, u32, u32)>,
    pub(crate) surrounding: Option<String>,
    pub(crate) touch: Vec<TouchNotice>,
    pub(super) membership: Vec<(wl_surface::WlSurface, bool)>,
    pub(super) toplevel_states: Vec<u8>,
    pub(super) surface_configures: usize,
    pub(super) configured_width: i32,
    pub(crate) scales: Vec<(wl_surface::WlSurface, u32)>,
}

#[derive(Debug, PartialEq)]
pub(crate) enum TouchNotice {
    Down,
    Motion,
    Up,
    Frame,
    Cancel,
}

macro_rules! ignore {
    ($($ty:ty),* $(,)?) => {$(delegate_noop!(Events: ignore $ty);)*};
}
ignore!(
    wl_compositor::WlCompositor,
    wl_seat::WlSeat,
    wl_shm::WlShm,
    wl_shm_pool::WlShmPool,
    wl_buffer::WlBuffer,
    wl_region::WlRegion,
    wl_subcompositor::WlSubcompositor,
    wl_subsurface::WlSubsurface,
    WpFractionalScaleManagerV1,
    XdgWmBase,
    ZwpTextInputManagerV3,
    ZwpInputMethodManagerV2,
    ZwpVirtualKeyboardManagerV1,
    ZwpVirtualKeyboardV1,
);

use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_v3::Event as Edit;
use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_v2::Event as MethodEvent;

impl Dispatch<ZwpInputPopupSurfaceV2, ()> for Events {
    fn event(
        s: &mut Self,
        _: &ZwpInputPopupSurfaceV2,
        event: wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_popup_surface_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_popup_surface_v2::Event;
        if let Event::TextInputRectangle {
            x,
            y,
            width,
            height,
        } = event
        {
            s.rectangles.push((x, y, width, height));
        }
    }
}

impl Dispatch<ZwpInputMethodKeyboardGrabV2, ()> for Events {
    fn event(
        s: &mut Self,
        grab: &ZwpInputMethodKeyboardGrabV2,
        event: wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_keyboard_grab_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_keyboard_grab_v2::Event;
        match event {
            Event::Key { serial, key, .. } => {
                s.grab_keys.push((grab.id().protocol_id(), key, serial))
            }
            Event::Modifiers {
                mods_depressed,
                mods_locked,
                ..
            } => {
                s.grab_modifiers = Some(mods_depressed);
                s.grab_locked = Some(mods_locked);
            }
            Event::RepeatInfo { rate, delay } => {
                s.grab_repeats.push((grab.id().protocol_id(), rate, delay))
            }
            _ => (),
        }
    }
}

impl Dispatch<ZwpTextInputV3, ()> for Events {
    fn event(
        s: &mut Self,
        _: &ZwpTextInputV3,
        event: Edit,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if !matches!(event, Edit::Enter { .. } | Edit::Leave { .. }) {
            s.edits.push(event);
        }
    }
}

impl Dispatch<ZwpInputMethodV2, ()> for Events {
    fn event(
        s: &mut Self,
        _: &ZwpInputMethodV2,
        event: MethodEvent,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            MethodEvent::Done => s.im_done += 1,
            MethodEvent::SurroundingText { text, .. } => s.surrounding = Some(text),
            _ => (),
        }
    }
}

impl Dispatch<WpFractionalScaleV1, wl_surface::WlSurface> for Events {
    fn event(
        events: &mut Self,
        _: &WpFractionalScaleV1,
        event: fractional::Event,
        surface: &wl_surface::WlSurface,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let fractional::Event::PreferredScale { scale } = event {
            events.scales.push((surface.clone(), scale));
        }
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for Events {
    fn event(
        events: &mut Self,
        surface: &wl_surface::WlSurface,
        event: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_surface::Event::Enter { .. } => events.membership.push((surface.clone(), true)),
            wl_surface::Event::Leave { .. } => events.membership.push((surface.clone(), false)),
            _ => {}
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Events {
    fn event(
        s: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, ..
        } = event
        {
            s.globals.insert(interface, name);
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Events {
    fn event(
        s: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Configure { states, width, .. } = event {
            s.toplevel_states = states;
            s.configured_width = width;
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Events {
    fn event(
        events: &mut Self,
        surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            events.surface_configures += 1;
            surface.ack_configure(serial);
        }
    }
}

impl Dispatch<wl_callback::WlCallback, bool> for Events {
    fn event(
        s: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        frame: &bool,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if *frame {
            s.frames += 1;
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Events {
    fn event(
        s: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Key {
                key, state, serial, ..
            } => {
                let state = state.into_result().unwrap();
                if state == wl_keyboard::KeyState::Pressed {
                    s.press_serial = Some(serial);
                }
                s.keys.push(key);
                s.key_states.push(state);
            }
            wl_keyboard::Event::Enter { keys, .. } => s.entered_keys = Some(keys),
            wl_keyboard::Event::Modifiers { mods_depressed, .. } => s.depressed = mods_depressed,
            _ => (),
        }
    }
}

impl Dispatch<wl_touch::WlTouch, ()> for Events {
    fn event(
        s: &mut Self,
        _: &wl_touch::WlTouch,
        event: wl_touch::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let notice = match event {
            wl_touch::Event::Down { .. } => TouchNotice::Down,
            wl_touch::Event::Motion { .. } => TouchNotice::Motion,
            wl_touch::Event::Up { .. } => TouchNotice::Up,
            wl_touch::Event::Frame => TouchNotice::Frame,
            wl_touch::Event::Cancel => TouchNotice::Cancel,
            _ => return,
        };
        s.touch.push(notice);
    }
}

pub(crate) struct Peer {
    pub(crate) queue: EventQueue<Events>,
    pub(crate) connection: Connection,
    registry: wl_registry::WlRegistry,
    pub(crate) events: Events,
}

impl Peer {
    pub(crate) fn new(socket: UnixStream, server: &mut Server) -> Self {
        let connection = Connection::from_socket(socket).unwrap();
        let queue = connection.new_event_queue();
        let registry = connection.display().get_registry(&queue.handle(), ());
        let mut peer = Self {
            queue,
            connection,
            registry,
            events: Events::default(),
        };
        peer.sync(server);
        peer
    }

    pub(crate) fn sync(&mut self, server: &mut Server) {
        self.connection.display().sync(&self.queue.handle(), false);
        self.connection.flush().unwrap();
        server.display.dispatch_clients(&mut server.nagi).unwrap();
        server.display.flush_clients().unwrap();
        self.queue.prepare_read().unwrap().read().unwrap();
        self.queue.dispatch_pending(&mut self.events).unwrap();
    }

    pub(crate) fn bind<P: Proxy + 'static>(&self) -> P
    where
        Events: Dispatch<P, ()>,
    {
        self.bind_version(1)
    }

    pub(crate) fn bind_version<P: Proxy + 'static>(&self, version: u32) -> P
    where
        Events: Dispatch<P, ()>,
    {
        self.registry.bind(
            self.events.globals[P::interface().name],
            version,
            &self.queue.handle(),
            (),
        )
    }

    pub(crate) fn text_input(&self) -> ZwpTextInputV3 {
        self.bind::<ZwpTextInputManagerV3>()
            .get_text_input(&self.bind(), &self.queue.handle(), ())
    }

    pub(crate) fn input_method(&self) -> (ZwpInputMethodV2, ZwpVirtualKeyboardV1) {
        let q = self.queue.handle();
        let seat = self.bind::<wl_seat::WlSeat>();
        let method = self
            .bind::<ZwpInputMethodManagerV2>()
            .get_input_method(&seat, &q, ());
        (method, self.virtual_keyboard(&seat))
    }

    pub(super) fn virtual_keyboard(&self, seat: &wl_seat::WlSeat) -> ZwpVirtualKeyboardV1 {
        let keyboard = self
            .bind::<ZwpVirtualKeyboardManagerV1>()
            .create_virtual_keyboard(seat, &self.queue.handle(), ());
        let fd = memfd_create("seat-keymap", MemfdFlags::CLOEXEC).unwrap();
        keyboard.keymap(0, fd.as_fd(), 0);
        keyboard
    }

    pub(crate) fn track_scale(&self, surface: &wl_surface::WlSurface) {
        self.bind::<WpFractionalScaleManagerV1>()
            .get_fractional_scale(surface, &self.queue.handle(), surface.clone());
    }

    pub(crate) fn buffer(&self) -> wl_buffer::WlBuffer {
        let q = self.queue.handle();
        let file = memfd_create("ime", MemfdFlags::CLOEXEC).unwrap();
        ftruncate(&file, 128 * 64 * 4).unwrap();
        let pool = self
            .bind::<wl_shm::WlShm>()
            .create_pool(file.as_fd(), 128 * 64 * 4, &q, ());
        let buffer = pool.create_buffer(0, 128, 64, 512, wl_shm::Format::Argb8888, &q, ());
        pool.destroy();
        buffer
    }

    pub(crate) fn editor(&mut self, server: &mut Server) -> wl_surface::WlSurface {
        let q = self.queue.handle();
        let root = self
            .bind::<wl_compositor::WlCompositor>()
            .create_surface(&q, ());
        let xdg = self.bind::<XdgWmBase>().get_xdg_surface(&root, &q, ());
        xdg.get_toplevel(&q, ());
        root.commit();
        self.sync(server);
        root.attach(Some(&self.buffer()), 0, 0);
        root.commit();
        self.sync(server);
        root
    }
}

pub(crate) struct Server {
    pub(crate) nagi: Nagi,
    pub(crate) display: Display<Nagi>,
    pub(super) events: EventLoop<'static, Nagi>,
    pub(crate) output: Output,
}

pub(crate) fn presented(
    surface: &wayland_server::protocol::wl_surface::WlSurface,
) -> RenderElementStates {
    let mut states = RenderElementStates::default();
    states.states.insert(
        Id::from_wayland_resource(surface),
        RenderElementState {
            visible_area: 160 * 80,
            presentation_state: RenderElementPresentationState::Rendering { reason: None },
            needs_capture: false,
        },
    );
    states
}

impl Server {
    pub(crate) fn new() -> (Self, Peer, Peer) {
        let display = Display::new().unwrap();
        let events = EventLoop::try_new().unwrap();
        let mut config = Config::default();
        config.startup.input_method = Some(vec!["fcitx5".into()]);
        let mut nagi =
            Nagi::with_display(&events, display.handle(), Default::default(), &mut config).unwrap();
        let output = Output::new(
            "nested".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
                serial_number: String::new(),
            },
        );
        output.change_current_state(
            Some(Mode {
                size: (1000, 750).into(),
                refresh: 60_000,
            }),
            None,
            Some(Scale::Fractional(1.25)),
            None,
        );
        nagi.scene.set_output(&output);
        let (server, socket) = UnixStream::pair().unwrap();
        display
            .handle()
            .insert_client(server, Arc::new(ClientState::default()))
            .unwrap();
        let (private, _) = nagi.input_method_socket().unwrap();
        let mut server = Self {
            nagi,
            display,
            events,
            output,
        };
        let app = Peer::new(socket, &mut server);
        let ime = Peer::new(private, &mut server);
        (server, app, ime)
    }

    pub(crate) fn settle_motion(&mut self) {
        self.nagi
            .advance_animations(Instant::now() + Duration::from_secs(1));
    }

    pub(crate) fn dispatch_tick(&mut self) {
        self.events
            .dispatch(Duration::from_secs(1), &mut self.nagi)
            .unwrap();
    }

    pub(crate) fn dispatch_zero(&mut self) {
        self.events
            .dispatch(Duration::ZERO, &mut self.nagi)
            .unwrap();
    }
}
