//! Drive both ends of the Wayland connection without a desktop or a GPU.
mod candidate;
mod transactions;

use crate::{config::Config, protocol::ClientState, state::Nagi};
use smithay::{
    backend::{
        input::InputTime,
        renderer::element::{
            Id, RenderElementPresentationState, RenderElementState, RenderElementStates,
        },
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
    globals: HashMap<String, u32>,
    pub(crate) frames: usize,
    pub(crate) toplevels: Vec<wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1>,
    pub(crate) keys: Vec<u32>,
    pub(crate) press_serial: Option<u32>,
    pub(crate) popup_done: bool,
    pub(crate) button_releases: usize,
    key_states: Vec<wl_keyboard::KeyState>,
    pub(crate) entered_keys: Option<Vec<u8>>,
    pub(crate) depressed: u32,
    pub(crate) edits: Vec<Edit>,
    pub(crate) im_done: u32,
    pub(crate) grab_modifiers: Option<u32>,
    grab_keys: Vec<(u32, u32, u32)>,
    pub(crate) surrounding: Option<String>,
    pub(crate) touch: Vec<TouchNotice>,
    membership: Vec<(wl_surface::WlSurface, bool)>,
    toplevel_states: Vec<u8>,
    surface_configures: usize,
    configured_width: i32,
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
    ZwpInputPopupSurfaceV2,
    ZwpVirtualKeyboardManagerV1,
    ZwpVirtualKeyboardV1,
);

use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_v3::Event as Edit;
use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_v2::Event as MethodEvent;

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
            Event::Modifiers { mods_depressed, .. } => s.grab_modifiers = Some(mods_depressed),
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

    fn virtual_keyboard(&self, seat: &wl_seat::WlSeat) -> ZwpVirtualKeyboardV1 {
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
    events: EventLoop<'static, Nagi>,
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
        let private = nagi.input_method_socket().unwrap();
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

    // Only the renderer result is supplied here. The compositor still owns
    // assigning the primary output, pacing and delivering the wire callback.
    fn draw_popup(&mut self) {
        self.nagi.scene.sync_outputs();
        let (root, _) = self.nagi.scene.input_popup_tree().unwrap();
        let states = presented(root);
        self.nagi
            .finish_frame(Instant::now(), &self.output, &states, None);
        assert!(self.nagi.scanout_settled(&self.output));
    }
}

#[test]
fn opening_modes_follow_the_rule_at_map_even_after_initial_configure() {
    use xdg_toplevel::State::{Fullscreen, Maximized};
    let (mut server, mut app, _) = Server::new();
    server.nagi.scene.windows.rules = crate::config::Config::for_test(
        r#"windows {
            rule { match app-id=wide; open { maximized #true; } }
            rule { match app-id=movie; open { fullscreen #true; } }
        }"#,
    )
    .windows;
    let q = app.queue.handle();
    let compositor = app.bind::<wl_compositor::WlCompositor>();
    let wm = app.bind::<XdgWmBase>();
    let modes = |events: &Events| {
        let has = |mode: xdg_toplevel::State| {
            events
                .toplevel_states
                .as_chunks::<4>()
                .0
                .contains(&(mode as u32).to_ne_bytes())
        };
        (has(Maximized), has(Fullscreen))
    };
    for (initial, mapped, before, after) in [
        ("plain", "wide", (false, false), (true, false)),
        ("wide", "movie", (true, false), (false, true)),
        ("movie", "plain", (false, true), (false, false)),
    ] {
        let root = compositor.create_surface(&q, ());
        let xdg = wm.get_xdg_surface(&root, &q, ());
        let top = xdg.get_toplevel(&q, ());
        top.set_app_id(initial.into());
        root.commit();
        app.sync(&mut server);
        assert_eq!(modes(&app.events), before);
        top.set_app_id(mapped.into());
        root.attach(Some(&app.buffer()), 0, 0);
        root.commit();
        app.sync(&mut server);
        assert_eq!(modes(&app.events), after);
        let scene = &server.nagi.scene;
        let id = scene.layout.focused_window().unwrap();
        assert_eq!(scene.windows.fullscreen(id), after.1);
        assert_eq!(scene.windows.covers_output(id), after.0 || after.1);
        top.destroy();
        xdg.destroy();
        root.destroy();
        app.sync(&mut server);
    }
}

#[test]
fn swiping_overview_keeps_a_background_windows_frame_clock_running() {
    let (mut server, mut app, _) = Server::new();
    let root = app.editor(&mut server);
    let surface = server.nagi.keyboard_root_surface().unwrap();
    let other = Output::new("second".into(), server.output.physical_properties());
    other.change_current_state(
        server.output.current_mode(),
        None,
        None,
        Some((800, 0).into()),
    );
    server.nagi.attach_secondary_output(&other);
    assert!(server.nagi.execute_action(
        crate::action::Action::parse("focus-output", Some("right"), None, None).unwrap()
    ));
    assert!(server.nagi.overview_swipe_begin());
    server.nagi.scene.sync_outputs();
    for output in [&server.output, &other] {
        server
            .nagi
            .scene
            .render_candidates_for(output)
            .for_each(drop);
        server
            .nagi
            .finish_frame(Instant::now(), output, &presented(&surface), None);
    }
    server.nagi.overview_swipe_update(120., 0);
    assert!(!server.nagi.scanout_settled(&other));
    root.frame(&app.queue.handle(), true);
    root.commit();
    app.sync(&mut server);
    server.dispatch_tick();
    app.sync(&mut server);
    assert_eq!(app.events.frames, 1);
}

#[test]
fn pending_overview_and_video_commit_leave_a_third_output_idle() {
    let (mut server, mut app, _) = Server::new();
    let video = app.editor(&mut server);
    let add = |name: &str, x| {
        let output = Output::new(name.into(), server.output.physical_properties());
        output.change_current_state(
            server.output.current_mode(),
            None,
            None,
            Some((x, 0).into()),
        );
        output
    };
    let active = add("active", 800);
    let idle = add("idle", 1600);
    server.nagi.attach_secondary_output(&active);
    server.nagi.attach_secondary_output(&idle);
    assert!(server.nagi.execute_action(
        crate::action::Action::parse("focus-output", Some("active"), None, None).unwrap()
    ));
    assert!(server.nagi.overview_swipe_begin());
    server.nagi.scene.sync_outputs();
    for output in [&server.output, &active, &idle] {
        server
            .nagi
            .scene
            .render_candidates_for(output)
            .for_each(drop);
        server
            .nagi
            .finish_frame(Instant::now(), output, &Default::default(), None);
    }
    server.nagi.overview_swipe_update(120., 0);
    assert!(server.nagi.scanout_settled(&server.output));
    video.attach(Some(&app.buffer()), 0, 0);
    video.damage(0, 0, 128, 64);
    video.commit();
    app.sync(&mut server);
    assert!(!server.nagi.scanout_settled(&server.output));
    assert!(!server.nagi.scanout_settled(&active));
    assert!(server.nagi.scanout_settled(&idle));
}

fn action(server: &mut Server, name: &str, arg: &str) {
    let action = crate::action::Action::parse(name, Some(arg), None, None).unwrap();
    assert!(server.nagi.execute_action(action), "{name} {arg}");
}

#[test]
fn workspace_slide_keeps_departing_pixels_but_not_click_targets() {
    let (mut server, mut app, _) = Server::new();
    let root = app.editor(&mut server);
    let scene = &mut server.nagi.scene;
    scene.layout.options.animation_curve = crate::config::layout::AnimationCurve::Linear;
    scene.layout.options.animation_duration_ms = 1000;
    let first = scene
        .render_candidates_for(&server.output)
        .next()
        .unwrap()
        .bounds;
    let point = (first.loc + smithay::utils::Point::from((10, 10)))
        .to_f64()
        .to_logical(1.25);
    assert!(scene.hit(point).is_some());
    action(&mut server, "focus-workspace", "down");
    let scene = &mut server.nagi.scene;
    assert!(scene.hit(point).is_none());
    assert!(scene.render_candidates_for(&server.output).next().is_some());
    assert!(scene.hit(point).is_none());
    action(&mut server, "focus-workspace", "up");
    assert!(server.nagi.scene.hit(point).is_some());
    action(&mut server, "focus-workspace", "down");
    root.attach(None, 0, 0);
    root.commit();
    app.sync(&mut server);
    assert!(
        server
            .nagi
            .scene
            .render_candidates_for(&server.output)
            .next()
            .is_none()
    );
}

#[test]
fn destroying_the_focused_role_does_not_configure_its_surviving_xdg_surface() {
    for neighbor in [false, true] {
        let (mut server, mut app, mut other) = Server::new();
        if neighbor {
            other.editor(&mut server);
        }
        let previous = server.nagi.focused_window();
        let q = app.queue.handle();
        let root = app
            .bind::<wl_compositor::WlCompositor>()
            .create_surface(&q, ());
        let xdg = app.bind::<XdgWmBase>().get_xdg_surface(&root, &q, ());
        let top = xdg.get_toplevel(&q, ());
        for remap in [false, true] {
            if remap {
                root.attach(None, 0, 0);
                root.commit();
                app.sync(&mut server);
                assert_eq!(server.nagi.focused_window(), previous);
            }
            root.commit();
            app.sync(&mut server);
            root.attach(Some(&app.buffer()), 0, 0);
            root.commit();
            app.sync(&mut server);
            assert_ne!(server.nagi.focused_window(), previous);
        }
        let before = app.events.surface_configures;
        top.destroy();
        app.sync(&mut server);
        assert_eq!(server.nagi.focused_window(), previous);
        assert_eq!(app.events.surface_configures, before);
        xdg.destroy();
        app.sync(&mut server);
    }
}

#[test]
fn parked_unmap_retires_a_press_without_repainting() {
    use smithay::{backend::input::ButtonState, utils::Point};
    let (mut server, mut app, _) = Server::new();
    let root = app.editor(&mut server);
    let state = &mut server.nagi;
    let origin = state
        .scene
        .render_candidates_for(&server.output)
        .next()
        .unwrap()
        .origin;
    let point = origin.to_f64().to_logical(state.scene.scale()) + Point::from((16., 16.));
    let pointer = state.seat.get_pointer().unwrap();
    state.pointer_absolute(InputTime::now(), point);
    state.pointer_button(0x110, ButtonState::Pressed, InputTime::now());
    action(&mut server, "focus-workspace", "down");
    server.settle_motion();
    let state = &mut server.nagi;
    state.pointer_absolute(InputTime::now(), point + Point::from((1., 0.)));
    assert!(pointer.current_focus().is_some());
    state
        .scene
        .render_candidates_for(&server.output)
        .for_each(drop);
    state.finish_frame(Instant::now(), &server.output, &Default::default(), None);
    root.attach(None, 0, 0);
    root.commit();
    app.sync(&mut server);
    let state = &mut server.nagi;
    state.pointer_absolute(InputTime::now(), point + Point::from((2., 0.)));
    assert!(pointer.current_focus().is_none());
    assert!(state.scanout_settled(&server.output));
    state.pointer_button(0x110, ButtonState::Released, InputTime::now());
}

#[test]
fn parked_dialog_only_redraws_the_overview_and_preserves_other_strips() {
    let (mut server, mut app, mut other) = Server::new();
    let q = app.queue.handle();
    let compositor = app.bind::<wl_compositor::WlCompositor>();
    let shell = app.bind::<XdgWmBase>();
    let parent = compositor.create_surface(&q, ());
    let role = shell.get_xdg_surface(&parent, &q, ());
    let top = role.get_toplevel(&q, ());
    parent.commit();
    app.sync(&mut server);
    parent.attach(Some(&app.buffer()), 0, 0);
    parent.commit();
    app.sync(&mut server);
    action(&mut server, "focus-workspace", "down");
    for _ in 0..4 {
        other.editor(&mut server);
    }
    let ws = server.nagi.scene.layout.active_workspace_id();
    let settle = |server: &mut Server| {
        server.settle_motion();
        server.nagi.scene.sync_outputs();
        server
            .nagi
            .scene
            .render_candidates_for(&server.output)
            .for_each(drop);
        server
            .nagi
            .finish_frame(Instant::now(), &server.output, &Default::default(), None);
    };
    for overview in [false, true] {
        if overview {
            server.nagi.scene.layout.options.animation_duration_ms = 0;
            action(&mut server, "set-overview", "on");
            assert!(server.nagi.scene.pan_overview(ws, -100.));
        }
        settle(&mut server);
        let pan = server.nagi.scene.overview.pan.get(&ws).copied();
        let dialog = compositor.create_surface(&q, ());
        let role = shell.get_xdg_surface(&dialog, &q, ());
        let child = role.get_toplevel(&q, ());
        child.set_parent(Some(&top));
        dialog.commit();
        app.sync(&mut server);
        dialog.attach(Some(&app.buffer()), 0, 0);
        dialog.commit();
        app.sync(&mut server);
        assert_eq!(server.nagi.scanout_settled(&server.output), !overview);
        settle(&mut server);
        child.destroy();
        app.sync(&mut server);
        assert_eq!(server.nagi.scanout_settled(&server.output), !overview);
        assert_eq!(server.nagi.scene.overview.pan.get(&ws).copied(), pan);
    }
}

#[test]
fn destroying_a_background_role_only_redraws_a_displayed_workspace() {
    for hidden in [false, true] {
        let (mut server, mut app, mut other) = Server::new();
        let q = app.queue.handle();
        let root = app
            .bind::<wl_compositor::WlCompositor>()
            .create_surface(&q, ());
        let xdg = app.bind::<XdgWmBase>().get_xdg_surface(&root, &q, ());
        let top = xdg.get_toplevel(&q, ());
        root.commit();
        app.sync(&mut server);
        root.attach(Some(&app.buffer()), 0, 0);
        root.commit();
        app.sync(&mut server);
        if hidden {
            action(&mut server, "focus-workspace", "down");
        }
        let output = Output::new("other".into(), server.output.physical_properties());
        output.change_current_state(server.output.current_mode(), None, None, None);
        server.nagi.attach_secondary_output(&output);
        action(&mut server, "focus-output", "other");
        other.editor(&mut server);
        let focused = server.nagi.focused_window().unwrap();
        server.nagi.scene.sync_outputs();
        for o in [&server.output, &output] {
            server.nagi.scene.render_candidates_for(o).for_each(drop);
            server
                .nagi
                .finish_frame(Instant::now(), o, &Default::default(), None);
        }
        app.sync(&mut server);
        top.destroy();
        app.sync(&mut server);
        assert_eq!(server.nagi.focused_window(), Some(focused));
        assert!(server.nagi.scanout_settled(&output));
        assert_eq!(server.nagi.scanout_settled(&server.output), hidden);
    }
}

#[test]
fn floating_tree_reenters_after_fixed_geometry_outlives_a_child() {
    use smithay::reexports::wayland_server::Resource;
    let (mut server, mut app, _) = Server::new();
    server
        .output
        .create_global::<Nagi>(&server.display.handle());
    app.sync(&mut server);
    let _output = app.bind::<wayland_client::protocol::wl_output::WlOutput>();
    let q = app.queue.handle();
    let compositor = app.bind::<wl_compositor::WlCompositor>();
    let root = compositor.create_surface(&q, ());
    let xdg = app.bind::<XdgWmBase>().get_xdg_surface(&root, &q, ());
    let _top = xdg.get_toplevel(&q, ());
    root.commit();
    app.sync(&mut server);
    let child = compositor.create_surface(&q, ());
    let sub = app
        .bind::<wl_subcompositor::WlSubcompositor>()
        .get_subsurface(&child, &root, &q, ());
    sub.set_position(2000, 0);
    let buffer = app.buffer();
    child.attach(Some(&buffer), 0, 0);
    child.commit();
    xdg.set_window_geometry(2000, 0, 128, 64);
    root.attach(Some(&app.buffer()), 0, 0);
    root.commit();
    app.sync(&mut server);
    action(&mut server, "set-floating", "on");
    server.settle_motion();
    let output = server.output.clone();
    for background in [false, true] {
        if background {
            let other = Output::new("other".into(), output.physical_properties());
            other.change_current_state(output.current_mode(), None, None, None);
            server.nagi.attach_secondary_output(&other);
            action(&mut server, "focus-output", "other");
        }
        server.nagi.scene.sync_outputs();
        assert_eq!(server.nagi.scene.render_candidates_for(&output).count(), 1);
        child.attach(None, 0, 0);
        child.commit();
        root.commit();
        app.sync(&mut server);
        server.nagi.scene.sync_outputs();
        assert_eq!(server.nagi.scene.render_candidates_for(&output).count(), 0);
        server
            .nagi
            .finish_frame(Instant::now(), &output, &Default::default(), None);
        app.sync(&mut server);
        app.events.membership.clear();
        child.attach(Some(&buffer), 0, 0);
        child.commit();
        root.commit();
        app.sync(&mut server);
        assert!(!server.nagi.scanout_settled(&output));
        server.nagi.scene.sync_outputs();
        app.sync(&mut server);
        assert!(app.events.membership.contains(&(child.clone(), true)));
        assert_eq!(server.nagi.scene.render_candidates_for(&output).count(), 1);
        if !background {
            let id = server.nagi.focused_window().unwrap();
            let scene = &server.nagi.scene;
            let anchor = scene.layout.geometry(id).unwrap().loc;
            let hit = scene
                .hit(anchor + smithay::utils::Point::from((64., 32.)))
                .unwrap();
            assert_eq!(hit.surface.id().protocol_id(), child.id().protocol_id());
        }
    }
}

#[test]
fn hidden_geometry_and_parented_dialog_use_their_own_stack_during_overview() {
    let (mut server, mut app, _) = Server::new();
    let q = app.queue.handle();
    let compositor = app.bind::<wl_compositor::WlCompositor>();
    let shell = app.bind::<XdgWmBase>();
    let root = compositor.create_surface(&q, ());
    let xdg = shell.get_xdg_surface(&root, &q, ());
    let top = xdg.get_toplevel(&q, ());
    root.commit();
    app.sync(&mut server);
    root.attach(Some(&app.buffer()), 0, 0);
    root.commit();
    app.sync(&mut server);
    let parent = server.nagi.focused_window().unwrap();
    action(&mut server, "focus-workspace", "down");
    let other = Output::new("other".into(), server.output.physical_properties());
    other.change_current_state(server.output.current_mode(), None, None, None);
    server.nagi.attach_secondary_output(&other);
    action(&mut server, "focus-output", "other");
    server.nagi.scene.layout.options.animation_duration_ms = 0;
    server.nagi.scene.sync_outputs();
    for output in [&server.output, &other] {
        server
            .nagi
            .scene
            .render_candidates_for(output)
            .for_each(drop);
        server
            .nagi
            .finish_frame(Instant::now(), output, &Default::default(), None);
    }
    action(&mut server, "set-overview", "on");
    let epoch = server.nagi.scene.geometry_epoch();
    xdg.set_window_geometry(4, 4, 120, 56);
    root.commit();
    app.sync(&mut server);
    assert!(server.nagi.scanout_settled(&server.output));
    assert_eq!(server.nagi.scene.geometry_epoch(), epoch);
    server
        .nagi
        .scene
        .render_candidates_for(&other)
        .for_each(drop);
    server
        .nagi
        .finish_frame(Instant::now(), &other, &Default::default(), None);
    let dialog = compositor.create_surface(&q, ());
    let role = shell.get_xdg_surface(&dialog, &q, ());
    let child = role.get_toplevel(&q, ());
    child.set_parent(Some(&top));
    dialog.commit();
    app.sync(&mut server);
    dialog.attach(Some(&app.buffer()), 0, 0);
    dialog.commit();
    app.sync(&mut server);
    assert!(server.nagi.scanout_settled(&other));
    assert!(server.nagi.scene.overview.open());
    assert_eq!(server.nagi.scene.output(), Some(&other));
    assert!(server.nagi.scanout_settled(&server.output));
    let epoch = server.nagi.scene.geometry_epoch();
    let sub = compositor.create_surface(&q, ());
    let _role = app
        .bind::<wl_subcompositor::WlSubcompositor>()
        .get_subsurface(&sub, &dialog, &q, ());
    sub.attach(Some(&app.buffer()), 0, 0);
    sub.commit();
    dialog.commit();
    app.sync(&mut server);
    assert_eq!(server.nagi.scene.geometry_epoch(), epoch);
    dialog.attach(None, 0, 0);
    dialog.commit();
    app.sync(&mut server);
    assert!(server.nagi.scanout_settled(&server.output));
    child.set_parent(Some(&top));
    dialog.commit();
    app.sync(&mut server);
    dialog.attach(Some(&app.buffer()), 0, 0);
    dialog.commit();
    app.sync(&mut server);
    assert!(server.nagi.focus_window_by_id(parent));
    assert_eq!(
        server
            .nagi
            .scene
            .render_candidates_for(&server.output)
            .count(),
        2
    );
}

#[test]
fn reactivating_a_tab_supersedes_a_resize_acked_without_a_commit() {
    let (mut server, mut app, mut other) = Server::new();
    let root = app.editor(&mut server);
    let id = server.nagi.focused_window().unwrap();
    other.editor(&mut server);
    action(&mut server, "consume-or-expel", "left");
    action(&mut server, "set-column-display", "tabbed");
    app.sync(&mut server);
    root.commit();
    app.sync(&mut server);
    root.frame(&app.queue.handle(), true);
    root.commit();
    app.sync(&mut server);
    action(&mut server, "set-column-width", "400");
    app.sync(&mut server);
    assert_eq!(app.events.configured_width, 400);
    // Flush the ack, but like a frame-paced terminal, don't commit it yet.
    app.sync(&mut server);
    action(&mut server, "set-column-width", "660");
    app.sync(&mut server);
    assert_eq!(app.events.configured_width, 400);
    assert!(server.nagi.focus_window_by_id(id));
    app.sync(&mut server);
    assert_eq!(app.events.configured_width, 660);
    assert_eq!(app.events.frames, 0);
    action(&mut server, "set-column-width", "520");
    app.sync(&mut server);
    assert_eq!(app.events.configured_width, 520);
}

#[test]
fn hidden_tab_ack_releases_the_latest_size_but_callbacks_wait_for_visibility() {
    let (mut server, mut app, mut other) = Server::new();
    server.nagi.scene.layout.options.animation_duration_ms = 0;
    let root = app.editor(&mut server);
    let id = server.nagi.focused_window().unwrap();
    let surface = server.nagi.keyboard_root_surface().unwrap();
    other.editor(&mut server);
    action(&mut server, "consume-or-expel", "left");
    action(&mut server, "set-column-display", "tabbed");
    action(&mut server, "set-column-width", "321");
    action(&mut server, "set-column-width", "456");
    server.nagi.scene.sync_outputs();
    let visible = server.nagi.keyboard_root_surface().unwrap();
    server
        .nagi
        .scene
        .render_candidates_for(&server.output)
        .for_each(drop);
    server
        .nagi
        .finish_frame(Instant::now(), &server.output, &presented(&visible), None);
    app.sync(&mut server);
    assert_ne!(app.events.configured_width, 456);
    root.frame(&app.queue.handle(), true);
    root.commit();
    app.sync(&mut server);
    assert_eq!(app.events.configured_width, 456);
    assert!(server.nagi.scanout_settled(&server.output));
    action(&mut server, "focus-workspace", "down");
    server.nagi.scene.sync_outputs();
    assert_eq!(
        server
            .nagi
            .scene
            .render_candidates_for(&server.output)
            .count(),
        0
    );
    server
        .nagi
        .finish_frame(Instant::now(), &server.output, &Default::default(), None);
    root.commit();
    app.sync(&mut server);
    assert_eq!(app.events.frames, 0);
    assert!(server.nagi.scanout_settled(&server.output));
    assert!(server.nagi.focus_window_by_id(id));
    server.nagi.scene.sync_outputs();
    server
        .nagi
        .scene
        .render_candidates_for(&server.output)
        .for_each(drop);
    server
        .nagi
        .finish_frame(Instant::now(), &server.output, &presented(&surface), None);
    server.dispatch_tick();
    app.sync(&mut server);
    assert_eq!(app.events.frames, 1);
}

#[test]
fn redrawing_another_output_does_not_block_a_static_windows_callback() {
    let (mut server, mut app, _) = Server::new();
    let other = Output::new("second".into(), server.output.physical_properties());
    other.change_current_state(server.output.current_mode(), None, None, None);
    server.nagi.attach_secondary_output(&other);
    let root = app.editor(&mut server);
    server.settle_motion();
    server.nagi.scene.sync_outputs();
    let surface = server
        .nagi
        .seat
        .get_keyboard()
        .unwrap()
        .current_focus()
        .unwrap();
    let states = presented(&surface);
    for output in [&server.output, &other] {
        server
            .nagi
            .scene
            .render_candidates_for(output)
            .for_each(drop);
        server
            .nagi
            .finish_frame(Instant::now(), output, &states, None);
    }
    server.nagi.request_output_redraw(&other);
    root.frame(&app.queue.handle(), true);
    root.commit();
    app.sync(&mut server);
    server.dispatch_tick();
    app.sync(&mut server);
    assert_eq!(app.events.frames, 1);
    server.nagi.cancel_frame_timer();
    root.frame(&app.queue.handle(), true);
    root.commit();
    app.sync(&mut server);
    server
        .events
        .dispatch(Duration::from_millis(40), &mut server.nagi)
        .unwrap();
    app.sync(&mut server);
    assert_eq!(app.events.frames, 1);
    server
        .nagi
        .scene
        .render_candidates_for(&server.output)
        .for_each(drop);
    server
        .nagi
        .finish_frame(Instant::now(), &server.output, &states, None);
    server.dispatch_tick();
    app.sync(&mut server);
    assert_eq!(app.events.frames, 2);
}

#[test]
fn buffer_updates_wake_only_the_owner_and_configure_without_mapping_stays_idle() {
    let (mut server, mut app, _) = Server::new();
    let other = Output::new("second".into(), server.output.physical_properties());
    other.change_current_state(
        server.output.current_mode(),
        None,
        None,
        Some((800, 0).into()),
    );
    server.nagi.attach_secondary_output(&other);
    let root = app.editor(&mut server);
    let first = server.nagi.keyboard_root_surface().unwrap();
    assert!(server.nagi.execute_action(
        crate::action::Action::parse("focus-output", Some("right"), None, None).unwrap()
    ));
    let second = app.editor(&mut server);
    let second_surface = server.nagi.keyboard_root_surface().unwrap();
    server.settle_motion();
    let q = app.queue.handle();
    let child = app
        .bind::<wl_compositor::WlCompositor>()
        .create_surface(&q, ());
    let sub = app
        .bind::<wl_subcompositor::WlSubcompositor>()
        .get_subsurface(&child, &root, &q, ());
    sub.set_desync();
    child.attach(Some(&app.buffer()), 0, 0);
    child.commit();
    root.commit();
    app.sync(&mut server);
    server.nagi.scene.sync_outputs();
    for (output, surface) in [(&server.output, &first), (&other, &second_surface)] {
        server
            .nagi
            .scene
            .render_candidates_for(output)
            .for_each(drop);
        server
            .nagi
            .finish_frame(Instant::now(), output, &presented(surface), None);
    }
    let pending = app
        .bind::<wl_compositor::WlCompositor>()
        .create_surface(&q, ());
    let xdg = app.bind::<XdgWmBase>().get_xdg_surface(&pending, &q, ());
    xdg.get_toplevel(&q, ());
    pending.commit();
    app.sync(&mut server);
    assert!(server.nagi.scanout_settled(&server.output));
    assert!(server.nagi.scanout_settled(&other));
    root.attach(Some(&app.buffer()), 0, 0);
    root.damage(0, 0, 128, 64);
    root.commit();
    second.frame(&q, true);
    second.commit();
    app.sync(&mut server);
    assert!(!server.nagi.scanout_settled(&server.output));
    server.dispatch_tick();
    app.sync(&mut server);
    assert_eq!(app.events.frames, 1);
    server
        .nagi
        .finish_frame(Instant::now(), &server.output, &presented(&first), None);
    assert!(server.nagi.scanout_settled(&server.output));
    child.attach(Some(&app.buffer()), 0, 0);
    child.damage(0, 0, 128, 64);
    child.commit();
    app.sync(&mut server);
    assert!(!server.nagi.scanout_settled(&server.output));
    assert!(server.nagi.scanout_settled(&other));
    server
        .nagi
        .finish_frame(Instant::now(), &server.output, &presented(&first), None);
    sub.destroy();
    app.sync(&mut server);
    assert!(!server.nagi.scanout_settled(&server.output));
    assert!(server.nagi.scanout_settled(&other));
    server
        .nagi
        .finish_frame(Instant::now(), &server.output, &presented(&first), None);
    root.attach(None, 0, 0);
    root.commit();
    app.sync(&mut server);
    assert!(!server.nagi.scanout_settled(&server.output));
}

#[test]
fn reconfiguration_preserves_membership_and_last_draw_until_replaced() {
    let (mut server, mut app, _) = Server::new();
    server
        .output
        .create_global::<Nagi>(&server.display.handle());
    app.sync(&mut server);
    let _output = app.bind::<wayland_client::protocol::wl_output::WlOutput>();
    let root = app.editor(&mut server);
    let output = &server.output;
    let state = &mut server.nagi;
    state.scene.sync_outputs();
    assert_eq!(state.scene.render_candidates_for(output).count(), 1);
    app.sync(&mut server);
    assert_eq!(app.events.membership, [(root.clone(), true)]);
    app.events.membership.clear();

    let output = &server.output;
    let state = &mut server.nagi;
    output.change_current_state(None, None, Some(smithay::output::Scale::Integer(2)), None);
    state.set_output(output);
    assert!(state.execute_action(
        crate::action::Action::parse("focus-workspace", Some("down"), None, None).unwrap()
    ));
    state.scene.advance(Instant::now() + Duration::from_secs(1));
    state.scene.sync_outputs();
    assert_eq!(state.scene.callback_windows(output).count(), 1);
    app.sync(&mut server);
    assert_eq!(app.events.membership, [(root, false)]);

    let scene = &mut server.nagi.scene;
    assert_eq!(scene.render_candidates_for(&server.output).count(), 0);
    assert_eq!(scene.callback_windows(&server.output).count(), 0);
    assert_eq!(scene.take_feedback_windows(&server.output).count(), 1);
    assert_eq!(scene.take_feedback_windows(&server.output).count(), 0);
}

#[test]
fn child_membership_tracks_local_commits_even_before_the_first_draw() {
    let (mut server, mut app, _) = Server::new();
    server
        .output
        .create_global::<Nagi>(&server.display.handle());
    app.sync(&mut server);
    let _output = app.bind::<wayland_client::protocol::wl_output::WlOutput>();
    let q = app.queue.handle();
    let root = app.editor(&mut server);
    let compositor = app.bind::<wl_compositor::WlCompositor>();
    let subs = app.bind::<wl_subcompositor::WlSubcompositor>();
    let child = |x| {
        let surface = compositor.create_surface(&q, ());
        let role = subs.get_subsurface(&surface, &root, &q, ());
        role.set_position(x, 0);
        surface.attach(Some(&app.buffer()), 0, 0);
        surface.commit();
        (surface, role)
    };
    // The distant sibling holds the tree bounds fixed throughout the moves.
    let _anchor = child(2000);
    let (moving, role) = child(1000);
    root.commit();
    app.sync(&mut server);
    server.nagi.scene.sync_outputs();
    app.sync(&mut server);
    assert_eq!(app.events.membership, [(root.clone(), true)]);
    for (x, entered) in [(10, true), (1000, false), (20, true)] {
        app.events.membership.clear();
        role.set_position(x, 0);
        root.commit();
        root.commit();
        app.sync(&mut server);
        server.nagi.scene.sync_outputs();
        app.sync(&mut server);
        assert_eq!(app.events.membership, [(moving.clone(), entered)]);
    }
    assert_eq!(
        server
            .nagi
            .scene
            .render_candidates_for(&server.output)
            .count(),
        1
    );
    // A tick on another output must not subsume local tree changes here.
    let other = Output::new("second".into(), server.output.physical_properties());
    other.change_current_state(
        server.output.current_mode(),
        None,
        None,
        Some((800, 0).into()),
    );
    server.nagi.attach_secondary_output(&other);
    let focus = |server: &mut Server, direction| {
        assert!(server.nagi.execute_action(
            crate::action::Action::parse("focus-output", Some(direction), None, None).unwrap()
        ));
    };
    focus(&mut server, "right");
    server.nagi.scene.layout.options.animation_duration_ms = 200;
    assert!(server.nagi.set_overview(Some(true)));
    server.nagi.scene.sync_outputs();
    app.sync(&mut server);
    app.events.membership.clear();
    let at = std::time::Instant::now() + server.nagi.scene.period();
    assert!(server.nagi.scene.advance(at));
    role.set_position(1000, 0);
    root.commit();
    app.sync(&mut server);
    server.nagi.scene.sync_outputs();
    app.sync(&mut server);
    assert_eq!(app.events.membership, [(moving.clone(), false)]);
    server.nagi.dismiss_overview();
    focus(&mut server, "left");
    role.set_position(20, 0);
    root.commit();
    app.sync(&mut server);
    server.nagi.scene.sync_outputs();
    app.sync(&mut server);
    assert_eq!(app.events.membership.last(), Some(&(moving.clone(), true)));
    // A workspace switch supersedes pending tree work in the same batch.
    server.nagi.scene.layout.options.animation_duration_ms = 0;
    role.set_position(1000, 0);
    root.commit();
    app.sync(&mut server);
    assert!(server.nagi.execute_action(
        crate::action::Action::parse("focus-workspace", Some("down"), None, None).unwrap()
    ));
    app.events.membership.clear();
    server.nagi.scene.sync_outputs();
    app.sync(&mut server);
    assert!(app.events.membership.contains(&(root, false)));
    assert!(app.events.membership.contains(&(moving, false)));
}

#[test]
fn only_private_keyboard_can_return_keys_and_does_not_change_physical_modifiers() {
    let (mut server, mut app, mut ime) = Server::new();
    for name in [
        ZwpInputMethodManagerV2::interface().name,
        ZwpVirtualKeyboardManagerV1::interface().name,
    ] {
        assert!(!app.events.globals.contains_key(name));
        assert!(ime.events.globals.contains_key(name));
    }
    app.bind::<wl_seat::WlSeat>()
        .get_keyboard(&app.queue.handle(), ());
    app.editor(&mut server);
    let q = ime.queue.handle();
    let (method, keyboard) = ime.input_method();
    keyboard.key(1, 30, 1);
    keyboard.key(2, 30, 0);
    method.grab_keyboard(&q, ());
    keyboard.key(3, 42, 1);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.keys, [42]);
    assert!(
        !server
            .nagi
            .seat
            .get_keyboard()
            .unwrap()
            .modifier_state()
            .shift
    );
    keyboard.key(4, 42, 0);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.keys, [42, 42]);
}

#[test]
fn delayed_launcher_echo_does_not_type_or_authorize_input_in_the_editor() {
    use smithay::backend::input::{KeyState, Keycode};
    use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::Layer;
    let (mut server, mut app, mut ime) = Server::new();
    app.bind::<wl_seat::WlSeat>()
        .get_keyboard(&app.queue.handle(), ());
    app.editor(&mut server);
    let editor = server.nagi.keyboard_root_surface();
    server.nagi.scene.layer_rules =
        Config::for_test("layers { rule { focus-on-type-in-overview; } }").layers;
    let _launcher = app.on_demand(&mut server, Layer::Top, "launcher");
    let (method, keyboard) = ime.input_method();
    let grab = method.grab_keyboard(&ime.queue.handle(), ());
    ime.sync(&mut server);
    assert!(server.nagi.set_overview(Some(true)));
    let physical = |server: &mut Server, time, state| {
        server.nagi.process_keyboard_event(
            Keycode::from(38u32),
            state,
            InputTime::from_millis(time),
        );
    };
    physical(&mut server, u32::MAX, KeyState::Pressed);
    physical(&mut server, 0, KeyState::Released);
    assert!(server.nagi.scene.overview.launcher.is_some());
    assert!(server.nagi.set_overview(Some(false)));
    assert_eq!(server.nagi.keyboard_root_surface(), editor);
    keyboard.key(u32::MAX, 30, 1);
    keyboard.key(0, 30, 0);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert!(app.events.keys.is_empty());
    assert!(server.nagi.input_trigger.is_none());

    // Independent virtual input and a timely echo of the same key still work.
    keyboard.key(1, 30, 1);
    keyboard.key(2, 30, 0);
    ime.sync(&mut server);
    physical(&mut server, 3, KeyState::Pressed);
    physical(&mut server, 4, KeyState::Released);
    keyboard.key(3, 30, 1);
    keyboard.key(4, 30, 0);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(std::mem::take(&mut app.events.keys), [30, 30, 30, 30]);
    assert!(server.nagi.input_trigger.is_some());

    // A fresh grab cannot inherit the previous grab's unreturned events.
    physical(&mut server, 5, KeyState::Pressed);
    physical(&mut server, 6, KeyState::Released);
    app.editor(&mut server);
    grab.release();
    method.grab_keyboard(&ime.queue.handle(), ());
    keyboard.key(5, 30, 1);
    keyboard.key(6, 30, 0);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.keys, [30, 30]);
}

#[test]
fn losing_focus_does_not_claim_a_consumed_press_for_a_future_editor() {
    use smithay::backend::input::KeyState;
    let (mut server, mut app, mut ime) = Server::new();
    let (grab, _) = grabbed_editor(&mut server, &mut app, &mut ime);
    physical(&mut server, 1, 30, KeyState::Pressed);
    assert!(server.nagi.set_overview(Some(true)));
    assert!(!server.nagi.seat.get_keyboard().unwrap().is_focused());
    grab.release();
    ime.sync(&mut server);
    app.events.entered_keys = None;
    assert!(server.nagi.set_overview(Some(false)));
    physical(&mut server, 2, 30, KeyState::Released);
    app.sync(&mut server);
    assert_eq!(app.events.entered_keys, Some(vec![]));
    assert!(app.events.keys.is_empty());
}

fn grabbed_editor(
    server: &mut Server,
    app: &mut Peer,
    ime: &mut Peer,
) -> (ZwpInputMethodKeyboardGrabV2, ZwpVirtualKeyboardV1) {
    app.bind::<wl_seat::WlSeat>()
        .get_keyboard(&app.queue.handle(), ());
    app.editor(server);
    let (method, keyboard) = ime.input_method();
    let grab = method.grab_keyboard(&ime.queue.handle(), ());
    ime.sync(server);
    (grab, keyboard)
}

fn physical(server: &mut Server, time: u32, code: u32, state: smithay::backend::input::KeyState) {
    server
        .nagi
        .process_keyboard_event((code + 8).into(), state, InputTime::from_millis(time));
}

fn bind_snapshot(server: &mut Server, app: &mut Peer) -> (Vec<u8>, u32) {
    app.events.entered_keys = None;
    app.events.depressed = u32::MAX;
    app.bind::<wl_seat::WlSeat>()
        .get_keyboard(&app.queue.handle(), ());
    app.sync(server);
    (
        app.events.entered_keys.take().unwrap(),
        app.events.depressed,
    )
}

#[test]
fn late_keyboard_sees_the_editors_keys_and_modifiers_not_the_grabs() {
    use smithay::backend::input::KeyState;
    let (mut server, mut app, mut ime) = Server::new();
    let (_, keyboard) = grabbed_editor(&mut server, &mut app, &mut ime);
    physical(&mut server, 1, 42, KeyState::Pressed);
    assert_eq!(bind_snapshot(&mut server, &mut app), (vec![], 0));
    keyboard.key(2, 30, 1);
    keyboard.modifiers(4, 0, 0, 0);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.depressed, 4);
    assert_eq!(
        bind_snapshot(&mut server, &mut app),
        (30u32.to_ne_bytes().to_vec(), 4)
    );
    keyboard.destroy();
    ime.sync(&mut server);
    physical(&mut server, 3, 42, KeyState::Released);
    app.editor(&mut server);
    assert_eq!(app.events.entered_keys, Some(vec![]));
    assert_eq!(app.events.depressed, 0);
}

