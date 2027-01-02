use super::*;

#[test]
fn external_input_method_can_return_keys_without_changing_physical_modifiers() {
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    for name in [
        ZwpInputMethodManagerV2::interface().name,
        ZwpVirtualKeyboardManagerV1::interface().name,
    ] {
        assert!(app.events.globals.contains_key(name));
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
    // Seeing the manager does not authorize another connection to inject keys.
    let other = app.virtual_keyboard(&app.bind());
    other.key(4, 31, 1);
    other.key(5, 31, 0);
    other.modifiers(4, 0, 0, 0);
    app.sync(&mut server);
    assert_eq!(app.events.depressed, 0);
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
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    app.bind::<wl_seat::WlSeat>()
        .get_keyboard(&app.queue.handle(), ());
    app.editor(&mut server);
    let editor = server.nagi.keyboard_root_surface();
    server.nagi.scene.layer_rules =
        Config::for_test("rules { layer { rule { focus-on-type-in-overview; } } }").layers;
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
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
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

#[test]
fn old_modifier_owner_cannot_reset_the_new_editors_snapshot() {
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    let (_, old) = grabbed_editor(&mut server, &mut app, &mut ime);
    old.modifiers(4, 0, 0, 0);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.depressed, 4);
    app.editor(&mut server);
    assert_eq!(bind_snapshot(&mut server, &mut app).1, 0);
    let new = ime.virtual_keyboard(&ime.bind());
    new.modifiers(1, 0, 0, 0);
    old.destroy();
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.depressed, 1);
    assert_eq!(bind_snapshot(&mut server, &mut app).1, 1);
    new.destroy();
    ime.sync(&mut server);
    assert_eq!(bind_snapshot(&mut server, &mut app).1, 0);
}

#[test]
fn late_keyboard_sees_the_editors_keys_and_modifiers_not_the_grabs() {
    use smithay::backend::input::KeyState;
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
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
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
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
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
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
fn removing_a_virtual_keyboard_does_not_expose_a_consumed_physical_hold() {
    use smithay::backend::input::KeyState;
    use wl_keyboard::KeyState::{Pressed, Released};
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    let (grab, keyboard) = grabbed_editor(&mut server, &mut app, &mut ime);
    keyboard.key(1, 30, 1);
    ime.sync(&mut server);
    physical(&mut server, 2, 30, KeyState::Pressed);
    keyboard.destroy();
    ime.sync(&mut server);
    app.editor(&mut server);
    assert_eq!(app.events.key_states, [Pressed, Released]);
    assert_eq!(app.events.entered_keys, Some(vec![]));
    grab.release();
    ime.sync(&mut server);
    physical(&mut server, 3, 30, KeyState::Released);
    app.sync(&mut server);
    assert_eq!(app.events.key_states, [Pressed, Released]);
}

#[test]
fn removing_a_filtered_modifier_clears_the_enter_mask_without_an_orphan_release() {
    use smithay::{
        backend::input::KeyState,
        input::keyboard::{FilterResult, KeyboardSource},
        utils::SERIAL_COUNTER,
    };
    let mut server = Server::new();
    let mut app = server.connect();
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
    let mut server = Server::new();
    let mut app = server.connect();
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

    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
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
    for refocus in [false, true] {
        shared_virtual_press(refocus);
    }
}

fn shared_virtual_press(refocus: bool) {
    use smithay::backend::input::KeyState;
    use wl_keyboard::KeyState::{Pressed, Released};

    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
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
    if refocus {
        // Physical key-up ends inheritance, not delivery to the current focus.
        app.editor(&mut server);
        assert_eq!(app.events.entered_keys, Some(vec![]));
    }
    first.key(6, 30, 0);
    ime.sync(&mut server);
    app.sync(&mut server);
    if refocus {
        assert_eq!(app.events.key_states, [Pressed]);
        first.key(7, 30, 1);
        first.key(8, 30, 0);
        ime.sync(&mut server);
        app.sync(&mut server);
        assert_eq!(app.events.key_states, [Pressed, Pressed, Released]);
    } else {
        assert_eq!(app.events.key_states, [Pressed, Released]);
    }
    app.editor(&mut server);
    assert_eq!(app.events.entered_keys, Some(vec![]));
}

#[test]
fn installing_a_grab_does_not_strand_an_already_delivered_key() {
    use smithay::backend::input::KeyState;
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    app.bind::<wl_seat::WlSeat>()
        .get_keyboard(&app.queue.handle(), ());
    app.editor(&mut server);
    physical(&mut server, 1, 42, KeyState::Pressed);
    let (method, keyboard) = ime.input_method();
    method.grab_keyboard(&ime.queue.handle(), ());
    ime.sync(&mut server);
    physical(&mut server, 2, 42, KeyState::Released);
    app.sync(&mut server);
    assert_eq!(app.events.keys, [42, 42]);
    assert_eq!(app.events.depressed, 0);
    keyboard.key(2, 42, 0);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.keys, [42, 42]);
    assert_eq!(ime.events.grab_modifiers, Some(0));
}

