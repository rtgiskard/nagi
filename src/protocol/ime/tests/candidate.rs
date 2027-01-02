use super::*;
use crate::protocol::nagi_shell::client::{nagi_control_v1, nagi_shell_v1::NagiShellV1};
use smithay::backend::input::{ButtonState, KeyState, Keycode};
use std::sync::Mutex;
use wayland_client::protocol::wl_pointer;
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::Layer,
    zwlr_layer_surface_v1::{Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};
use wayland_server::Resource as _;

wayland_client::delegate_noop!(Events: ignore NagiShellV1);
wayland_client::delegate_noop!(Events: ignore nagi_control_v1::NagiControlV1);

#[test]
fn caret_updates_are_distinct_per_role_and_activation() {
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    let (method, _) = ime.input_method();
    let q = ime.queue.handle();
    let compositor = ime.bind::<wl_compositor::WlCompositor>();
    let old = method.get_input_popup_surface(&compositor.create_surface(&q, ()), &q, ());
    ime.sync(&mut server);
    app.editor(&mut server);
    let text = app.text_input();
    enable(&text, &mut app, &mut server);
    ime.sync(&mut server);
    let before = ime.events.im_done;
    for width in [0, 0, 3, 3] {
        text.set_cursor_rectangle(8, 8, width, 16);
        text.commit();
    }
    app.sync(&mut server);
    ime.sync(&mut server);
    assert_eq!(ime.events.im_done, before + 4);
    assert_eq!(ime.events.rectangles, [(8, 8, 0, 16), (8, 8, 3, 16)]);
    let next = method.get_input_popup_surface(&compositor.create_surface(&q, ()), &q, ());
    old.destroy();
    ime.sync(&mut server);
    assert!(server.nagi.scene.input_popup_editor().is_some());
    text.enable();
    text.set_cursor_rectangle(8, 8, 3, 16);
    text.commit();
    app.sync(&mut server);
    ime.sync(&mut server);
    assert_eq!(&ime.events.rectangles[2..], &[(8, 8, 3, 16); 2]);
    next.destroy();
    ime.sync(&mut server);
    assert!(server.nagi.scene.input_popup_editor().is_none());
}

#[test]
fn overlapping_candidates_follow_the_caret_and_unmap_independently() {
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    let (method, _) = ime.input_method();
    let q = ime.queue.handle();
    let compositor = ime.bind::<wl_compositor::WlCompositor>();
    let lower = compositor.create_surface(&q, ());
    let upper = compositor.create_surface(&q, ());
    method.get_input_popup_surface(&lower, &q, ());
    let role = method.get_input_popup_surface(&upper, &q, ());
    for surface in [&upper, &lower] {
        attach(&ime, surface);
        surface.commit();
    }
    ime.sync(&mut server);
    let (_, _, text) = panel_editor(&mut app, &mut server);
    enable(&text, &mut app, &mut server);
    server.nagi.scene.sync_outputs();
    let lower_id = lower.id().protocol_id();
    let upper_id = upper.id().protocol_id();
    let stack = |server: &Server| {
        server
            .nagi
            .scene
            .input_popup_trees()
            .map(|(root, origin)| (root.id().protocol_id(), origin))
            .collect::<Vec<_>>()
    };
    let (_, initial) = server.nagi.scene.input_popup_trees().next().unwrap();
    assert_eq!(stack(&server), [(upper_id, initial), (lower_id, initial)]);
    text.set_cursor_rectangle(32, 8, 0, 16);
    text.commit();
    app.sync(&mut server);
    let (_, moved) = server.nagi.scene.input_popup_trees().next().unwrap();
    assert_ne!(moved, initial);
    assert_eq!(stack(&server), [(upper_id, moved), (lower_id, moved)]);

    let point = (moved + smithay::utils::Point::from((4, 4)))
        .to_f64()
        .to_logical(1.25);
    server.nagi.pointer_absolute(InputTime::now(), point);
    let pointer = server.nagi.seat.get_pointer().unwrap();
    let focus = || pointer.current_focus().unwrap().id().protocol_id();
    assert_eq!(focus(), upper_id);
    upper.attach(None, 0, 0);
    upper.commit();
    ime.sync(&mut server);
    server.nagi.refresh_pointer();
    assert_eq!(focus(), lower_id);
    attach(&ime, &upper);
    upper.commit();
    ime.sync(&mut server);
    server.nagi.refresh_pointer();
    assert_eq!(focus(), upper_id);
    role.destroy();
    ime.sync(&mut server);
    server.nagi.refresh_pointer();
    assert_eq!(focus(), lower_id);
    assert_eq!(stack(&server), [(lower_id, moved)]);
    lower.destroy();
    ime.sync(&mut server);
    assert!(stack(&server).is_empty());
}