#[test]
fn a_grabbed_release_changes_the_next_focus_before_the_current_editor() {
    use smithay::backend::input::KeyState;
    let (mut server, mut app, mut ime) = Server::new();
    let (_, keyboard) = grabbed_editor(&mut server, &mut app, &mut ime);
    physical(&mut server, 1, 30, KeyState::Pressed);
    keyboard.key(1, 30, 1);
    ime.sync(&mut server);
    physical(&mut server, 2, 30, KeyState::Released);
    assert_eq!(bind_snapshot(&mut server, &mut app).0, 30u32.to_ne_bytes());
    app.editor(&mut server);
    assert_eq!(app.events.entered_keys, Some(vec![]));
    keyboard.key(2, 30, 0);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.key_states, [wl_keyboard::KeyState::Pressed]);
}

#[test]
fn ending_a_grab_does_not_promote_consumed_keys_on_refocus() {
    use smithay::backend::input::KeyState;
    let (mut server, mut app, mut ime) = Server::new();
    let (grab, _) = grabbed_editor(&mut server, &mut app, &mut ime);
    physical(&mut server, 1, 30, KeyState::Pressed);
    grab.release();
    ime.sync(&mut server);
    app.editor(&mut server);
    assert_eq!(app.events.entered_keys, Some(vec![]));
    physical(&mut server, 2, 30, KeyState::Released);
    app.editor(&mut server);
    assert_eq!(app.events.entered_keys, Some(vec![]));
    assert!(app.events.keys.is_empty());
}

