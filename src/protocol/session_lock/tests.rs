use super::*;
use crate::protocol::test_support::{Events, Peer, Server, TouchNotice};
use smithay::{
    backend::input::{ButtonState, InputTime, KeyState, Keycode},
    output::{Mode, PhysicalProperties, Scale, Subpixel},
    reexports::rustix::{
        fs::{MemfdFlags, ftruncate, memfd_create},
        net::{Shutdown, shutdown},
    },
};
use std::{
    os::fd::AsFd,
    sync::{Arc, Mutex},
};
use wayland_client::{
    Connection, Dispatch, QueueHandle, delegate_noop,
    protocol::{wl_compositor, wl_output, wl_seat, wl_shm, wl_subcompositor},
};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1::ExtSessionLockManagerV1,
    ext_session_lock_surface_v1::{self as role, ExtSessionLockSurfaceV1},
    ext_session_lock_v1::{self as lock, ExtSessionLockV1 as ClientLock},
};

delegate_noop!(Events: ignore ExtSessionLockManagerV1);
delegate_noop!(Events: ignore wl_output::WlOutput);

type Replies = Arc<Mutex<Vec<lock::Event>>>;

impl Dispatch<ClientLock, Replies> for Events {
    fn event(
        _: &mut Self,
        _: &ClientLock,
        event: lock::Event,
        replies: &Replies,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        replies.lock().unwrap().push(event);
    }
}

type Sizes = Arc<Mutex<Vec<(u32, u32)>>>;
impl Dispatch<ExtSessionLockSurfaceV1, Sizes> for Events {
    fn event(
        _: &mut Self,
        surface: &ExtSessionLockSurfaceV1,
        event: role::Event,
        sizes: &Sizes,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let role::Event::Configure {
            serial,
            width,
            height,
        } = event
        {
            sizes.lock().unwrap().push((width, height));
            surface.ack_configure(serial);
        }
    }
}

fn lock(peer: &mut Peer, server: &mut Server) -> (ClientLock, Replies) {
    let replies = Replies::default();
    let manager = peer.bind::<ExtSessionLockManagerV1>();
    let lock = manager.lock(&peer.queue.handle(), replies.clone());
    peer.sync(server);
    (lock, replies)
}

fn present(server: &mut Server, output: &Output) {
    let request = server.nagi.session_lock.frame_request(output).unwrap();
    server.nagi.session_lock.presented(output, request);
    server.nagi.refresh_session_lock();
}

#[test]
fn lock_tree_prefers_its_own_output_before_the_first_buffer() {
    let mut server = Server::new();
    let mut peer = server.connect();
    let other = Output::new("second".into(), server.output.physical_properties());
    other.change_current_state(
        server.output.current_mode(),
        None,
        Some(Scale::Fractional(1.5)),
        None,
    );
    other.create_global::<Nagi>(&server.display.handle());
    server.nagi.attach_secondary_output(&other);
    let (lock, _) = lock(&mut peer, &mut server);
    let q = peer.queue.handle();
    let compositor = peer.bind::<wl_compositor::WlCompositor>();
    let root = compositor.create_surface(&q, ());
    peer.track_scale(&root);
    let sizes = Sizes::default();
    lock.get_lock_surface(&root, &peer.bind(), &q, sizes.clone());
    let sub = peer.bind::<wl_subcompositor::WlSubcompositor>();
    let child = compositor.create_surface(&q, ());
    sub.get_subsurface(&child, &root, &q, ());
    peer.track_scale(&child);
    let early = compositor.create_surface(&q, ());
    peer.track_scale(&early);
    sub.get_subsurface(&early, &root, &q, ());
    peer.sync(&mut server);
    assert_eq!(*sizes.lock().unwrap(), [(667, 500)]);
    let scales = |peer: &Peer, surface: &_| {
        peer.events
            .scales
            .iter()
            .filter_map(|(s, scale)| (s == surface).then_some(*scale))
            .collect::<Vec<_>>()
    };
    assert_eq!(scales(&peer, &root), [150, 180]);
    assert_eq!(scales(&peer, &child), [180]);
    assert_eq!(scales(&peer, &early), [150, 180]);
    peer.events.scales.clear();
    other.change_current_state(None, None, Some(Scale::Fractional(1.75)), None);
    server.nagi.configure_lock_output(&other);
    server.nagi.attach_secondary_output(&other);
    peer.sync(&mut server);
    for surface in [&root, &child, &early] {
        assert_eq!(scales(&peer, surface), [210]);
    }
    peer.events.scales.clear();
    server
        .output
        .change_current_state(None, None, Some(Scale::Fractional(2.0)), None);
    server.nagi.set_output(&server.output);
    peer.sync(&mut server);
    assert!(peer.events.scales.is_empty());
}