#[test]
fn assigning_two_candidate_roles_to_one_surface_is_a_protocol_error() {
    let mut server = Server::new();
    let ime = server.connect();
    let (method, _) = ime.input_method();
    let q = ime.queue.handle();
    let popup = ime
        .bind::<wl_compositor::WlCompositor>()
        .create_surface(&q, ());
    method.get_input_popup_surface(&popup, &q, ());
    method.get_input_popup_surface(&popup, &q, ());
    ime.connection.flush().unwrap();
    server.display.dispatch_clients(&mut server.nagi).unwrap();
    server.display.flush_clients().unwrap();
    let _ = ime.queue.prepare_read().unwrap().read();
    let error = ime.connection.protocol_error().unwrap();
    assert_eq!(error.object_id, method.id().protocol_id());
    assert_eq!(error.code, 0);
}

fn candidate(ime: &mut Peer, server: &mut Server) -> [wl_surface::WlSurface; 2] {
    let q = ime.queue.handle();
    let (method, _) = ime.input_method();
    let compositor = ime.bind::<wl_compositor::WlCompositor>();
    let popup = compositor.create_surface(&q, ());
    method.get_input_popup_surface(&popup, &q, ());
    let child = compositor.create_surface(&q, ());
    ime.bind::<wl_subcompositor::WlSubcompositor>()
        .get_subsurface(&child, &popup, &q, ())
        .set_position(48, 0);
    for surface in [&child, &popup] {
        surface.attach(Some(&ime.buffer()), 0, 0);
        surface.commit();
    }
    ime.sync(server);
    [popup, child]
}

fn panel_editor(
    app: &mut Peer,
    server: &mut Server,
) -> (wl_surface::WlSurface, ZwlrLayerSurfaceV1, ZwpTextInputV3) {
    let text =
        app.bind::<ZwpTextInputManagerV3>()
            .get_text_input(&app.bind(), &app.queue.handle(), ());
    let (surface, panel) = app.on_demand(server, Layer::Top, "editor");
    panel.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
    surface.commit();
    app.sync(server);
    (surface, panel, text)
}

fn enable(text: &ZwpTextInputV3, app: &mut Peer, server: &mut Server) {
    text.enable();
    text.set_cursor_rectangle(8, 8, 0, 16);
    text.commit();
    app.sync(server);
}

fn protect(server: &mut Server, private: bool) {
    let scene = &mut server.nagi.scene;
    scene.layer_rules = if private {
        Config::for_test(
            r#"rules { layer {
                rule { match namespace="^editor$"; block-out-from "capture"; }
            } }"#,
        )
    } else {
        Config::default()
    }
    .layers;
    scene
        .layers
        .reload_for(&server.output, false, &scene.layer_rules);
    if scene.input_popup_editor().is_some() {
        assert_eq!(scene.input_popup_private(), private);
    }
}

fn masks(server: &Server) -> [bool; 2] {
    let scene = &server.nagi.scene;
    assert!(!scene.input_popup_private());
    let (root, _) = scene.input_popup_trees().next().unwrap();
    let mut masks = [None; 2];
    smithay::desktop::utils::with_surfaces_surface_tree(root, |surface, states| {
        masks[usize::from(surface != root)] = Some(super::super::private_pixels(states));
    });
    masks.map(Option::unwrap)
}