#[test]
fn removing_a_virtual_keyboard_does_not_retire_a_grabbed_physical_hold() {
    use smithay::backend::input::KeyState;
    use wl_keyboard::KeyState::{Pressed, Released};
    let (mut server, mut app, mut ime) = Server::new();
    let (grab, keyboard) = grabbed_editor(&mut server, &mut app, &mut ime);
    keyboard.key(1, 30, 1);
    ime.sync(&mut server);
    physical(&mut server, 2, 30, KeyState::Pressed);
    keyboard.destroy();
    ime.sync(&mut server);
    app.editor(&mut server);
    assert_eq!(app.events.key_states, [Pressed, Released]);
    assert_eq!(app.events.entered_keys, Some(30u32.to_ne_bytes().to_vec()));
    grab.release();
    ime.sync(&mut server);
    physical(&mut server, 3, 30, KeyState::Released);
    app.sync(&mut server);
    assert_eq!(app.events.key_states, [Pressed, Released, Released]);
}

#[test]
fn removing_a_filtered_modifier_clears_the_enter_mask_without_an_orphan_release() {
    use smithay::{
        backend::input::KeyState,
        input::keyboard::{FilterResult, KeyboardSource},
        utils::SERIAL_COUNTER,
    };
    let (mut server, mut app, _) = Server::new();
    let keyboard = server.nagi.seat.get_keyboard().unwrap();
    keyboard.input(
        &mut server.nagi,
        (42u32 + 8).into(),
        KeyState::Pressed,
        SERIAL_COUNTER.next_serial(),
        InputTime::now(),
        |_, _, _| FilterResult::Intercept(()),
    );
    app.editor(&mut server);
    let (held, mask) = bind_snapshot(&mut server, &mut app);
    assert!(held.is_empty());
    assert_ne!(mask, 0);
    keyboard.release_source(&mut server.nagi, KeyboardSource::MAIN);
    app.sync(&mut server);
    assert_eq!(app.events.depressed, 0);
    assert!(app.events.keys.is_empty());
}

