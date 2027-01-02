mod authority;

use crate::{
    protocol::test_support::{Events, Peer, Server},
    scene::Target,
};
use smithay::{
    backend::input::{InputTime, KeyState, Keycode},
    output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
};
use wayland_client::{
    Connection, Dispatch, QueueHandle, delegate_noop,
    protocol::{wl_compositor, wl_output, wl_seat, wl_surface},
};
use wayland_protocols::xdg::{
    activation::v1::client::{
        xdg_activation_token_v1::{self as token, XdgActivationTokenV1},
        xdg_activation_v1::XdgActivationV1,
    },
    shell::client::{
        xdg_popup::{self, XdgPopup},
        xdg_positioner::XdgPositioner,
        xdg_wm_base::XdgWmBase,
    },
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{Anchor, Event, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

delegate_noop!(Events: ignore ZwlrLayerShellV1);
delegate_noop!(Events: ignore XdgPositioner);
delegate_noop!(Events: ignore XdgActivationV1);

impl Dispatch<XdgPopup, ()> for Events {
    fn event(
        events: &mut Self,
        _: &XdgPopup,
        event: xdg_popup::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_popup::Event::PopupDone = event {
            events.popup_done = true;
        }
    }
}

type Grant = std::sync::Arc<std::sync::Mutex<Option<String>>>;
impl Dispatch<XdgActivationTokenV1, Grant> for Events {
    fn event(
        _: &mut Self,
        _: &XdgActivationTokenV1,
        event: token::Event,
        grant: &Grant,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let token::Event::Done { token } = event {
            *grant.lock().unwrap() = Some(token);
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for Events {
    fn event(
        _: &mut Self,
        panel: &ZwlrLayerSurfaceV1,
        event: Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Event::Configure { serial, .. } = event {
            panel.ack_configure(serial);
        }
    }
}

#[test]
fn only_committed_layer_changes_affect_capture_and_backdrop_input() {
    let mut server = Server::new();
    let mut peer = server.connect();
    server.nagi.scene.layer_rules = crate::config::Config::for_test(
        r#"rules { layer {
            rule { match layer=background namespace="^wall$"; place-within-backdrop; block-out-from "capture"; }
        } }"#,
    ).layers;
    let q = peer.queue.handle();
    let surface = peer
        .bind::<wl_compositor::WlCompositor>()
        .create_surface(&q, ());
    let panel = peer.bind_version::<ZwlrLayerShellV1>(2).get_layer_surface(
        &surface,
        None,
        Layer::Top,
        "wall".into(),
        &q,
        (),
    );
    panel.set_size(128, 64);
    surface.commit();
    peer.sync(&mut server);
    surface.attach(Some(&peer.buffer()), 0, 0);
    surface.commit();
    peer.sync(&mut server);
    let state = |server: &Server| {
        let scene = &server.nagi.scene;
        let p = scene.layers.mapped().next().unwrap();
        (
            p.policy().block_out_from_capture,
            p.backdrop(),
            scene.layer_input(p.root()).is_some(),
        )
    };
    panel.set_layer(Layer::Background);
    peer.sync(&mut server);
    assert_eq!(state(&server), (false, false, true));
    surface.commit();
    peer.sync(&mut server);
    assert_eq!(state(&server), (true, false, true));
    panel.set_exclusive_zone(-1);
    surface.commit();
    peer.sync(&mut server);
    assert_eq!(state(&server), (true, true, false));
    panel.set_layer(Layer::Overlay);
    surface.commit();
    peer.sync(&mut server);
    assert_eq!(state(&server), (false, false, true));
}

fn launcher(server: &mut Server, peer: &mut Peer) -> (wl_surface::WlSurface, ZwlrLayerSurfaceV1) {
    server.nagi.scene.layer_rules = crate::config::Config::for_test(
        r#"rules { layer {
            rule { match namespace="^launcher$"; focus-on-type-in-overview; }
        } }"#,
    )
    .layers;
    peer.bind::<wl_seat::WlSeat>()
        .get_keyboard(&peer.queue.handle(), ());
    let pair = peer.on_demand(server, Layer::Top, "launcher");
    assert!(server.nagi.set_overview(Some(true)));
    pair
}

impl Peer {
    pub(crate) fn on_demand(
        &mut self,
        server: &mut Server,
        layer: Layer,
        namespace: &str,
    ) -> (wl_surface::WlSurface, ZwlrLayerSurfaceV1) {
        let q = self.queue.handle();
        let surface = self
            .bind::<wl_compositor::WlCompositor>()
            .create_surface(&q, ());
        let panel = self.bind_version::<ZwlrLayerShellV1>(4).get_layer_surface(
            &surface,
            None,
            layer,
            namespace.into(),
            &q,
            (),
        );
        panel.set_size(128, 64);
        panel.set_keyboard_interactivity(KeyboardInteractivity::OnDemand);
        surface.commit();
        self.sync(server);
        surface.attach(Some(&self.buffer()), 0, 0);
        surface.commit();
        self.sync(server);
        (surface, panel)
    }
}

fn key(server: &mut Server, code: u32, state: KeyState) {
    server
        .nagi
        .process_keyboard_event(Keycode::from(code + 8), state, InputTime::now());
}

fn tap(server: &mut Server, code: u32) {
    key(server, code, KeyState::Pressed);
    key(server, code, KeyState::Released);
}

#[test]
fn overview_launcher_receives_the_first_press_once_and_keeps_editing_keys() {
    use crate::input::{Chord, Key};
    use smithay::input::keyboard::keysyms;

    let mut server = Server::new();
    let mut peer = server.connect();
    peer.editor(&mut server);
    let editor = server.nagi.keyboard_root_surface();
    let (_surface, _panel) = launcher(&mut server, &mut peer);
    server.nagi.keybinds.insert(
        Chord::new(&Default::default(), Key::Symbol(keysyms::KEY_x)),
        Some(crate::input::BindingAction::Operation(
            crate::operation::Operation::SetOverview(crate::operation::DesiredState::Off),
        )),
        false,
        std::time::Duration::ZERO,
    );
    tap(&mut server, 14); // Backspace
    key(&mut server, 29, KeyState::Pressed); // Ctrl+A
    tap(&mut server, 30);
    key(&mut server, 29, KeyState::Released);
    key(&mut server, 42, KeyState::Pressed); // Shift
    assert!(server.nagi.keyboard_root_surface().is_none());
    tap(&mut server, 30);
    key(&mut server, 42, KeyState::Released);
    tap(&mut server, 14);
    tap(&mut server, 28); // Return belongs to the launcher now.
    peer.sync(&mut server);
    assert!(server.nagi.scene.overview.open());
    assert_eq!(
        peer.events.entered_keys.as_deref(),
        Some(42u32.to_ne_bytes().as_slice())
    );
    assert_eq!(peer.events.keys, [30, 30, 42, 14, 14, 28, 28]);
    tap(&mut server, 45); // Bound X closes overview, including its release.
    peer.sync(&mut server);
    assert!(!server.nagi.scene.overview.open());
    assert_eq!(server.nagi.keyboard_root_surface(), editor);
    assert_eq!(peer.events.keys, [30, 30, 42, 14, 14, 28, 28]);
    assert!(server.nagi.set_overview(Some(true)));
    assert!(server.nagi.keyboard_root_surface().is_none());
    tap(&mut server, 45);
    assert!(!server.nagi.scene.overview.open());
}

#[test]
fn lower_layer_inhibitor_uses_projected_card_corner() {
    let mut server = Server::new();
    let mut peer = server.connect();
    server.nagi.scene.layout.options.animation_duration_ms = 0;
    assert!(server.nagi.set_overview(Some(true)));
    let (surface, panel) = peer.on_demand(&mut server, Layer::Background, "background");
    panel.set_anchor(Anchor::Top | Anchor::Left);
    panel.set_margin(-62, 0, 0, -126);
    surface.commit();
    peer.sync(&mut server);
    server.nagi.scene.sync_outputs();
    let surface = server
        .nagi
        .scene
        .panels_for(&server.output, false)
        .next()
        .unwrap()
        .root()
        .clone();
    assert!(!server.nagi.scene.surface_visible_on(&surface, |_| true));
    server.nagi.scene.overview.options.corner_radius = 0.;
    peer.sync(&mut server);
    server.nagi.scene.sync_outputs();
    assert!(server.nagi.scene.surface_visible_on(&surface, |_| true));
}

#[test]
fn launcher_inherits_and_releases_shift_held_before_mapping() {
    let mut server = Server::new();
    let mut app = server.connect();
    app.bind::<wl_seat::WlSeat>()
        .get_keyboard(&app.queue.handle(), ());
    server.nagi.scene.layer_rules =
        crate::config::Config::for_test("rules { layer { rule { focus-on-type-in-overview; } } }")
            .layers;
    assert!(server.nagi.set_overview(Some(true)));
    key(&mut server, 42, KeyState::Pressed);
    app.on_demand(&mut server, Layer::Top, "launcher");
    tap(&mut server, 30);
    app.sync(&mut server);
    assert_eq!(
        app.events.entered_keys.as_deref(),
        Some(42u32.to_ne_bytes().as_slice())
    );
    assert_ne!(app.events.depressed, 0);
    key(&mut server, 42, KeyState::Released);
    app.sync(&mut server);
    assert_eq!(app.events.keys, [30, 30, 42]);
    assert_eq!(app.events.depressed, 0);
}

#[test]
fn overview_launcher_loses_focus_on_unmap_and_exclusive_takeover() {
    let mut server = Server::new();
    let mut peer = server.connect();
    let (surface, _panel) = launcher(&mut server, &mut peer);
    tap(&mut server, 30);
    assert!(matches!(server.nagi.keyboard_root, Some(Target::Layer(_))));
    surface.attach(None, 0, 0);
    surface.commit();
    peer.sync(&mut server);
    assert!(server.nagi.scene.overview.open());
    assert!(server.nagi.keyboard_root_surface().is_none());
    tap(&mut server, 30);
    assert!(server.nagi.keyboard_root_surface().is_none());
    assert!(server.nagi.set_overview(Some(false)));
    let (surface, panel) = launcher(&mut server, &mut peer);
    tap(&mut server, 30);
    panel.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
    surface.commit();
    peer.sync(&mut server);
    assert!(!server.nagi.scene.overview.open());
    assert!(matches!(server.nagi.keyboard_root, Some(Target::Layer(_))));
    panel.set_keyboard_interactivity(KeyboardInteractivity::OnDemand);
    surface.commit();
    peer.sync(&mut server);
    assert!(server.nagi.keyboard_root_surface().is_none());
}

#[test]
fn fullscreen_launcher_keeps_pointer_touch_and_keyboard_in_overview() {
    use crate::protocol::test_support::TouchNotice::*;
    use smithay::backend::input::ButtonState;
    let mut server = Server::new();
    let mut app = server.connect();
    server.nagi.seat.add_touch();
    app.bind::<wl_seat::WlSeat>()
        .get_touch(&app.queue.handle(), ());
    app.editor(&mut server);
    assert!(
        server
            .nagi
            .execute_operation(&crate::operation::Operation::SetWindowMode {
                mode: crate::operation::WindowMode::Cover(crate::window::Mode::Fullscreen),
                state: crate::operation::DesiredState::On
            })
            .applied()
    );
    assert!(server.nagi.scene.fullscreen_for(&server.output));
    let _launcher = launcher(&mut server, &mut app);
    tap(&mut server, 30);
    let root = server.nagi.keyboard_root_surface().unwrap();
    let point = server
        .nagi
        .scene
        .surface_mapping(&root)
        .unwrap()
        .global((24., 24.).into());
    let now = InputTime::now();
    server.nagi.pointer_absolute(now, point);
    for state in [ButtonState::Pressed, ButtonState::Released] {
        server.nagi.pointer_button(0x110, state, now);
    }
    assert!(
        matches!(&server.nagi.input_trigger, Some(crate::input::InputTrigger::Client { target: Target::Layer(s), .. }) if *s == root)
    );
    server.nagi.touch_down(1, 0, point, now);
    server.nagi.touch_up(0, now);
    server.nagi.finish_touch_frame();
    tap(&mut server, 28);
    app.sync(&mut server);
    assert_eq!(app.events.touch, [Down, Up, Frame]);
    assert_eq!(app.events.keys, [30, 30, 28, 28]);
    assert!(server.nagi.scene.overview.open());
    assert_eq!(server.nagi.keyboard_root_surface(), Some(root));
    assert!(server.nagi.set_overview(Some(false)));
    assert!(server.nagi.focused_window().is_some());
}

#[test]
fn projected_layer_only_blocks_the_launcher_inside_its_workspace() {
    let mut server = Server::new();
    let mut app = server.connect();
    server.nagi.scene.layout.options.animation_duration_ms = 0;
    let (surface, panel) = launcher(&mut server, &mut app);
    panel.set_layer(Layer::Background);
    panel.set_anchor(Anchor::Top | Anchor::Left);
    surface.commit();
    app.sync(&mut server);
    let (cover, above) = app.on_demand(&mut server, Layer::Bottom, "cover");
    above.set_anchor(Anchor::Top | Anchor::Left);
    cover.commit();
    app.sync(&mut server);
    tap(&mut server, 30);
    let scene = &server.nagi.scene;
    let root = server.nagi.keyboard_root_surface().unwrap();
    let point = (15., 15.).into();
    assert_eq!(scene.hit(point).unwrap().surface, root);
    panel.set_margin(90, 0, 0, 120);
    surface.commit();
    app.sync(&mut server);
    assert!(server.nagi.scene.hit((135., 105.).into()).is_none());
}

#[test]
fn lower_launcher_menu_is_interactive_only_outside_previews() {
    use smithay::backend::input::ButtonState;
    let mut server = Server::new();
    let mut app = server.connect();
    server.nagi.scene.layout.options.animation_duration_ms = 0;
    app.editor(&mut server);
    let (surface, panel) = launcher(&mut server, &mut app);
    panel.set_layer(Layer::Bottom);
    panel.set_anchor(Anchor::Top | Anchor::Left);
    surface.commit();
    app.sync(&mut server);
    let now = InputTime::now();
    let point = (15., 15.).into();
    let pointer = server.nagi.seat.get_pointer().unwrap();
    server.nagi.pointer_absolute(now, point);
    assert!(pointer.current_focus().is_none());
    tap(&mut server, 30);
    app.sync(&mut server);
    server.nagi.refresh_pointer();
    let root = server.nagi.keyboard_root_surface().unwrap();
    assert_eq!(pointer.current_focus(), Some(root.clone()));
    let role = grab_menu(&mut app, &mut server, &panel);
    let popup = server
        .nagi
        .seat
        .get_keyboard()
        .unwrap()
        .current_focus()
        .unwrap();
    assert_ne!(popup, root);
    let point = server
        .nagi
        .scene
        .surface_mapping(&popup)
        .unwrap()
        .global((15., 15.).into());
    server.nagi.pointer_absolute(now, point);
    assert_eq!(pointer.current_focus(), Some(popup));
    for state in [ButtonState::Pressed, ButtonState::Released] {
        server.nagi.pointer_button(0x110, state, now);
    }
    assert!(server.nagi.popup_grab.is_some());
    role.destroy();
    app.sync(&mut server);
    let bounds = server
        .nagi
        .scene
        .render_candidates_for(&server.output)
        .next()
        .unwrap()
        .bounds;
    let center =
        (bounds.loc.to_f64() + bounds.size.to_f64().to_point().downscale(2.)).to_logical(1.25);
    assert!(server.nagi.scene.overview_hit(center).is_some());
    panel.set_layer(Layer::Background);
    panel.set_margin(center.y as i32 - 16, 0, 0, center.x as i32 - 16);
    surface.commit();
    app.sync(&mut server);
    assert_eq!(server.nagi.keyboard_root_surface(), Some(root));
    assert!(server.nagi.scene.hit(center).is_none());
    panel.set_margin(0, 0, 0, 0);
    surface.commit();
    app.sync(&mut server);
    assert!(server.nagi.scene.hit((15., 15.).into()).is_some());
}

fn grab_menu(app: &mut Peer, server: &mut Server, panel: &ZwlrLayerSurfaceV1) -> XdgPopup {
    let q = app.queue.handle();
    let shell = app.bind::<XdgWmBase>();
    let positioner = shell.create_positioner(&q, ());
    positioner.set_size(128, 64);
    positioner.set_anchor_rect(0, 0, 128, 64);
    let menu = app
        .bind::<wl_compositor::WlCompositor>()
        .create_surface(&q, ());
    let xdg = shell.get_xdg_surface(&menu, &q, ());
    let role = xdg.get_popup(None, &positioner, &q, ());
    panel.get_popup(&role);
    app.events.popup_done = false;
    role.grab(&app.bind(), app.events.press_serial.unwrap());
    menu.commit();
    app.sync(server);
    if !app.events.popup_done {
        menu.attach(Some(&app.buffer()), 0, 0);
        menu.commit();
        app.sync(server);
    }
    role
}

fn activation_token(
    app: &mut Peer,
    server: &mut Server,
    surface: &wl_surface::WlSurface,
) -> String {
    let activation = app.bind::<XdgActivationV1>();
    let grant = Grant::default();
    let token = activation.get_activation_token(&app.queue.handle(), grant.clone());
    token.set_serial(app.events.press_serial.unwrap(), &app.bind());
    token.set_surface(surface);
    token.commit();
    app.sync(server);
    grant.lock().unwrap().take().unwrap()
}

#[test]
fn overview_press_revokes_launcher_grants_even_without_a_client_hit() {
    use smithay::backend::input::ButtonState;
    let mut server = Server::new();
    let mut app = server.connect();
    server.nagi.seat.add_touch();
    let editor = app.editor(&mut server);
    let (surface, _) = launcher(&mut server, &mut app);
    let activation = app.bind::<XdgActivationV1>();
    let now = InputTime::now();
    let outside = (10., 10.).into();
    server.nagi.pointer_absolute(now, outside);
    assert!(server.nagi.scene.hit(outside).is_none());
    for touch in [false, true] {
        tap(&mut server, 30);
        app.sync(&mut server);
        let token = if touch {
            server.nagi.touch_down(1, 0, outside, now);
            activation_token(&mut app, &mut server, &surface)
        } else {
            let token = activation_token(&mut app, &mut server, &surface);
            server.nagi.pointer_button(0x111, ButtonState::Pressed, now);
            token
        };
        activation.activate(token, &editor);
        app.sync(&mut server);
        assert!(server.nagi.scene.overview.open());
        assert!(matches!(server.nagi.keyboard_root, Some(Target::Layer(_))));
        if !touch {
            server
                .nagi
                .pointer_button(0x111, ButtonState::Released, now);
        }
    }
}

#[test]
fn launcher_activation_transfers_the_keyboard_only_for_a_live_grant() {
    for remote in [false, true] {
        let mut server = Server::new();
        let mut app = server.connect();
        let editor = app.editor(&mut server);
        let original = server.nagi.keyboard_root_surface().unwrap();
        let blocker = remote.then(|| app.on_demand(&mut server, Layer::Overlay, "bar"));
        if remote {
            let other = Output::new("other".into(), server.output.physical_properties());
            other.change_current_state(
                server.output.current_mode(),
                None,
                None,
                Some((800, 0).into()),
            );
            server.nagi.attach_secondary_output(&other);
            assert!(
                server
                    .nagi
                    .execute_operation(
                        &crate::operation::Operation::parse(
                            "focus-output",
                            Some("right"),
                            None,
                            None
                        )
                        .unwrap()
                    )
                    .applied()
            );
        }
        let (surface, _panel) = launcher(&mut server, &mut app);
        let activation = app.bind::<XdgActivationV1>();
        if let Some((bar, role)) = blocker {
            tap(&mut server, 30);
            app.sync(&mut server);
            let token = activation_token(&mut app, &mut server, &surface);
            let output = server.nagi.scene.output().cloned();
            let focus = server.nagi.keyboard_root_surface();
            role.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
            bar.commit();
            activation.activate(token.clone(), &editor);
            app.sync(&mut server);
            assert_eq!(server.nagi.scene.output(), output.as_ref());
            assert_eq!(server.nagi.keyboard_root_surface(), focus);
            assert!(server.nagi.scene.overview.open());
            role.destroy();
            activation.activate(token, &editor);
            app.sync(&mut server);
            assert!(server.nagi.scene.overview.open());
        }
        for stale in [true, false] {
            tap(&mut server, 30);
            app.sync(&mut server);
            let token = activation_token(&mut app, &mut server, &surface);
            if stale {
                tap(&mut server, 31);
            }
            activation.activate(token, &editor);
            app.sync(&mut server);
            if stale {
                assert!(server.nagi.scene.overview.open());
                assert!(matches!(server.nagi.keyboard_root, Some(Target::Layer(_))));
            }
        }
        assert!(!server.nagi.scene.overview.open());
        assert_eq!(server.nagi.scene.output(), Some(&server.output));
        assert_eq!(
            server.nagi.seat.get_keyboard().unwrap().current_focus(),
            Some(original)
        );
    }
}

#[test]
fn background_panel_content_only_wakes_its_output_when_shown() {
    let mut server = Server::new();
    let mut peer = server.connect();
    let other = Output::new("other".into(), server.output.physical_properties());
    other.change_current_state(server.output.current_mode(), None, None, None);
    server.nagi.attach_secondary_output(&other);
    let target = server.nagi.scene.output_id(&other).unwrap().clone();
    let q = peer.queue.handle();
    let shell = peer.bind::<ZwlrLayerShellV1>();
    let surface = peer
        .bind::<wl_compositor::WlCompositor>()
        .create_surface(&q, ());
    let panel = shell.get_layer_surface(&surface, None, Layer::Top, "bar".into(), &q, ());
    panel.set_size(128, 64);
    surface.commit();
    peer.sync(&mut server);
    let paint = |server: &mut Server, peer: &mut Peer| {
        surface.attach(Some(&peer.buffer()), 0, 0);
        surface.damage(0, 0, 128, 64);
        surface.commit();
        peer.sync(server);
    };
    paint(&mut server, &mut peer);
    let check = |server: &mut Server, peer: &mut Peer, shown| {
        for output in [&server.output, &other] {
            server
                .nagi
                .finish_frame(std::time::Instant::now(), output, &Default::default(), None);
        }
        paint(server, peer);
        assert_eq!(!server.nagi.scanout_settled(&server.output), shown);
        assert!(server.nagi.scanout_settled(&other));
    };
    check(&mut server, &mut peer, true);
    server.nagi.scene.sync_outputs();
    peer.editor(&mut server);
    assert!(
        server
            .nagi
            .execute_operation(&crate::operation::Operation::SetWindowMode {
                mode: crate::operation::WindowMode::Cover(crate::window::Mode::Fullscreen),
                state: crate::operation::DesiredState::On
            })
            .applied()
    );
    assert!(server.nagi.switch_output(&target));
    // Current policy wins even before the panel has received leave.
    check(&mut server, &mut peer, false);
    panel.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
    surface.commit();
    peer.sync(&mut server);
    check(&mut server, &mut peer, true);
}

#[test]
fn panel_reserves_and_receives_hits_only_on_its_output() {
    let mut server = Server::new();
    let mut peer = server.connect();
    let other = Output::new(
        "other".into(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: String::new(),
            model: String::new(),
            serial_number: String::new(),
        },
    );
    other.change_current_state(
        Some(Mode {
            size: (900, 601).into(),
            refresh: 60_000,
        }),
        None,
        Some(Scale::Fractional(1.5)),
        None,
    );
    other.create_global::<crate::state::Nagi>(&server.display.handle());
    server.nagi.scene.attach_output(&other, false);
    peer.sync(&mut server);
    let q = peer.queue.handle();
    let shell = peer.bind::<ZwlrLayerShellV1>();
    let output = peer.bind::<wl_output::WlOutput>();
    let original = server.nagi.scene.layout.work_area();
    let surface = peer
        .bind::<wl_compositor::WlCompositor>()
        .create_surface(&q, ());
    peer.track_scale(&surface);
    let panel =
        shell.get_layer_surface(&surface, Some(&output), Layer::Top, "panel".into(), &q, ());
    panel.set_anchor(Anchor::Top | Anchor::Left | Anchor::Right);
    panel.set_size(0, 64);
    panel.set_exclusive_zone(64);
    surface.commit();
    peer.sync(&mut server);
    assert_eq!(peer.events.scales.last(), Some(&(surface.clone(), 180)));
    for output in [&server.output, &other] {
        server
            .nagi
            .finish_frame(std::time::Instant::now(), output, &Default::default(), None);
    }
    let epoch = server.nagi.scene.geometry_epoch();
    surface.attach(Some(&peer.buffer()), 0, 0);
    surface.commit();
    peer.sync(&mut server);
    assert!(server.nagi.scanout_settled(&server.output));
    assert!(!server.nagi.scanout_settled(&other));
    assert_eq!(server.nagi.scene.geometry_epoch(), epoch);
    let scene = &mut server.nagi.scene;
    let id = scene.output_id(&other).unwrap().clone();
    let area = scene.layout.stack_for_output(&id).unwrap().work_area();
    assert_eq!(area.loc.y, 64.);
    assert_eq!(area.size.h, 601. / 1.5 - 64.);
    assert_eq!(scene.layout.work_area(), original);
    assert!(scene.hit((300., 32.).into()).is_none());
    let root = scene
        .panels_for(&other, true)
        .next()
        .unwrap()
        .root()
        .clone();
    scene.sync_outputs();
    assert!(scene.surface_visible_on(&root, |output| output == &other));
    assert!(!scene.surface_visible_on(&root, |output| output == &server.output));
    scene.remove_output(&server.output);
    assert!(matches!(
        scene.hit((300., 32.).into()).and_then(|hit| hit.target),
        Some(Target::Layer(_))
    ));
    let rules = crate::config::Config::for_test("rules { layer { rule { opacity 0; } } }").layers;
    let change = scene.layers.reload_for(&other, false, &rules);
    assert!(change.redraw && !change.pointer && !change.keyboard);
    assert!(!scene.surface_visible_on(&root, |_| true));
    assert!(scene.layer_input(&root).is_some());
    let change = scene.layers.reload_for(&other, true, &Default::default());
    assert!(!change.redraw && !change.pointer && !change.keyboard);
    assert!(scene.surface_visible_on(&root, |_| true));
    panel.destroy();
    peer.sync(&mut server);
    server.nagi.scene.sync_outputs();
    assert!(!server.nagi.scene.surface_visible_on(&root, |_| true));
    assert_eq!(server.nagi.scene.layout.work_area().loc.y, 0.);
    assert!(server.nagi.scene.hit((300., 32.).into()).is_none());
}
