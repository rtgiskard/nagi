use super::*;
use smithay::backend::input::KeyState::{Pressed, Released};

fn enable(text: &ZwpTextInputV3, app: &mut Peer, ime: &mut Peer, server: &mut Server) -> u32 {
    text.enable();
    text.commit();
    app.sync(server);
    ime.sync(server);
    ime.events.im_done
}

#[test]
fn suspended_input_revokes_text_and_virtual_keys_until_reentry() {
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    app.bind::<wl_seat::WlSeat>()
        .get_keyboard(&app.queue.handle(), ());
    app.editor(&mut server);
    let (method, keyboard) = ime.input_method();
    method.grab_keyboard(&ime.queue.handle(), ());
    ime.sync(&mut server);
    let text = app.text_input();
    let old = enable(&text, &mut app, &mut ime, &mut server);
    method.commit_string("unfinished".into());
    ime.sync(&mut server);
    server.nagi.suspend_input();
    server.nagi.suspend_input();
    text.set_surrounding_text("hidden".into(), 6, 6);
    text.commit();
    app.sync(&mut server);
    keyboard.key(1, 30, 1);
    keyboard.key(2, 30, 0);
    keyboard.modifiers(1, 0, 0, 0);
    method.commit(old);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert!(ime.events.surrounding.is_none());
    assert!(app.events.keys.is_empty());
    assert_eq!(app.events.depressed, 0);
    assert!(app.events.edits.is_empty());
    server.nagi.resume_input();
    app.sync(&mut server);
    let fresh = enable(&text, &mut app, &mut ime, &mut server);
    server.nagi.resume_input();
    method.commit_string("late".into());
    method.commit(old);
    method.commit_string("fresh".into());
    method.commit(fresh);
    keyboard.key(3, 31, 1);
    keyboard.key(4, 31, 0);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.keys, [31, 31]);
    assert!(
        matches!(app.events.edits.as_slice(), [Edit::CommitString { text: Some(s) }, Edit::Done { serial: 3 }] if s == "fresh")
    );
}

#[test]
fn edits_are_atomic_and_do_not_cross_an_activation() {
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    let (method, _) = ime.input_method();
    ime.sync(&mut server);
    let text = app.text_input();
    app.editor(&mut server);
    let first = enable(&text, &mut app, &mut ime, &mut server);
    method.commit_string("unfinished".into());
    method.delete_surrounding_text(1, 2);
    method.set_preedit_string("old".into(), 0, 3);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert!(app.events.edits.is_empty());

    app.editor(&mut server);
    let second = enable(&text, &mut app, &mut ime, &mut server);
    // Even the latest inactive serial (immediately before activate) is stale.
    for old in [first, second - 1] {
        method.commit_string("late".into());
        method.commit(old);
    }
    ime.sync(&mut server);
    app.sync(&mut server);
    assert!(app.events.edits.is_empty());
    text.disable();
    text.commit();
    let third = enable(&text, &mut app, &mut ime, &mut server);
    method.delete_surrounding_text(4, 5);
    method.commit(second);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert!(app.events.edits.is_empty());

    // A caret update advances the method's serial within this activation.
    text.set_cursor_rectangle(4, 8, 1, 10);
    text.commit();
    app.sync(&mut server);
    ime.sync(&mut server);
    assert_ne!(third, ime.events.im_done);
    method.commit_string("superseded".into());
    method.commit_string("valid".into());
    method.commit(third);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert!(
        matches!(app.events.edits.as_slice(), [Edit::CommitString { text: Some(s) }, Edit::Done { serial: 5 }] if s == "valid")
    );
    app.events.edits.clear();
    method.set_preedit_string("next".into(), 0, 4);
    method.commit_string("now".into());
    method.delete_surrounding_text(2, 1);
    method.commit(ime.events.im_done);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert!(matches!(app.events.edits.as_slice(), [
        Edit::DeleteSurroundingText { before_length: 2, after_length: 1 },
        Edit::CommitString { text: Some(s) },
        Edit::PreeditString { text: Some(p), cursor_begin: 0, cursor_end: 4 },
        Edit::Done { serial: 5 }
    ] if s == "now" && p == "next"));
}

#[test]
fn reenable_and_object_replacement_reset_edits_but_not_the_editors_commit_count() {
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    let (method, _) = ime.input_method();
    ime.sync(&mut server);
    app.editor(&mut server);
    let text = app.text_input();
    let first = enable(&text, &mut app, &mut ime, &mut server);
    method.commit_string("pending".into());
    ime.sync(&mut server);
    let second = enable(&text, &mut app, &mut ime, &mut server);
    method.commit(second);
    method.commit_string("late".into());
    method.commit(first);
    method.set_preedit_string("obsolete".into(), 0, 8);
    method.destroy();
    ime.sync(&mut server);
    app.sync(&mut server);
    assert!(matches!(
        app.events.edits.as_slice(),
        [Edit::Done { serial: 2 }]
    ));
    app.events.edits.clear();
    text.commit(); // No input method, but still a commit on this text object.
    app.sync(&mut server);
    let (replacement, _) = ime.input_method();
    ime.sync(&mut server);
    ime.events.im_done = 0;
    let fresh = enable(&text, &mut app, &mut ime, &mut server);
    replacement.commit_string("fresh".into());
    replacement.commit(fresh);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert!(
        matches!(app.events.edits.as_slice(), [Edit::CommitString { text: Some(s) }, Edit::Done { serial: 4 }] if s == "fresh")
    );
}