#[test]
fn late_keyboard_excludes_filtered_keys_but_inherits_a_shared_seat_hold() {
    use smithay::{
        backend::input::KeyState,
        input::keyboard::{FilterResult, KeyboardSource},
        utils::SERIAL_COUNTER,
    };
    let (mut server, mut app, _) = Server::new();
    app.editor(&mut server);
    let keyboard = server.nagi.seat.get_keyboard().unwrap();
    let aux = KeyboardSource::new_auxiliary();
    for source in [KeyboardSource::MAIN, aux] {
        keyboard.input_from_source(
            source,
            &mut server.nagi,
            38u32.into(),
            KeyState::Pressed,
            SERIAL_COUNTER.next_serial(),
            InputTime::now(),
            |_, _, _| FilterResult::<()>::Forward,
        );
    }
    keyboard.input(
        &mut server.nagi,
        39u32.into(),
        KeyState::Pressed,
        SERIAL_COUNTER.next_serial(),
        InputTime::now(),
        |_, _, _| FilterResult::Intercept(()),
    );
    keyboard.release_source(&mut server.nagi, aux);
    assert_eq!(bind_snapshot(&mut server, &mut app).0, 30u32.to_ne_bytes());
    app.editor(&mut server);
    assert_eq!(app.events.entered_keys, Some(30u32.to_ne_bytes().to_vec()));
    keyboard.release_source(&mut server.nagi, KeyboardSource::MAIN);
    assert_eq!(bind_snapshot(&mut server, &mut app).0, Vec::<u8>::new());
    assert_eq!(app.events.keys, [30]);
}