#[test]
fn only_matching_presentations_on_all_live_outputs_confirm_a_lock() {
    let mut server = Server::new();
    let mut peer = server.connect();
    let primary = server.output.clone();
    let secondary = Output::new(
        "second".into(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: String::new(),
            model: String::new(),
            serial_number: String::new(),
        },
    );
    secondary.change_current_state(primary.current_mode(), None, None, None);
    server.nagi.scene.attach_output(&secondary, false);
    let (aborted, _) = lock(&mut peer, &mut server);
    let late = server.nagi.session_lock.frame_request(&primary).unwrap();
    aborted.destroy();
    peer.sync(&mut server);
    assert!(!server.nagi.session_lock_active());
    let (current, replies) = lock(&mut peer, &mut server);
    let (_, rejected) = lock(&mut peer, &mut server);
    assert!(matches!(
        &rejected.lock().unwrap()[..],
        [lock::Event::Finished]
    ));
    server.nagi.session_lock.presented(&primary, late);
    present(&mut server, &secondary);
    peer.sync(&mut server);
    assert!(replies.lock().unwrap().is_empty());
    present(&mut server, &primary);
    peer.sync(&mut server);
    assert!(matches!(
        &replies.lock().unwrap()[..],
        [lock::Event::Locked]
    ));
    current.unlock_and_destroy();
    peer.sync(&mut server);
    assert!(!server.nagi.session_lock_active());
}

#[test]
fn owner_loss_cancels_only_unconfirmed_requests() {
    for confirmed in [false, true] {
        let mut server = Server::new();
        let mut peer = server.connect();
        let mut other = server.connect();
        let primary = server.output.clone();
        let (owner, _) = lock(&mut peer, &mut server);
        if confirmed {
            present(&mut server, &primary);
        }
        // Signal EOF even if another thread forked with a copy of the fd.
        shutdown(&peer.connection, Shutdown::Both).unwrap();
        drop(owner);
        drop(peer);
        server.display.dispatch_clients(&mut server.nagi).unwrap();
        server.nagi.refresh_session_lock();
        assert_eq!(server.nagi.session_lock_active(), confirmed);
        if confirmed {
            let (_, rejected) = lock(&mut other, &mut server);
            assert!(matches!(
                &rejected.lock().unwrap()[..],
                [lock::Event::Finished]
            ));
            assert!(server.nagi.lock_input_surface().is_none());
        }
    }
}

#[test]
fn only_the_lockers_cursor_receives_frames_during_lock() {
    use smithay::input::pointer::CursorImageStatus;
    use wayland_client::Proxy;
    let mut server = Server::new();
    let mut peer = server.connect();
    let mut other = server.connect();
    let output = server.output.clone();
    output.create_global::<Nagi>(&server.display.handle());
    peer.sync(&mut server);
    other.editor(&mut server);
    let desktop_client = server
        .nagi
        .seat
        .get_keyboard()
        .unwrap()
        .current_focus()
        .unwrap()
        .client()
        .unwrap();
    let (lock, _) = lock(&mut peer, &mut server);
    let q = peer.queue.handle();
    let root = peer
        .bind::<wl_compositor::WlCompositor>()
        .create_surface(&q, ());
    lock.get_lock_surface(
        &root,
        &peer.bind::<wl_output::WlOutput>(),
        &q,
        Sizes::default(),
    );
    peer.sync(&mut server);
    present(&mut server, &output);
    let locker = server.nagi.session_lock_surface(&output).unwrap().clone();
    let lock_client = locker.wl_surface().client().unwrap();
    for (peer, client, expected) in [(&mut other, desktop_client, 0), (&mut peer, lock_client, 1)] {
        let q = peer.queue.handle();
        let cursor = peer
            .bind::<wl_compositor::WlCompositor>()
            .create_surface(&q, ());
        cursor.attach(Some(&peer.buffer()), 0, 0);
        cursor.frame(&q, true);
        cursor.commit();
        peer.sync(&mut server);
        let surface = client
            .object_from_protocol_id::<WlSurface>(
                &server.display.handle(),
                cursor.id().protocol_id(),
            )
            .unwrap();
        server
            .nagi
            .scene
            .set_cursor_tree(Some((&surface, Default::default())));
        let states = crate::protocol::test_support::presented(&surface);
        let (_, pending) = crate::protocol::presentation::collect_feedback(
            &mut server.nagi.scene,
            &output,
            &states,
            &CursorImageStatus::Surface(surface),
            true,
            Some(&locker),
        );
        assert!(pending);
        server.nagi.send_callbacks(&output);
        peer.sync(&mut server);
        assert_eq!(peer.events.frames, expected);
    }
}