#[test]
fn reconnecting_an_external_method_drops_uncommitted_text_and_old_grabs() {
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    let (method, _) = ime.input_method();
    method.grab_keyboard(&ime.queue.handle(), ());
    ime.sync(&mut server);
    app.editor(&mut server);
    let text = app.text_input();
    enable(&text, &mut app, &mut ime, &mut server);
    method.commit_string("unfinished".into());
    ime.sync(&mut server);
    drop(method);
    drop(ime);
    app.sync(&mut server);
    let mut replacement = server.connect();
    let (fresh, _) = replacement.input_method();
    fresh.grab_keyboard(&replacement.queue.handle(), ());
    replacement.sync(&mut server);
    let serial = enable(&text, &mut app, &mut replacement, &mut server);
    physical(&mut server, 1, 30, Pressed);
    physical(&mut server, 2, 30, Released);
    fresh.commit(serial);
    fresh.commit_string("fresh".into());
    fresh.commit(serial);
    replacement.sync(&mut server);
    app.sync(&mut server);
    assert!(matches!(
        replacement.events.grab_keys.as_slice(),
        [(_, 30, _), (_, 30, _)]
    ));
    assert!(
        matches!(app.events.edits.as_slice(), [Edit::Done { .. }, Edit::CommitString { text: Some(s) }, Edit::Done { .. }] if s == "fresh")
    );
}

#[test]
fn an_input_method_joining_during_suspension_waits_for_a_fresh_enable() {
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    app.bind::<wl_seat::WlSeat>()
        .get_keyboard(&app.queue.handle(), ());
    app.editor(&mut server);
    let keyboard = server.nagi.seat.get_keyboard().unwrap();
    let focus = keyboard.current_focus().unwrap();
    server.nagi.suspend_input();
    assert_eq!(keyboard.current_focus().as_ref(), Some(&focus));
    let (method, virtual_keyboard) = ime.input_method();
    method.grab_keyboard(&ime.queue.handle(), ());
    virtual_keyboard.key(1, 30, 1);
    virtual_keyboard.key(2, 30, 0);
    ime.sync(&mut server);
    let text = app.text_input();
    text.enable();
    text.set_surrounding_text("hidden".into(), 6, 6);
    text.commit();
    app.sync(&mut server);
    ime.sync(&mut server);
    assert!(ime.events.surrounding.is_none());
    assert!(app.events.keys.is_empty());
    server.nagi.resume_input();
    ime.sync(&mut server);
    assert_eq!(ime.events.im_done, 0);
    assert_ne!(enable(&text, &mut app, &mut ime, &mut server), 0);
}

#[test]
fn replacing_a_grab_retires_its_keys_and_keeps_new_key_serials_independent_of_text() {
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    app.bind::<wl_seat::WlSeat>()
        .get_keyboard(&app.queue.handle(), ());
    app.editor(&mut server);
    let (method, keyboard) = ime.input_method();
    let old = method.grab_keyboard(&ime.queue.handle(), ());
    keyboard.key(1, 30, 1);
    ime.sync(&mut server);
    let text = app.text_input();
    enable(&text, &mut app, &mut ime, &mut server);
    let new = method.grab_keyboard(&ime.queue.handle(), ());
    keyboard.key(2, 31, 1);
    old.release();
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.keys, [30, 30, 31]);
    physical(&mut server, 3, 32, Pressed);
    physical(&mut server, 4, 32, Released);
    ime.sync(&mut server);
    let id = new.id().protocol_id();
    assert!(
        matches!(ime.events.grab_keys.as_slice(), [(a, 32, down), (b, 32, up)] if *a == id && *b == id && down != up)
    );
    new.release();
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.keys, [30, 30, 31, 31]);
}

#[test]
fn virtual_presses_need_a_target_but_releases_can_close_an_old_hold_without_one() {
    let mut server = Server::new();
    let mut app = server.connect();
    let mut ime = server.connect();
    let (_, keyboard) = grabbed_editor(&mut server, &mut app, &mut ime);
    keyboard.key(1, 30, 1);
    ime.sync(&mut server);
    assert!(server.nagi.set_overview(Some(true)));
    keyboard.key(2, 30, 0);
    keyboard.key(3, 31, 1);
    ime.sync(&mut server);
    app.events.entered_keys = None;
    assert!(server.nagi.set_overview(Some(false)));
    keyboard.key(4, 31, 0);
    ime.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(app.events.entered_keys, Some(vec![]));
    assert_eq!(app.events.keys, [30]);
}