#[test]
fn an_echo_after_both_physical_edges_releases_only_its_own_entered_key() {
    use smithay::backend::input::KeyState;
    use wl_keyboard::KeyState::{Pressed, Released};

    let (mut server, mut app, mut ime) = Server::new();
    let (_, keyboard) = grabbed_editor(&mut server, &mut app, &mut ime);
    for repressed in [false, true] {
        physical(&mut server, 10, 30, KeyState::Pressed);
        physical(&mut server, 11, 30, KeyState::Released);
        keyboard.key(10, 30, 1);
        ime.sync(&mut server);
        app.editor(&mut server);
        assert_eq!(app.events.key_states, [Pressed]);
        assert_eq!(app.events.entered_keys, Some(30u32.to_ne_bytes().to_vec()));
        if repressed {
            physical(&mut server, 12, 30, KeyState::Pressed);
            keyboard.key(12, 30, 1);
        }
        keyboard.key(11, 30, 0);
        ime.sync(&mut server);
        app.sync(&mut server);
        if repressed {
            assert_eq!(app.events.key_states, [Pressed, Released, Pressed]);
            physical(&mut server, 13, 30, KeyState::Released);
            keyboard.key(13, 30, 0);
            ime.sync(&mut server);
            app.sync(&mut server);
            assert_eq!(
                app.events.key_states,
                [Pressed, Released, Pressed, Released]
            );
        } else {
            assert_eq!(app.events.key_states, [Pressed, Released]);
            assert!(server.nagi.input_trigger.is_none());
        }
        app.events.key_states.clear();
        app.editor(&mut server);
        assert_eq!(app.events.entered_keys, Some(vec![]));
    }
}