#[test]
fn grab_end_distinguishes_consumed_keys_from_entered_modifiers() {
    use smithay::backend::input::KeyState;
    use wl_keyboard::KeyState::{Pressed, Released};

    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    let (grab, keyboard) = grabbed_editor(&mut server, &mut app, &mut ime);
    physical(&mut server, 1, 42, KeyState::Pressed);
    keyboard.key(1, 42, 1);
    ime.sync(&mut server);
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
    assert_eq!(app.events.keys, [42, 42, 31, 31]);
    assert_eq!(
        app.events.key_states,
        [Pressed, Released, Pressed, Released]
    );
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
fn suspend_invalidates_echoes_after_focus_returns() {
    use smithay::backend::input::KeyState;
    use wl_keyboard::KeyState::{Pressed, Released};

    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    let (_, keyboard) = grabbed_editor(&mut server, &mut app, &mut ime);
    keyboard.key(1, 31, 1);
    ime.sync(&mut server);
    physical(&mut server, 2, 30, KeyState::Pressed);
    server.nagi.suspend_input();
    server.nagi.resume_input();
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

    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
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
    ime.events.grab_modifiers = None;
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
    assert!(ime.events.grab_modifiers.is_none());
    assert!(server.nagi.input_trigger.is_none());
}

#[test]
fn keyboard_removal_after_ungrab_retires_only_authorized_holds() {
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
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
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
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

    // A consumed re-press never reached the editor, even across focus changes.
    app.editor(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.entered_keys, Some(vec![]));
    physical(&mut server, KeyState::Released);
    keyboard.key(3, 30, 0);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.key_states, [Pressed, Released]);
}

#[test]
fn ungrab_preserves_a_returned_physical_hold_shared_with_an_independent_key() {
    use smithay::backend::input::KeyState;
    use wl_keyboard::KeyState::{Pressed, Released};

    for independent_first in [true, false] {
        let mut server = Server::new();
        let mut app = server.connect();
        let mut ime = server.connect();
        let (grab, independent) = grabbed_editor(&mut server, &mut app, &mut ime);
        let echo = ime.virtual_keyboard(&ime.bind());
        if independent_first {
            independent.key(1, 30, 1);
            ime.sync(&mut server);
        }
        physical(&mut server, 2, 30, KeyState::Pressed);
        echo.key(2, 30, 1);
        if !independent_first {
            independent.key(3, 30, 1);
        }
        grab.release();
        ime.sync(&mut server);
        app.sync(&mut server);
        assert_eq!(app.events.key_states, [Pressed]);
        app.editor(&mut server);
        assert_eq!(app.events.entered_keys, Some(30u32.to_ne_bytes().to_vec()));
        physical(&mut server, 4, 30, KeyState::Released);
        app.sync(&mut server);
        assert_eq!(app.events.key_states, [Pressed, Released]);
    }
}

#[test]
fn a_replacement_keyboard_can_only_release_an_orphan_hold_by_echoing_its_up() {
    use smithay::backend::input::KeyState;
    use wl_keyboard::KeyState::{Pressed, Released};

    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    let (_, keyboard) = grabbed_editor(&mut server, &mut app, &mut ime);
    physical(&mut server, 1, 30, KeyState::Pressed);
    keyboard.key(10, 30, 1);
    keyboard.destroy();
    let replacement = ime.virtual_keyboard(&ime.bind());
    replacement.key(2, 30, 0);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.key_states, [Pressed]);
    physical(&mut server, 3, 30, KeyState::Released);
    replacement.key(3, 30, 0);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.key_states, [Pressed, Released]);
}

