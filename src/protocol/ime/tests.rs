mod candidate;
mod keyboard;
mod transactions;

use crate::{
    config::Config,
    protocol::test_support::{Events, Peer, Server, TouchNotice, presented},
};
use smithay::{backend::input::InputTime, output::Output};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    protocol::{wl_compositor, wl_keyboard, wl_seat, wl_subcompositor, wl_surface},
};
use wayland_protocols::{
    wp::text_input::zv3::client::{
        zwp_text_input_manager_v3::ZwpTextInputManagerV3,
        zwp_text_input_v3::{Event as Edit, ZwpTextInputV3},
    },
    xdg::shell::client::xdg_wm_base::XdgWmBase,
};
use wayland_protocols_misc::{
    zwp_input_method_v2::client::{
        zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2,
        zwp_input_method_manager_v2::ZwpInputMethodManagerV2,
    },
    zwp_virtual_keyboard_v1::client::{
        zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
        zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
    },
};

impl Server {
    // Only the renderer result is supplied here. The compositor still owns
    // assigning the primary output, pacing and delivering the wire callback.
    fn draw_popup(&mut self) {
        self.nagi.scene.sync_outputs();
        let (root, _) = self.nagi.scene.input_popup_trees().next().unwrap();
        let states = presented(root);
        self.nagi
            .finish_frame(Instant::now(), &self.output, &states, None);
        assert!(self.nagi.scanout_settled(&self.output));
    }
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
fn input_popup_follows_the_overview_launcher_and_its_capture_policy() {
    use smithay::backend::input::{KeyState, Keycode};
    use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::Layer;

    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    server.nagi.scene.layer_rules = Config::for_test(
        r#"rules { layer {
            rule { match namespace="^launcher$"; focus-on-type-in-overview; block-out-from "capture"; }
        } }"#,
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
    let candidate = server
        .nagi
        .scene
        .input_popup_trees()
        .next()
        .unwrap()
        .0
        .clone();
    assert!(!server.nagi.scene.input_popup_private());

    let _launcher = app.on_demand(&mut server, Layer::Top, "launcher");
    assert!(server.nagi.set_overview(Some(true)));
    assert!(server.nagi.scene.input_popup_trees().next().is_none());
    for state in [KeyState::Pressed, KeyState::Released] {
        server
            .nagi
            .process_keyboard_event(Keycode::from(38u32), state, InputTime::now());
    }
    app.sync(&mut server);
    enable(&mut app, &mut server);
    server.nagi.scene.sync_outputs();
    let scene = &server.nagi.scene;
    let (surface, origin) = scene.input_popup_trees().next().unwrap();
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
    assert!(server.nagi.scene.input_popup_editor().is_none());
    assert!(!server.nagi.scene.input_popup_private());
    enable(&mut app, &mut server);
    assert!(server.nagi.scene.input_popup_editor().is_some());
    assert!(server.nagi.scene.input_popup_trees().next().is_none());
    finish(&mut server);
    assert_eq!(
        server.nagi.scene.input_popup_trees().next().unwrap().0,
        &candidate
    );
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
    assert!(server.nagi.scene.input_popup_trees().next().is_none());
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
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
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
    assert!(server.nagi.scene.input_popup_trees().next().is_none());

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
    let (surface, origin) = server.nagi.scene.input_popup_trees().next().unwrap();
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
    assert!(server.nagi.scene.input_popup_trees().next().is_none());
    popup.attach(Some(&buffer), 0, 0);
    popup.commit();
    ime.sync(&mut server);
    assert!(server.nagi.scene.input_popup_trees().next().is_some());

    text.disable();
    text.commit();
    app.sync(&mut server);
    assert!(server.nagi.scene.input_popup_editor().is_none());
    enable(&mut app, &mut server);
    assert!(server.nagi.scene.input_popup_trees().next().is_some());
    app.editor(&mut server);
    assert!(server.nagi.scene.input_popup_editor().is_none());
    enable(&mut app, &mut server);
    let parent = server.nagi.scene.input_popup_editor().unwrap();
    assert_ne!(parent, &first);
    assert_eq!(
        Some(parent.clone()),
        server.nagi.seat.get_keyboard().unwrap().current_focus()
    );
    role.destroy();
    ime.sync(&mut server);
    assert!(server.nagi.scene.input_popup_trees().next().is_none());
    let replacement = compositor.create_surface(&q, ());
    method.get_input_popup_surface(&replacement, &q, ());
    replacement.attach(Some(&buffer), 0, 0);
    replacement.commit();
    ime.sync(&mut server);
    assert!(server.nagi.scene.input_popup_trees().next().is_some());
    drop(ime);
    server.display.dispatch_clients(&mut server.nagi).unwrap();
    assert!(server.nagi.scene.input_popup_editor().is_none());
}