#[test]
fn independent_keyboards_share_one_logical_press_across_a_grabbed_tap() {
    use smithay::backend::input::KeyState;
    use wl_keyboard::KeyState::{Pressed, Released};

    let (mut server, mut app, mut ime) = Server::new();
    let (_, first) = grabbed_editor(&mut server, &mut app, &mut ime);
    let second = ime.virtual_keyboard(&ime.bind());
    first.key(1, 30, 1);
    second.key(2, 30, 1);
    second.key(3, 30, 0);
    ime.sync(&mut server);
    app.editor(&mut server);
    assert_eq!(app.events.entered_keys, Some(30u32.to_ne_bytes().to_vec()));
    physical(&mut server, 4, 30, KeyState::Pressed);
    physical(&mut server, 5, 30, KeyState::Released);
    first.key(5, 30, 0); // Consumed press; not the release of key(1).
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.key_states, [Pressed]);
    app.editor(&mut server);
    assert_eq!(app.events.entered_keys, Some(30u32.to_ne_bytes().to_vec()));
    first.key(6, 30, 0);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.key_states, [Pressed, Released]);
    app.editor(&mut server);
    assert_eq!(app.events.entered_keys, Some(vec![]));
}

#[test]
fn grab_end_distinguishes_consumed_keys_from_entered_modifiers() {
    use smithay::backend::input::KeyState;
    use wl_keyboard::KeyState::{Pressed, Released};

    let (mut server, mut app, mut ime) = Server::new();
    let (grab, _) = grabbed_editor(&mut server, &mut app, &mut ime);
    physical(&mut server, 1, 42, KeyState::Pressed);
    app.editor(&mut server);
    assert_eq!(app.events.entered_keys, Some(42u32.to_ne_bytes().to_vec()));
    assert_ne!(app.events.depressed, 0);
    physical(&mut server, 2, 42, KeyState::Released);
    physical(&mut server, 3, 30, KeyState::Pressed);
    grab.release();
    ime.sync(&mut server);
    physical(&mut server, 4, 30, KeyState::Released);
    physical(&mut server, 5, 31, KeyState::Pressed);
    physical(&mut server, 6, 31, KeyState::Released);
    app.sync(&mut server);
    assert_eq!(app.events.keys, [42, 31, 31]);
    assert_eq!(app.events.key_states, [Released, Pressed, Released]);
    app.editor(&mut server);
    assert_eq!(app.events.entered_keys, Some(vec![]));
    assert_eq!(app.events.depressed, 0);
    assert!(
        !server
            .nagi
            .seat
            .get_keyboard()
            .unwrap()
            .modifier_state()
            .shift
    );
}

#[test]
fn suspend_invalidates_echoes_without_a_focus_change() {
    use smithay::backend::input::KeyState;
    use wl_keyboard::KeyState::{Pressed, Released};

    let (mut server, mut app, mut ime) = Server::new();
    let (_, keyboard) = grabbed_editor(&mut server, &mut app, &mut ime);
    keyboard.key(1, 31, 1);
    ime.sync(&mut server);
    physical(&mut server, 2, 30, KeyState::Pressed);
    server.nagi.suspend_input();
    keyboard.key(2, 30, 1);
    keyboard.key(0, 30, 0);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.keys, [31, 31]);
    assert_eq!(app.events.key_states, [Pressed, Released]);
    assert!(server.nagi.input_trigger.is_none());
}