#[test]
fn physical_and_returned_keys_release_once_in_either_teardown_order() {
    use smithay::backend::input::{KeyState, Keycode};
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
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
fn locally_released_keys_cannot_end_later_physical_holds() {
    use smithay::backend::input::KeyState::{Pressed, Released};
    use wl_keyboard::KeyState as Key;
    for replace in [false, true] {
        let mut server = Server::new();
        let mut app = server.connect();
        let mut ime = server.connect();
        app.bind::<wl_seat::WlSeat>()
            .get_keyboard(&app.queue.handle(), ());
        app.editor(&mut server);
        let (method, keyboard) = ime.input_method();
        method.grab_keyboard(&ime.queue.handle(), ());
        keyboard.key(1, 30, 1);
        ime.sync(&mut server);
        if replace {
            method.grab_keyboard(&ime.queue.handle(), ());
            ime.sync(&mut server);
        } else {
            server.nagi.suspend_input();
            server.nagi.resume_input();
        }
        physical(&mut server, 2, 30, Pressed);
        let fresh = ime.virtual_keyboard(&ime.bind());
        fresh.key(2, 30, 1);
        ime.sync(&mut server);
        app.editor(&mut server);
        assert_eq!(app.events.entered_keys, Some(30u32.to_ne_bytes().to_vec()));
        keyboard.key(3, 30, 0);
        ime.sync(&mut server);
        app.sync(&mut server);
        assert_eq!(
            app.events.key_states,
            [Key::Pressed, Key::Released, Key::Pressed]
        );
        physical(&mut server, 4, 30, Released);
        fresh.key(4, 30, 0);
        keyboard.key(5, 30, 1);
        keyboard.key(6, 30, 0);
        ime.sync(&mut server);
        app.sync(&mut server);
        assert_eq!(
            &app.events.key_states[3..],
            [Key::Released, Key::Pressed, Key::Released]
        );
    }
}

#[test]
fn a_rejected_echo_does_not_create_an_inherited_physical_press() {
    use smithay::backend::input::KeyState::{Pressed, Released};
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    let (_, keyboard) = grabbed_editor(&mut server, &mut app, &mut ime);
    physical(&mut server, 1, 30, Pressed);
    assert!(server.nagi.set_overview(Some(true)));
    keyboard.key(1, 30, 1);
    ime.sync(&mut server);
    assert!(server.nagi.set_overview(Some(false)));
    app.sync(&mut server);
    assert_eq!(app.events.entered_keys, Some(vec![]));
    physical(&mut server, 2, 30, Released);
    keyboard.key(2, 30, 0);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert!(app.events.key_states.is_empty());
    assert!(bind_snapshot(&mut server, &mut app).0.is_empty());
}

#[test]
fn a_rejected_press_cannot_release_a_later_inherited_hold() {
    use smithay::backend::input::KeyState::{Pressed, Released};
    for destroy in [false, true] {
        let mut server = Server::new();
        let mut app = server.connect();
        let mut ime = server.connect();
        let (_, keyboard) = grabbed_editor(&mut server, &mut app, &mut ime);
        server.nagi.set_overview(Some(true));
        keyboard.key(1, 30, 1);
        ime.sync(&mut server);
        server.nagi.set_overview(Some(false));
        physical(&mut server, 2, 30, Pressed);
        let device = ime.virtual_keyboard(&ime.bind());
        device.key(2, 30, 1);
        ime.sync(&mut server);
        app.editor(&mut server);
        assert_eq!(app.events.entered_keys, Some(30u32.to_ne_bytes().to_vec()));
        if destroy {
            keyboard.destroy();
        } else {
            keyboard.key(3, 30, 0);
        }
        ime.sync(&mut server);
        app.sync(&mut server);
        assert_eq!(app.events.keys, [30]);
        physical(&mut server, 4, 30, Released);
        device.key(40, 30, 0);
        ime.sync(&mut server);
        app.sync(&mut server);
        assert_eq!(
            app.events.key_states,
            [
                wl_keyboard::KeyState::Pressed,
                wl_keyboard::KeyState::Released
            ]
        );
    }
}