fn attach(ime: &Peer, surface: &wl_surface::WlSurface) {
    surface.attach(Some(&ime.buffer()), 0, 0);
    surface.damage(0, 0, 128, 64);
}

#[test]
fn private_pixels_can_predate_the_candidate_role() {
    for (private_attach, early_commit) in [(true, false), (true, true), (false, true)] {
        let mut server = Server::new();
        let mut app = server.connect();
        let mut ime = server.connect();
        let q = ime.queue.handle();
        let (method, _) = ime.input_method();
        let compositor = ime.bind::<wl_compositor::WlCompositor>();
        let popup = compositor.create_surface(&q, ());
        let child = compositor.create_surface(&q, ());
        ime.sync(&mut server); // Register the input method before the editor enables it.
        let (_, _, text) = panel_editor(&mut app, &mut server);
        enable(&text, &mut app, &mut server);
        protect(&mut server, private_attach);
        attach(&ime, &popup);
        attach(&ime, &child);
        ime.sync(&mut server);

        protect(&mut server, true);
        if early_commit {
            child.commit();
            popup.commit();
        }
        ime.bind::<wl_subcompositor::WlSubcompositor>()
            .get_subsurface(&child, &popup, &q, ())
            .set_position(48, 0);
        method.get_input_popup_surface(&popup, &q, ());
        ime.sync(&mut server);
        protect(&mut server, false);
        child.commit();
        popup.commit();
        ime.sync(&mut server);
        assert_eq!(masks(&server), [true, true]);

        attach(&ime, &popup);
        popup.commit();
        ime.sync(&mut server);
        assert_eq!(masks(&server), [false, true]);
        attach(&ime, &child);
        child.commit();
        popup.commit();
        ime.sync(&mut server);
        assert_eq!(masks(&server), [false, false]);
    }
}

#[test]
fn parent_commit_classifies_pending_pixels_through_synchronized_subtrees() {
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    let [popup, child] = candidate(&mut ime, &mut server);
    let (_, _, text) = panel_editor(&mut app, &mut server);
    enable(&text, &mut app, &mut server);
    let q = ime.queue.handle();
    let compositor = ime.bind::<wl_compositor::WlCompositor>();
    let nested = compositor.create_surface(&q, ());
    let sibling = compositor.create_surface(&q, ());
    let subs = ime.bind::<wl_subcompositor::WlSubcompositor>();
    subs.get_subsurface(&nested, &child, &q, ()).set_desync();
    subs.get_subsurface(&sibling, &popup, &q, ()).set_desync();
    let surfaces = [&popup, &child, &nested, &sibling];
    for private in [true, false] {
        for surface in [&child, &nested, &sibling] {
            attach(&ime, surface);
        }
        ime.sync(&mut server);
        protect(&mut server, private);
        popup.commit();
        ime.sync(&mut server);
        protect(&mut server, false);
        sibling.commit();
        ime.sync(&mut server);
        let (root, _) = server.nagi.scene.input_popup_trees().next().unwrap();
        let mut masks = [None; 4];
        smithay::desktop::utils::with_surfaces_surface_tree(root, |surface, states| {
            let index = surfaces
                .iter()
                .position(|s| s.id().protocol_id() == surface.id().protocol_id())
                .unwrap();
            masks[index] = Some(super::super::private_pixels(states));
        });
        assert_eq!(masks.map(Option::unwrap), [false, private, private, false]);
    }
}