#[test]
fn destroying_the_lock_role_retires_input_before_its_replacement() {
    let mut server = Server::new();
    let mut peer = server.connect();
    server.nagi.seat.add_touch();
    let primary = server.output.clone();
    primary.change_current_state(
        Some(Mode {
            size: (128, 64).into(),
            refresh: 60_000,
        }),
        None,
        Some(smithay::output::Scale::Integer(1)),
        None,
    );
    server.nagi.set_output(&primary);
    primary.create_global::<Nagi>(&server.display.handle());
    peer.sync(&mut server);
    let q = peer.queue.handle();
    peer.bind::<wl_seat::WlSeat>().get_touch(&q, ());
    let (lock, _) = lock(&mut peer, &mut server);
    let root = peer
        .bind::<wl_compositor::WlCompositor>()
        .create_surface(&q, ());
    let role = lock.get_lock_surface(
        &root,
        &peer.bind::<wl_output::WlOutput>(),
        &q,
        Sizes::default(),
    );
    peer.sync(&mut server);
    root.attach(Some(&peer.buffer()), 0, 0);
    root.commit();
    peer.sync(&mut server);
    present(&mut server, &primary);
    use TouchNotice::{Cancel, Down, Frame};
    server
        .nagi
        .touch_down(1, 0, (10., 10.).into(), InputTime::now());
    server
        .nagi
        .touch_down(1, 1, (30., 30.).into(), InputTime::now());
    server.nagi.finish_touch_frame();
    peer.sync(&mut server);
    assert_eq!(peer.events.touch, [Down, Down, Frame]);

    peer.bind::<wl_seat::WlSeat>().get_keyboard(&q, ());
    peer.sync(&mut server);
    let keyboard = server.nagi.seat.get_keyboard().unwrap();
    let pointer = server.nagi.seat.get_pointer().unwrap();
    let code = Keycode::from(38u32);
    server
        .nagi
        .lock_key(code, KeyState::Pressed, InputTime::now());
    server
        .nagi
        .lock_button(0x110, ButtonState::Pressed, InputTime::now());
    peer.sync(&mut server);
    assert_eq!(peer.events.keys, [30]);
    assert!(pointer.is_grabbed());
    assert_eq!(pointer.current_focus(), server.nagi.lock_input_surface());

    role.destroy();
    peer.sync(&mut server);
    server.nagi.refresh_session_lock();
    assert!(!keyboard.pressed_keys().contains(&code));
    assert!(!pointer.is_grabbed());
    assert!(pointer.current_focus().is_none());
    server
        .nagi
        .touch_motion(0, (20., 20.).into(), InputTime::now());
    server.nagi.touch_up(0, InputTime::now());
    server.nagi.touch_up(1, InputTime::now());
    server
        .nagi
        .touch_down(1, 0, (10., 10.).into(), InputTime::now());
    server.nagi.finish_touch_frame();
    peer.bind::<wl_seat::WlSeat>().get_touch(&q, ());
    peer.sync(&mut server);
    assert_eq!(peer.events.touch, [Down, Down, Frame, Cancel]);

    let compositor = peer.bind::<wl_compositor::WlCompositor>();
    let other = Output::new("other".into(), primary.physical_properties());
    other.change_current_state(primary.current_mode(), None, None, None);
    server.nagi.attach_secondary_output(&other);
    let replacement = compositor.create_surface(&q, ());
    let replacement_role = lock.get_lock_surface(
        &replacement,
        &peer.bind::<wl_output::WlOutput>(),
        &q,
        Sizes::default(),
    );
    peer.sync(&mut server);
    for output in [&primary, &other] {
        server
            .nagi
            .finish_frame(std::time::Instant::now(), output, &Default::default(), None);
    }
    replacement.attach(Some(&peer.buffer()), 0, 0);
    replacement.commit();
    peer.sync(&mut server);
    assert!(!server.nagi.scanout_settled(&primary));
    assert!(server.nagi.scanout_settled(&other));
    server.nagi.refresh_session_lock();
    let target = server.nagi.lock_input_surface().unwrap();
    assert_eq!(keyboard.current_focus(), Some(target.clone()));
    // refresh_session_lock establishes pointer focus without requiring motion.
    assert_eq!(pointer.current_focus(), Some(target));
    peer.sync(&mut server);
    peer.events.keys.clear();
    server
        .nagi
        .lock_key(code, KeyState::Released, InputTime::now());
    server
        .nagi
        .lock_button(0x110, ButtonState::Released, InputTime::now());
    for state in [KeyState::Pressed, KeyState::Released] {
        server.nagi.lock_key(code, state, InputTime::now());
    }
    peer.sync(&mut server);
    assert_eq!(peer.events.keys, [30, 30]);
    replacement_role.destroy();
}

