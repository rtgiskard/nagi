use crate::{
    protocol::ime::tests::{Events, Peer, Server},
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
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{Anchor, Event, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

delegate_noop!(Events: ignore ZwlrLayerShellV1);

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
    let (mut server, mut peer, _) = Server::new();
    server.nagi.scene.layer_rules = crate::config::Config::for_test(
        r#"layers {
            rule { match layer=background namespace="^wall$"; place-within-backdrop; block-out-from "capture"; }
        }"#,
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
        r#"layers {
            rule { match namespace="^launcher$"; focus-on-type-in-overview; }
        }"#,
    )
    .layers;
    let q = peer.queue.handle();
    peer.bind::<wl_seat::WlSeat>().get_keyboard(&q, ());
    let surface = peer
        .bind::<wl_compositor::WlCompositor>()
        .create_surface(&q, ());
    let panel = peer.bind::<ZwlrLayerShellV1>().get_layer_surface(
        &surface,
        None,
        Layer::Top,
        "launcher".into(),
        &q,
        (),
    );
    panel.set_size(128, 64);
    panel.set_keyboard_interactivity(KeyboardInteractivity::OnDemand);
    surface.commit();
    peer.sync(server);
    surface.attach(Some(&peer.buffer()), 0, 0);
    surface.commit();
    peer.sync(server);
    assert!(server.nagi.set_overview(Some(true)));
    (surface, panel)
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

    let (mut server, mut peer, _) = Server::new();
    peer.editor(&mut server);
    let editor = server.nagi.keyboard_root_surface();
    let (_surface, _panel) = launcher(&mut server, &mut peer);
    server.nagi.keybinds.insert(
        Chord::new(&Default::default(), Key::Symbol(keysyms::KEY_x)),
        Some(crate::action::Action::SetOverview(Some(false))),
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
fn overview_launcher_loses_focus_on_unmap_and_exclusive_takeover() {
    let (mut server, mut peer, _) = Server::new();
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
fn background_panel_content_only_wakes_its_output_when_shown() {
    let (mut server, mut peer, _) = Server::new();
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
    assert!(server.nagi.execute_action(crate::action::Action::SetMode(
        crate::window::Mode::Fullscreen,
        Some(true)
    )));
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
    let (mut server, mut peer, _) = Server::new();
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
    let rules = crate::config::Config::for_test("layers { rule { opacity 0; } }").layers;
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