#[test]
fn private_attachments_survive_commit_while_disabled_and_under_another_editor() {
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    let [popup, child] = candidate(&mut ime, &mut server);
    let (surface, panel, text) = panel_editor(&mut app, &mut server);
    enable(&text, &mut app, &mut server);
    assert_eq!(masks(&server), [false, false]);
    protect(&mut server, true);
    attach(&ime, &popup);
    ime.sync(&mut server);

    text.disable();
    text.commit();
    app.sync(&mut server);
    assert!(server.nagi.scene.input_popup_editor().is_none());
    popup.commit();
    ime.sync(&mut server);

    // Start a separate pending child update: Smithay drains synchronized
    // child state when the parent commits, even without a child commit.
    enable(&text, &mut app, &mut server);
    attach(&ime, &child);
    ime.sync(&mut server);
    panel.set_keyboard_interactivity(KeyboardInteractivity::OnDemand);
    surface.commit();
    app.editor(&mut server);
    enable(&text, &mut app, &mut server);
    assert_eq!(masks(&server), [true, false]);
    child.commit();
    ime.sync(&mut server);
    assert_eq!(masks(&server), [true, false]);
    popup.commit();
    ime.sync(&mut server);
    assert_eq!(masks(&server), [true, true]);
}

#[test]
fn only_the_last_attachment_carries_risk_across_rule_reload() {
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    let [popup, child] = candidate(&mut ime, &mut server);
    let (_, _, text) = panel_editor(&mut app, &mut server);
    enable(&text, &mut app, &mut server);
    protect(&mut server, true);
    attach(&ime, &popup);
    attach(&ime, &child);
    ime.sync(&mut server);
    protect(&mut server, false);
    assert_eq!(masks(&server), [false, false]);
    attach(&ime, &child);
    child.commit();
    popup.commit();
    ime.sync(&mut server);
    assert_eq!(masks(&server), [true, false]);

    protect(&mut server, true);
    attach(&ime, &child);
    ime.sync(&mut server);
    protect(&mut server, false);
    child.attach(None, 0, 0);
    child.commit();
    attach(&ime, &popup);
    popup.commit();
    child.attach(Some(&ime.buffer()), 0, 0);
    child.commit();
    popup.commit();
    ime.sync(&mut server);
    assert_eq!(masks(&server), [false, false]);
}

type Buttons = Arc<Mutex<Vec<wl_pointer::ButtonState>>>;

impl Dispatch<wl_pointer::WlPointer, Buttons> for Events {
    fn event(
        _: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        buttons: &Buttons,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_pointer::Event::Button { state, .. } = event {
            buttons.lock().unwrap().push(state.into_result().unwrap());
        }
    }
}

#[test]
fn overview_dismisses_only_the_menu_grab_without_refocusing_the_editor() {
    enum Entry {
        Shortcut,
        Control,
        Swipe,
    }
    for entry in [Entry::Shortcut, Entry::Control, Entry::Swipe] {
        let mut server = Server::new();
        let mut app = server.connect();
        let q = app.queue.handle();
        server.nagi.seat.add_touch();
        let seat = app.bind::<wl_seat::WlSeat>();
        seat.get_keyboard(&q, ());
        seat.get_touch(&q, ());
        let shell = app.bind::<XdgWmBase>();
        let compositor = app.bind::<wl_compositor::WlCompositor>();
        let root = compositor.create_surface(&q, ());
        let parent = shell.get_xdg_surface(&root, &q, ());
        parent.get_toplevel(&q, ());
        root.commit();
        app.sync(&mut server);
        root.attach(Some(&app.buffer()), 0, 0);
        root.commit();
        app.sync(&mut server);
        let editor = server.nagi.keyboard_root_surface().unwrap();
        let mapping = server.nagi.scene.surface_mapping(&editor).unwrap();
        server
            .nagi
            .touch_down(1, 0, mapping.global((24., 24.).into()), InputTime::now());
        server.nagi.finish_touch_frame();
        physical(&mut server, 1, 30, KeyState::Pressed);
        physical(&mut server, 2, 30, KeyState::Released);
        app.sync(&mut server);
        let positioner = shell.create_positioner(&q, ());
        positioner.set_size(128, 64);
        positioner.set_anchor_rect(0, 0, 128, 64);
        let menu = compositor.create_surface(&q, ());
        let xdg = shell.get_xdg_surface(&menu, &q, ());
        let role = xdg.get_popup(Some(&parent), &positioner, &q, ());
        role.grab(&seat, app.events.press_serial.take().unwrap());
        menu.commit();
        app.sync(&mut server);
        menu.attach(Some(&app.buffer()), 0, 0);
        menu.commit();
        app.sync(&mut server);
        assert!(server.nagi.popup_grab.is_some());
        assert!(!server.nagi.set_overview(Some(true)));
        app.sync(&mut server);
        assert!(!app.events.popup_done);
        server.nagi.touch_up(0, InputTime::now());
        server.nagi.finish_touch_frame();
        app.events.entered_keys = None;
        match entry {
            Entry::Shortcut => {
                physical(&mut server, 3, 125, KeyState::Pressed);
                physical(&mut server, 4, 47, KeyState::Pressed);
                physical(&mut server, 5, 47, KeyState::Released);
                physical(&mut server, 6, 125, KeyState::Released);
            }
            Entry::Control => {
                app.bind_version::<NagiShellV1>(2)
                    .control(&q, ())
                    .set_overview(1, nagi_control_v1::State::On);
                app.connection.flush().unwrap();
                server.nagi.dispatch_wayland(&mut server.display).unwrap();
            }
            Entry::Swipe => assert!(server.nagi.overview_swipe_begin()),
        }
        app.sync(&mut server);
        assert!(app.events.popup_done);
        assert!(app.events.entered_keys.is_none());
        assert!(server.nagi.scene.overview.open());
        assert!(!server.nagi.seat.get_keyboard().unwrap().is_focused());
        assert!(!server.nagi.seat.get_pointer().unwrap().is_grabbed());
    }
}