#[test]
fn locking_during_dispatch_does_not_release_a_consumed_shortcut_to_the_editor() {
    let mut server = Server::new();
    let mut app = server.connect();
    let mut locker = server.connect();
    app.bind::<wl_seat::WlSeat>()
        .get_keyboard(&app.queue.handle(), ());
    app.editor(&mut server);
    // Super+Left is consumed by the compositor; only Super reached the editor.
    for code in [125u32, 105] {
        server.nagi.process_keyboard_event(
            Keycode::from(code + 8),
            KeyState::Pressed,
            InputTime::now(),
        );
    }
    app.sync(&mut server);
    assert_eq!(app.events.keys, [125]);

    server.nagi.deferred_focus = Some(Default::default());
    let (_lock, _) = lock(&mut locker, &mut server);
    let pending = server.nagi.deferred_focus.take().unwrap();
    if let Some(serial) = pending.keyboard {
        server.nagi.restore_keyboard_root(serial);
    }
    app.sync(&mut server);
    assert!(!app.events.keys.contains(&105));
    let keyboard = server.nagi.seat.get_keyboard().unwrap();
    assert!(keyboard.current_focus().is_none());
    assert!(keyboard.pressed_keys().is_empty());
}

#[test]
fn locker_needs_a_committed_buffer_and_never_shares_keys_with_the_editor() {
    for (replace, suspended) in [(false, false), (true, false), (true, true)] {
        check_locker(replace, suspended);
    }
}