#[test]
fn deferred_focus_allows_cleanup_but_no_new_input_to_the_old_layer() {
    use crate::scene::Target;
    use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::Layer;
    use wl_keyboard::KeyState::{Pressed, Released};

    let (mut server, mut app, mut ime) = Server::new();
    app.bind::<wl_seat::WlSeat>()
        .get_keyboard(&app.queue.handle(), ());
    let _panel = app.on_demand(&mut server, Layer::Top, "launcher");
    let layer = server
        .nagi
        .scene
        .layers
        .mapped()
        .next()
        .unwrap()
        .root()
        .clone();
    server.nagi.focus_input_target(
        Some(Target::Layer(layer)),
        smithay::utils::SERIAL_COUNTER.next_serial(),
    );
    let q = ime.queue.handle();
    let (method, keyboard) = ime.input_method();
    method.grab_keyboard(&q, ());
    keyboard.key(1, 31, 1);
    ime.bind::<wl_seat::WlSeat>().get_keyboard(&q, ());
    let surface = ime
        .bind::<wl_compositor::WlCompositor>()
        .create_surface(&q, ());
    let xdg = ime.bind::<XdgWmBase>().get_xdg_surface(&surface, &q, ());
    xdg.get_toplevel(&q, ());
    surface.commit();
    ime.sync(&mut server);
    assert!(server.nagi.input_trigger.is_some());
    let text = app.text_input();
    text.enable();
    text.commit();
    app.sync(&mut server);
    ime.sync(&mut server);
    let serial = ime.events.im_done;
    // Use one connection to guarantee map -> return ordering within dispatch.
    surface.attach(Some(&ime.buffer()), 0, 0);
    surface.commit();
    keyboard.key(2, 31, 0);
    keyboard.key(3, 30, 1);
    method.commit_string("revoked".into());
    method.commit(serial);
    ime.connection.flush().unwrap();
    server.nagi.dispatch_wayland(&mut server.display).unwrap();
    app.sync(&mut server);
    ime.sync(&mut server);
    assert!(server.nagi.focused_window().is_some());
    assert!(app.events.edits.is_empty());
    assert_eq!(app.events.keys, [31, 31]);
    assert_eq!(app.events.key_states, [Pressed, Released]);
    assert_eq!(ime.events.entered_keys, Some(vec![]));
    assert!(ime.events.keys.is_empty());
    assert!(server.nagi.input_trigger.is_none());
}

#[test]
fn keyboard_removal_after_ungrab_retires_only_authorized_holds() {
    let (mut server, mut app, mut ime) = Server::new();
    app.bind::<wl_seat::WlSeat>()
        .get_keyboard(&app.queue.handle(), ());
    app.editor(&mut server);
    let (method, keyboard) = ime.input_method();
    let grab = method.grab_keyboard(&ime.queue.handle(), ());
    keyboard.key(1, 42, 1);
    keyboard.modifiers(1, 0, 0, 0);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.keys, [42]);
    assert_eq!(app.events.depressed, 1);

    grab.release();
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.keys, [42, 42]);
    assert_eq!(app.events.depressed, 0);
    keyboard.key(2, 30, 1);
    keyboard.destroy();
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.keys, [42, 42]);
    assert_eq!(app.events.depressed, 0);
}

#[test]
fn repress_finishes_the_previous_editor_key_before_a_delayed_ime_release() {
    use smithay::backend::input::{KeyState, Keycode};
    use wl_keyboard::KeyState::{Pressed, Released};
    let (mut server, mut app, mut ime) = Server::new();
    let (_, keyboard) = grabbed_editor(&mut server, &mut app, &mut ime);
    let physical = |server: &mut Server, state| {
        server
            .nagi
            .process_keyboard_event(Keycode::from(38u32), state, InputTime::now());
    };
    physical(&mut server, KeyState::Pressed);
    keyboard.key(1, 30, 1);
    ime.sync(&mut server);
    physical(&mut server, KeyState::Released);
    physical(&mut server, KeyState::Pressed);
    keyboard.key(2, 30, 0);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.key_states, [Pressed, Released]);

    // This press was consumed, but a new focus inherits the physical hold.
    app.editor(&mut server);
    app.sync(&mut server);
    assert_eq!(
        app.events.entered_keys.as_deref(),
        Some(30u32.to_ne_bytes().as_slice())
    );
    physical(&mut server, KeyState::Released);
    keyboard.key(3, 30, 0);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.key_states, [Pressed, Released, Released]);
}

#[test]
fn physical_and_returned_keys_release_once_in_either_teardown_order() {
    use smithay::backend::input::{KeyState, Keycode};
    let (mut server, mut app, mut ime) = Server::new();
    let (grab, keyboard) = grabbed_editor(&mut server, &mut app, &mut ime);
    let physical = |server: &mut Server, code: u32, state| {
        server
            .nagi
            .process_keyboard_event(Keycode::from(code + 8), state, InputTime::now());
    };
    for code in [30, 31, 32] {
        physical(&mut server, code, KeyState::Pressed);
        keyboard.key(1, code, 1);
    }
    ime.sync(&mut server);
    physical(&mut server, 32, KeyState::Released);
    grab.release();
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.keys, [30, 31, 32, 32]);
    physical(&mut server, 30, KeyState::Released);
    keyboard.destroy();
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.keys, [30, 31, 32, 32, 30]);
    physical(&mut server, 31, KeyState::Released);
    app.sync(&mut server);
    assert_eq!(app.events.keys, [30, 31, 32, 32, 30, 31]);
}

#[test]
fn input_popup_follows_the_overview_launcher_and_its_capture_policy() {
    use smithay::backend::input::{KeyState, Keycode};
    use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::Layer;

    let (mut server, mut app, mut ime) = Server::new();
    server.nagi.scene.layer_rules = Config::for_test(
        r#"layers {
            rule { match namespace="^launcher$"; focus-on-type-in-overview; block-out-from "capture"; }
        }"#,
    )
    .layers;
    let q = ime.queue.handle();
    let (method, _keyboard) = ime.input_method();
    let popup = ime
        .bind::<wl_compositor::WlCompositor>()
        .create_surface(&q, ());
    method.get_input_popup_surface(&popup, &q, ());
    popup.attach(Some(&ime.buffer()), 0, 0);
    popup.commit();
    ime.sync(&mut server);

    let q = app.queue.handle();
    let text = app
        .bind::<ZwpTextInputManagerV3>()
        .get_text_input(&app.bind(), &q, ());
    let enable = |app: &mut Peer, server: &mut Server| {
        text.enable();
        text.set_cursor_rectangle(12, 8, 0, 16);
        text.commit();
        app.sync(server);
    };
    app.editor(&mut server);
    enable(&mut app, &mut server);
    let candidate = server.nagi.scene.input_popup_tree().unwrap().0.clone();
    assert!(!server.nagi.scene.input_popup_private());

    let _launcher = app.on_demand(&mut server, Layer::Top, "launcher");
    assert!(server.nagi.set_overview(Some(true)));
    assert!(server.nagi.scene.input_popup_tree().is_none());
    for state in [KeyState::Pressed, KeyState::Released] {
        server
            .nagi
            .process_keyboard_event(Keycode::from(38u32), state, InputTime::now());
    }
    app.sync(&mut server);
    enable(&mut app, &mut server);
    server.nagi.scene.sync_outputs();
    let scene = &server.nagi.scene;
    let (surface, origin) = scene.input_popup_tree().unwrap();
    assert_eq!(surface, &candidate);
    assert!(scene.input_popup_private());
    let point = (origin + smithay::utils::Point::from((3, 3)))
        .to_f64()
        .to_logical(1.25);
    let hit = scene.hit(point).unwrap();
    assert_eq!(hit.surface, candidate);
    assert!(hit.target.is_none());

    let private = ime.buffer();
    popup.attach(Some(&private), 0, 0);
    popup.damage(0, 0, 128, 64);
    popup.commit();
    let child = ime
        .bind::<wl_compositor::WlCompositor>()
        .create_surface(&ime.queue.handle(), ());
    let sub = ime
        .bind::<wl_subcompositor::WlSubcompositor>()
        .get_subsurface(&child, &popup, &ime.queue.handle(), ());
    child.attach(Some(&ime.buffer()), 0, 0);
    child.damage(0, 0, 128, 64);
    child.commit(); // The transaction is applied only after focus changes.
    ime.sync(&mut server);

    let finish = |server: &mut Server| {
        server
            .nagi
            .scene
            .overview
            .advance(Instant::now() + Duration::from_secs(1));
        server.nagi.scene.invalidate_active_layout();
    };
    finish(&mut server);
    assert!(server.nagi.set_overview(Some(false)));
    app.sync(&mut server);
    assert!(server.nagi.scene.input_popup_role().is_none());
    assert!(!server.nagi.scene.input_popup_private());
    enable(&mut app, &mut server);
    assert!(server.nagi.scene.input_popup_role().is_some());
    assert!(server.nagi.scene.input_popup_tree().is_none());
    finish(&mut server);
    assert_eq!(server.nagi.scene.input_popup_tree().unwrap().0, &candidate);
    assert!(!server.nagi.scene.input_popup_private());
    let protected = || {
        let mut surfaces = Vec::new();
        smithay::desktop::utils::with_surfaces_surface_tree(&candidate, |s, states| {
            if super::private_pixels(states) {
                surfaces.push(s.clone());
            }
        });
        surfaces
    };
    assert_eq!(protected(), std::slice::from_ref(&candidate));
    popup.frame(&ime.queue.handle(), true);
    popup.set_input_region(None);
    popup.commit();
    ime.sync(&mut server);
    assert_eq!(protected().len(), 2);
    popup.attach(None, 0, 0);
    popup.commit();
    ime.sync(&mut server);
    assert!(server.nagi.scene.input_popup_tree().is_none());
    popup.attach(Some(&private), 0, 0);
    popup.damage(0, 0, 64, 64);
    popup.commit();
    ime.sync(&mut server);
    assert_eq!(protected().len(), 2);
    popup.attach(Some(&ime.buffer()), 0, 0);
    popup.damage(0, 0, 128, 64);
    popup.commit();
    ime.sync(&mut server);
    let remaining = protected();
    assert_eq!(remaining.len(), 1);
    assert_ne!(remaining[0], candidate);
    sub.set_desync();
    child.attach(Some(&ime.buffer()), 0, 0);
    child.damage(0, 0, 128, 64);
    child.commit();
    ime.sync(&mut server);
    assert!(protected().is_empty());
}