#[test]
fn suspension_preserves_menu_focus_with_or_without_an_input_method() {
    for connected in [false, true] {
        check_menu_suspension(connected);
    }
}

fn check_menu_suspension(connected: bool) {
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    let method = connected.then(|| ime.input_method().0);
    ime.sync(&mut server);
    let q = app.queue.handle();
    let seat = app.bind::<wl_seat::WlSeat>();
    seat.get_keyboard(&q, ());
    let (root, panel, text) = panel_editor(&mut app, &mut server);
    physical(&mut server, 1, 30, KeyState::Pressed);
    physical(&mut server, 2, 30, KeyState::Released);
    app.sync(&mut server);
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
    role.grab(&seat, app.events.press_serial.take().unwrap());
    menu.commit();
    app.sync(&mut server);
    menu.attach(Some(&app.buffer()), 0, 0);
    menu.commit();
    enable(&text, &mut app, &mut server);
    let keyboard = server.nagi.seat.get_keyboard().unwrap();
    assert_eq!(
        keyboard.current_focus().unwrap().id().protocol_id(),
        menu.id().protocol_id()
    );
    ime.sync(&mut server);
    let old = ime.events.im_done;
    if let Some(method) = &method {
        method.commit_string("menu".into());
    }
    ime.sync(&mut server);
    server.nagi.suspend_input();
    assert_eq!(
        keyboard.current_focus().unwrap().id().protocol_id(),
        menu.id().protocol_id()
    );
    assert!(server.nagi.popup_grab.is_some());
    role.destroy();
    xdg.destroy();
    menu.destroy();
    app.sync(&mut server);
    assert_eq!(
        keyboard.current_focus().unwrap().id().protocol_id(),
        root.id().protocol_id()
    );
    server.nagi.resume_input();
    assert_eq!(
        keyboard.current_focus().unwrap().id().protocol_id(),
        root.id().protocol_id()
    );
    let Some(method) = method else { return };
    method.commit(old);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert!(app.events.edits.is_empty());
    enable(&text, &mut app, &mut server);
    ime.sync(&mut server);
    method.commit_string("root".into());
    method.commit(ime.events.im_done);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert!(
        matches!(app.events.edits.as_slice(), [Edit::CommitString { text: Some(s) }, Edit::Done { .. }] if s == "root")
    );
}