fn check_locker(replace: bool, suspended: bool) {
    let mut server = Server::new();
    let mut app = server.connect();
    let mut peer = server.connect();
    let primary = server.output.clone();
    primary.create_global::<Nagi>(&server.display.handle());
    peer.sync(&mut server);
    app.bind::<wl_seat::WlSeat>()
        .get_keyboard(&app.queue.handle(), ());
    app.editor(&mut server);
    let editor = server.nagi.focused_window().unwrap();
    let q = peer.queue.handle();
    peer.bind::<wl_seat::WlSeat>().get_keyboard(&q, ());
    let (method, keyboard) = peer.input_method();
    method.grab_keyboard(&q, ());
    keyboard.key(1, 31, 1);
    peer.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(std::mem::take(&mut app.events.keys), [31]);
    let (lock, _) = lock(&mut peer, &mut server);
    let root = peer
        .bind::<wl_compositor::WlCompositor>()
        .create_surface(&q, ());
    let sizes = Sizes::default();
    let role = lock.get_lock_surface(
        &root,
        &peer.bind::<wl_output::WlOutput>(),
        &q,
        sizes.clone(),
    );
    peer.sync(&mut server);
    peer.sync(&mut server);
    assert_eq!(*sizes.lock().unwrap(), [(800, 600)]);
    present(&mut server, &primary);
    let code = Keycode::from(38u32);
    server
        .nagi
        .lock_key(code, KeyState::Pressed, InputTime::now());
    assert!(
        server
            .nagi
            .seat
            .get_keyboard()
            .unwrap()
            .current_focus()
            .is_none()
    );
    let file = memfd_create("lock", MemfdFlags::CLOEXEC).unwrap();
    ftruncate(&file, 800 * 600 * 4).unwrap();
    let pool = peer
        .bind::<wl_shm::WlShm>()
        .create_pool(file.as_fd(), 800 * 600 * 4, &q, ());
    let buffer = pool.create_buffer(0, 800, 600, 3200, wl_shm::Format::Xrgb8888, &q, ());
    root.attach(Some(&buffer), 0, 0);
    root.commit();
    peer.sync(&mut server);
    server.nagi.refresh_session_lock();
    let text = peer.text_input();
    peer.sync(&mut server);
    let before = peer.events.im_done;
    text.enable();
    text.set_surrounding_text("locker".into(), 6, 6);
    text.commit();
    peer.sync(&mut server);
    assert_eq!(peer.events.im_done, before);
    assert!(peer.events.surrounding.is_none());
    method.commit_string("desktop".into());
    method.commit(peer.events.im_done);
    peer.sync(&mut server);
    assert!(peer.events.edits.is_empty());
    for state in [KeyState::Pressed, KeyState::Released] {
        server.nagi.lock_key(code, state, InputTime::now());
    }
    let mode = Mode {
        size: (1250, 750).into(),
        refresh: 60_000,
    };
    primary.change_current_state(Some(mode), None, None, None);
    server.nagi.configure_lock_output(&primary);
    peer.sync(&mut server);
    app.sync(&mut server);
    assert_eq!(*sizes.lock().unwrap(), [(800, 600), (1000, 600)]);
    assert_eq!(peer.events.entered_keys, Some(Vec::new()));
    assert_eq!(peer.events.keys, [30, 30]);
    assert!(app.events.keys.is_empty());
    // A new grab receives an initial snapshot even without a physical edge.
    let shift = Keycode::from(50u32);
    server
        .nagi
        .lock_key(shift, KeyState::Pressed, InputTime::now());
    for state in [KeyState::Pressed, KeyState::Released] {
        server
            .nagi
            .lock_key(Keycode::from(66u32), state, InputTime::now());
    }
    let locked = server
        .nagi
        .seat
        .get_keyboard()
        .unwrap()
        .modifier_state()
        .serialized
        .locked;
    assert_ne!(locked, 0);
    peer.events.grab_modifiers = None;
    peer.events.grab_locked = None;
    if replace {
        method.grab_keyboard(&q, ());
    }
    peer.sync(&mut server);
    assert_ne!(peer.events.depressed, 0);
    assert_eq!(peer.events.grab_modifiers, replace.then_some(0));
    assert_eq!(peer.events.grab_locked, replace.then_some(0));
    server
        .nagi
        .lock_key(shift, KeyState::Released, InputTime::now());
    role.destroy();
    peer.sync(&mut server);
    // A nested redraw or resize can run before the next dispatch boundary.
    assert!(server.nagi.session_lock_surface(&primary).is_none());
    primary.change_current_state(
        Some(Mode {
            size: (1000, 750).into(),
            ..mode
        }),
        None,
        None,
        None,
    );
    server.nagi.configure_lock_output(&primary);
    server.nagi.refresh_session_lock();
    assert!(server.nagi.session_lock_surface(&primary).is_none());
    assert!(
        server
            .nagi
            .seat
            .get_keyboard()
            .unwrap()
            .current_focus()
            .is_none()
    );
    if suspended {
        server.nagi.suspend_input();
        server.nagi.resume_input();
        peer.sync(&mut server);
        assert_eq!(peer.events.grab_locked, Some(0));
        server.nagi.suspend_input();
    }
    lock.unlock_and_destroy();
    peer.sync(&mut server);
    if suspended {
        assert_eq!(peer.events.grab_locked, Some(0));
        server.nagi.resume_input();
        peer.sync(&mut server);
    }
    assert_eq!(peer.events.grab_locked, Some(locked));
    assert_eq!(peer.events.grab_modifiers, Some(0));
    assert_eq!(server.nagi.focused_window(), Some(editor));
    let desktop = app.text_input();
    desktop.enable();
    desktop.set_surrounding_text("editor".into(), 6, 6);
    desktop.commit();
    app.sync(&mut server);
    peer.sync(&mut server);
    assert_eq!(peer.events.surrounding.as_deref(), Some("editor"));
}