#[test]
fn popup_follows_focus_and_paces_callbacks_without_repainting_or_retargeting() {
    let (mut server, mut app, mut ime) = Server::new();
    let q = ime.queue.handle();
    let method = ime
        .bind::<ZwpInputMethodManagerV2>()
        .get_input_method(&ime.bind(), &q, ());
    let compositor = ime.bind::<wl_compositor::WlCompositor>();
    let popup = compositor.create_surface(&q, ());
    let role = method.get_input_popup_surface(&popup, &q, ());
    let buffer = ime.buffer();
    popup.attach(Some(&buffer), 0, 0);
    popup.commit();
    ime.sync(&mut server);
    assert!(server.nagi.scene.input_popup_tree().is_none());

    let text =
        app.bind::<ZwpTextInputManagerV3>()
            .get_text_input(&app.bind(), &app.queue.handle(), ());
    app.editor(&mut server);
    server.settle_motion();
    let enable = |app: &mut Peer, server: &mut Server| {
        text.enable();
        text.set_cursor_rectangle(12, 8, 0, 16);
        text.commit();
        app.sync(server);
    };
    enable(&mut app, &mut server);
    let other = Output::new("second".into(), server.output.physical_properties());
    other.change_current_state(server.output.current_mode(), None, None, None);
    server.nagi.attach_secondary_output(&other);
    server
        .nagi
        .finish_frame(Instant::now(), &other, &Default::default(), None);
    server.draw_popup();
    let first = server
        .nagi
        .seat
        .get_keyboard()
        .unwrap()
        .current_focus()
        .unwrap();
    let (surface, origin) = server.nagi.scene.input_popup_tree().unwrap();
    let surface = surface.clone();
    let point = (origin + smithay::utils::Point::from((3, 3)))
        .to_f64()
        .to_logical(1.25);
    server.nagi.pointer_absolute(InputTime::now(), point);
    let pointer = server.nagi.seat.get_pointer().unwrap();
    assert_eq!(pointer.current_focus(), Some(surface.clone()));
    assert!(server.nagi.scene.hit(point).unwrap().target.is_none());

    // Input-only changes must retarget a stationary pointer, not recompose.
    let empty = compositor.create_region(&q, ());
    popup.set_input_region(Some(&empty));
    popup.commit();
    ime.sync(&mut server);
    server.nagi.refresh_pointer();
    assert_ne!(pointer.current_focus(), Some(surface.clone()));
    assert!(server.nagi.scanout_settled(&server.output));
    let epoch = server.nagi.scene.geometry_epoch();
    popup.frame(&q, true);
    popup.commit();
    ime.sync(&mut server);
    assert!(server.nagi.scanout_settled(&server.output));
    assert_eq!(server.nagi.scene.geometry_epoch(), epoch);
    assert_eq!(ime.events.frames, 0);
    server.dispatch_tick();
    ime.sync(&mut server);
    assert_eq!(ime.events.frames, 1);

    // VT pause leaves primary-output hints in place. A callback-only commit
    // must wait for a new frame rather than starting a clock from that hint.
    assert!(server.nagi.scanout_settled(&other));
    server.nagi.cancel_frame_timer();
    server
        .nagi
        .finish_frame(Instant::now(), &other, &Default::default(), None);
    popup.frame(&q, true);
    popup.commit();
    ime.sync(&mut server);
    server
        .events
        .dispatch(Duration::from_millis(40), &mut server.nagi)
        .unwrap();
    ime.sync(&mut server);
    assert_eq!(ime.events.frames, 1);
    server.draw_popup();
    server.dispatch_tick();
    ime.sync(&mut server);
    assert_eq!(ime.events.frames, 2);
    popup.set_input_region(None);
    popup.commit();
    ime.sync(&mut server);
    server.nagi.refresh_pointer();
    assert_eq!(pointer.current_focus(), Some(surface));
    assert!(server.nagi.scanout_settled(&server.output));

    popup.attach(Some(&buffer), 0, 0);
    popup.damage(0, 0, 128, 64);
    popup.commit();
    ime.sync(&mut server);
    assert!(!server.nagi.scanout_settled(&server.output));
    assert_eq!(server.nagi.scene.geometry_epoch(), epoch);
    server.draw_popup();

    let child = compositor.create_surface(&q, ());
    let sub = ime
        .bind::<wl_subcompositor::WlSubcompositor>()
        .get_subsurface(&child, &popup, &q, ());
    child.attach(Some(&ime.buffer()), 0, 0);
    child.commit();
    popup.frame(&q, true);
    popup.commit();
    ime.sync(&mut server);
    assert!(!server.nagi.scanout_settled(&server.output));
    assert_ne!(server.nagi.scene.geometry_epoch(), epoch);
    assert!(server.nagi.scanout_settled(&other));
    sub.destroy();
    popup.attach(None, 0, 0);
    popup.commit();
    ime.sync(&mut server);
    assert!(server.nagi.scene.input_popup_tree().is_none());
    popup.attach(Some(&buffer), 0, 0);
    popup.commit();
    ime.sync(&mut server);
    assert!(server.nagi.scene.input_popup_tree().is_some());

    text.disable();
    text.commit();
    app.sync(&mut server);
    assert!(server.nagi.scene.input_popup_role().is_none());
    enable(&mut app, &mut server);
    assert!(server.nagi.scene.input_popup_tree().is_some());
    app.editor(&mut server);
    assert!(server.nagi.scene.input_popup_role().is_none());
    enable(&mut app, &mut server);
    let parent = server
        .nagi
        .scene
        .input_popup_role()
        .unwrap()
        .get_parent()
        .unwrap();
    assert_ne!(parent.surface, first);
    assert_eq!(
        Some(parent.surface.clone()),
        server.nagi.seat.get_keyboard().unwrap().current_focus()
    );
    role.destroy();
    ime.sync(&mut server);
    assert!(server.nagi.scene.input_popup_tree().is_none());
    let replacement = compositor.create_surface(&q, ());
    method.get_input_popup_surface(&replacement, &q, ());
    replacement.attach(Some(&buffer), 0, 0);
    replacement.commit();
    ime.sync(&mut server);
    assert!(server.nagi.scene.input_popup_tree().is_some());
    drop(ime);
    server.display.dispatch_clients(&mut server.nagi).unwrap();
    assert!(server.nagi.scene.input_popup_role().is_none());
}