#[test]
fn menu_grab_admits_its_editors_candidates_but_not_the_ime_client() {
    use TouchNotice::{Down, Frame, Up};
    use wl_pointer::ButtonState::{Pressed, Released};

    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    server.nagi.seat.add_touch();
    let buttons = Buttons::default();
    let seat = ime.bind::<wl_seat::WlSeat>();
    seat.get_pointer(&ime.queue.handle(), buttons.clone());
    seat.get_touch(&ime.queue.handle(), ());
    let [popup, child] = candidate(&mut ime, &mut server);
    let q = app.queue.handle();
    let seat = app.bind::<wl_seat::WlSeat>();
    seat.get_keyboard(&q, ());
    let (_, panel, text) = panel_editor(&mut app, &mut server);
    let shell = app.bind::<XdgWmBase>();
    let positioner = shell.create_positioner(&q, ());
    positioner.set_size(128, 64);
    positioner.set_anchor_rect(0, 0, 128, 64);
    let keyboard = server.nagi.seat.get_keyboard().unwrap();
    let pointer = server.nagi.seat.get_pointer().unwrap();
    let time = InputTime::now();
    let mut parent = None;
    for _ in 0..2 {
        for state in [KeyState::Pressed, KeyState::Released] {
            server
                .nagi
                .process_keyboard_event(Keycode::from(38u32), state, time);
        }
        app.sync(&mut server);
        let menu = app
            .bind::<wl_compositor::WlCompositor>()
            .create_surface(&q, ());
        let xdg = shell.get_xdg_surface(&menu, &q, ());
        let role = xdg.get_popup(parent.as_ref(), &positioner, &q, ());
        if parent.is_none() {
            panel.get_popup(&role);
        }
        role.grab(&seat, app.events.press_serial.take().unwrap());
        menu.commit();
        app.sync(&mut server);
        menu.attach(Some(&app.buffer()), 0, 0);
        menu.commit();
        app.sync(&mut server);
        parent = Some(xdg);
        enable(&text, &mut app, &mut server);
        let editor = keyboard.current_focus().unwrap();
        assert_eq!(editor.id().protocol_id(), menu.id().protocol_id());
        let (_, origin) = server.nagi.scene.input_popup_trees().next().unwrap();
        let point = |x| {
            (origin + smithay::utils::Point::from((x, 4)))
                .to_f64()
                .to_logical(1.25)
        };
        server.nagi.pointer_absolute(time, point(4));
        assert_eq!(
            pointer.current_focus().unwrap().id().protocol_id(),
            popup.id().protocol_id()
        );
        server
            .nagi
            .pointer_button(0x110, ButtonState::Pressed, time);
        assert!(server.nagi.input_trigger.is_none());
        server.nagi.pointer_absolute(time, point(80));
        assert_eq!(
            pointer.current_focus().unwrap().id().protocol_id(),
            child.id().protocol_id()
        );
        server
            .nagi
            .pointer_button(0x110, ButtonState::Released, time);
        server.nagi.touch_down(1, 0, point(80), time);
        server.nagi.touch_up(0, time);
        server.nagi.finish_touch_frame();
        ime.sync(&mut server);
        assert_eq!(
            std::mem::take(&mut *buttons.lock().unwrap()),
            [Pressed, Released]
        );
        assert_eq!(std::mem::take(&mut ime.events.touch), [Down, Up, Frame]);
        assert!(server.nagi.input_trigger.is_none());
        assert_eq!(
            server.nagi.popup_grab.as_ref().unwrap().current_grab(),
            Some(editor.clone())
        );
        assert_eq!(keyboard.current_focus(), Some(editor));
    }

    let (other, panel) = ime.on_demand(&mut server, Layer::Overlay, "unrelated");
    panel.set_anchor(Anchor::Top | Anchor::Left);
    other.commit();
    ime.sync(&mut server);
    let outside = (8., 8.).into();
    assert_eq!(
        server
            .nagi
            .scene
            .hit(outside)
            .unwrap()
            .surface
            .id()
            .protocol_id(),
        other.id().protocol_id()
    );
    server.nagi.pointer_absolute(time, outside);
    assert!(pointer.current_focus().is_none());
    server
        .nagi
        .pointer_button(0x110, ButtonState::Pressed, time);
    assert!(server.nagi.popup_grab.is_none());
}
