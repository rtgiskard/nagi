use crate::protocol::test_support::{Events, Peer, Server};
use smithay::{
    backend::input::{InputTime, KeyState, Keycode},
    input::pointer::RelativeMotionEvent,
    utils::Point,
};
use std::sync::{Arc, Mutex};
use wayland_client::{
    Connection, Dispatch, QueueHandle, delegate_noop,
    protocol::{
        wl_compositor::WlCompositor, wl_data_device, wl_data_device_manager::WlDataDeviceManager,
        wl_pointer, wl_seat::WlSeat, wl_subcompositor::WlSubcompositor,
    },
};
use wayland_protocols::wp::{
    keyboard_shortcuts_inhibit::zv1::client::{
        zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1 as Inhibitors,
        zwp_keyboard_shortcuts_inhibitor_v1 as inhibitor,
    },
    pointer_constraints::zv1::client::{
        zwp_confined_pointer_v1 as confined, zwp_locked_pointer_v1 as locked,
        zwp_pointer_constraints_v1::{Lifetime, ZwpPointerConstraintsV1 as Constraints},
    },
    relative_pointer::zv1::client::{
        zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1 as RelativePointers,
        zwp_relative_pointer_v1 as relative,
    },
};

delegate_noop!(Events: ignore Inhibitors);
delegate_noop!(Events: ignore Constraints);
delegate_noop!(Events: ignore RelativePointers);

#[derive(Debug, PartialEq)]
enum Notice {
    Locked,
    Unlocked,
    Confined,
    Unconfined,
    Motion(f64, f64),
    Press(u32),
    Release,
    DragEnter,
    Dropped,
    DragLeave,
    Relative(f64, f64, f64, f64),
    Active,
    Inactive,
}

use Notice::*;

#[derive(Clone, Default)]
struct Trace(Arc<Mutex<Vec<Notice>>>);

impl Trace {
    fn read(&self, app: &mut Peer, server: &mut Server) -> Vec<Notice> {
        app.sync(server);
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

macro_rules! observe {
    ($object:ty, $($pat:pat => $value:expr),+ $(,)?) => {
        impl Dispatch<$object, Trace> for Events {
            fn event(
                _: &mut Self,
                _: &$object,
                event: <$object as wayland_client::Proxy>::Event,
                trace: &Trace,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                let notice = match event {
                    $($pat => $value,)+
                    _ => return,
                };
                trace.0.lock().unwrap().push(notice);
            }
        }
    };
}

observe!(locked::ZwpLockedPointerV1,
    locked::Event::Locked => Locked,
    locked::Event::Unlocked => Unlocked,
);
observe!(confined::ZwpConfinedPointerV1,
    confined::Event::Confined => Confined,
    confined::Event::Unconfined => Unconfined,
);
observe!(inhibitor::ZwpKeyboardShortcutsInhibitorV1,
    inhibitor::Event::Active => Active,
    inhibitor::Event::Inactive => Inactive,
);
observe!(wl_pointer::WlPointer,
    wl_pointer::Event::Button { serial, state: wayland_client::WEnum::Value(wl_pointer::ButtonState::Pressed), .. } => Press(serial),
    wl_pointer::Event::Button { .. } => Release,
    wl_pointer::Event::Motion { surface_x, surface_y, .. } => Motion(surface_x, surface_y),
);
observe!(wl_data_device::WlDataDevice,
    wl_data_device::Event::Enter { .. } => DragEnter,
    wl_data_device::Event::Drop => Dropped,
    wl_data_device::Event::Leave => DragLeave,
);
observe!(relative::ZwpRelativePointerV1,
    relative::Event::RelativeMotion { dx, dy, dx_unaccel, dy_unaccel, .. } =>
        Relative(dx, dy, dx_unaccel, dy_unaccel),
);

fn mapping(server: &Server) -> crate::scene::SurfaceMapping {
    let root = server
        .nagi
        .seat
        .get_keyboard()
        .unwrap()
        .current_focus()
        .unwrap();
    server.nagi.scene.surface_mapping(&root).unwrap()
}

#[test]
fn drag_uses_only_its_own_live_chord_and_rejected_starts_do_not_claim_the_icon() {
    use smithay::backend::input::ButtonState::{Pressed, Released};
    let mut server = Server::new();
    let mut app = server.connect();
    let trace = Trace::default();
    let q = app.queue.handle();
    let seat = app.bind::<WlSeat>();
    seat.get_pointer(&q, trace.clone());
    let data = app
        .bind::<WlDataDeviceManager>()
        .get_data_device(&seat, &q, trace.clone());
    let root = app.editor(&mut server);
    let compositor = app.bind::<WlCompositor>();
    let icon = compositor.create_surface(&q, ());
    let child = compositor.create_surface(&q, ());
    let role = app
        .bind::<WlSubcompositor>()
        .get_subsurface(&child, &root, &q, ());
    child.attach(Some(&app.buffer()), 0, 0);
    child.commit();
    root.commit();
    app.sync(&mut server);
    let point = mapping(&server).global((20., 20.).into());
    server.nagi.pointer_absolute(InputTime::now(), point);
    let button = |server: &mut Server, code, state| {
        server.nagi.pointer_button(code, state, InputTime::now())
    };
    button(&mut server, 0x110, Pressed);
    role.destroy();
    child.destroy();
    app.sync(&mut server);
    server.nagi.refresh_input_targets();
    trace.read(&mut app, &mut server);

    button(&mut server, 0x111, Pressed);
    button(&mut server, 0x112, Pressed);
    button(&mut server, 0x111, Released);
    let events = trace.read(&mut app, &mut server);
    let [Press(expired), Press(_), Release] = events[..] else {
        panic!("{events:?}")
    };
    data.start_drag(None, &root, Some(&icon), expired);
    app.sync(&mut server);
    button(&mut server, 0x112, Released);
    button(&mut server, 0x111, Pressed);
    let events = trace.read(&mut app, &mut server);
    let Some(&Press(serial)) = events.last() else {
        panic!("{events:?}")
    };
    button(&mut server, 0x112, Pressed);
    data.start_drag(None, &root, Some(&icon), serial);
    app.sync(&mut server);
    server.nagi.refresh_input_targets();
    let events = trace.read(&mut app, &mut server);
    assert!(matches!(events[..], [Press(_), DragEnter]), "{events:?}");
    button(&mut server, 0x111, Released);
    assert!(trace.read(&mut app, &mut server).is_empty());
    button(&mut server, 0x112, Released);
    let events = trace.read(&mut app, &mut server);
    assert!(events.starts_with(&[Dropped, DragLeave]), "{events:?}");
    button(&mut server, 0x111, Pressed);
    button(&mut server, 0x110, Released);
    button(&mut server, 0x111, Released);
    let events = trace.read(&mut app, &mut server);
    assert!(matches!(events[..], [Press(_), Release]), "{events:?}");
}

#[test]
fn lock_delivers_only_relative_motion_and_applies_only_committed_unlock_hint() {
    let mut server = Server::new();
    let mut app = server.connect();
    let trace = Trace::default();
    let q = app.queue.handle();
    let pointer = app.bind::<WlSeat>().get_pointer(&q, trace.clone());
    app.bind::<RelativePointers>()
        .get_relative_pointer(&pointer, &q, trace.clone());
    let surface = app.editor(&mut server);
    let mapping = mapping(&server);
    let origin = mapping.global((32., 24.).into());
    server.nagi.pointer_absolute(InputTime::now(), origin);
    let lock = app.bind::<Constraints>().lock_pointer(
        &surface,
        &pointer,
        None,
        Lifetime::Persistent,
        &q,
        trace.clone(),
    );
    assert_eq!(trace.read(&mut app, &mut server), [Locked]);
    lock.set_cursor_position_hint(44., 28.);
    surface.commit();
    lock.set_cursor_position_hint(60., 40.);
    app.sync(&mut server);
    server.nagi.pointer_relative(RelativeMotionEvent {
        delta: (512., -100.).into(),
        delta_unaccel: (256., -50.).into(),
        time: InputTime::now(),
    });
    server
        .nagi
        .pointer_absolute(InputTime::now(), (0., 0.).into());
    assert_eq!(
        trace.read(&mut app, &mut server),
        [Relative(512., -100., 256., -50.)]
    );
    assert_eq!(
        server.nagi.seat.get_pointer().unwrap().current_location(),
        origin
    );
    lock.destroy();
    assert_eq!(trace.read(&mut app, &mut server), [Motion(44., 28.)]);
}

#[test]
fn confinement_respects_region_holes_and_one_shot_expiry_on_stationary_commit() {
    let mut server = Server::new();
    let mut app = server.connect();
    let trace = Trace::default();
    let q = app.queue.handle();
    let pointer = app.bind::<WlSeat>().get_pointer(&q, trace.clone());
    let surface = app.editor(&mut server);
    let region = app.bind::<WlCompositor>().create_region(&q, ());
    region.add(16, 12, 80, 40);
    region.subtract(48, 12, 8, 40);
    let confined = app.bind::<Constraints>().confine_pointer(
        &surface,
        &pointer,
        Some(&region),
        Lifetime::Oneshot,
        &q,
        trace.clone(),
    );
    let mapping = mapping(&server);
    app.sync(&mut server);
    let position = |x, y| mapping.global(Point::from((x, y)));
    server
        .nagi
        .pointer_absolute(InputTime::now(), position(28., 24.));
    assert_eq!(trace.read(&mut app, &mut server), [Confined]);
    server
        .nagi
        .pointer_absolute(InputTime::now(), position(80., 32.));
    assert_eq!(
        trace.read(&mut app, &mut server),
        [Motion(48. - 1. / 256., 32.)]
    );
    region.subtract(16, 12, 40, 40);
    confined.set_region(Some(&region));
    app.sync(&mut server);
    server.nagi.refresh_pointer();
    assert!(trace.read(&mut app, &mut server).is_empty());
    surface.commit();
    app.sync(&mut server);
    server.nagi.refresh_pointer();
    assert_eq!(trace.read(&mut app, &mut server), [Unconfined]);
    server
        .nagi
        .pointer_absolute(InputTime::now(), position(64., 32.));
    server
        .nagi
        .pointer_absolute(InputTime::now(), position(24., 32.));
    assert_eq!(
        trace.read(&mut app, &mut server),
        [Motion(64., 32.), Motion(24., 32.)]
    );
}

fn chord(server: &mut Server, key: u32) {
    use KeyState::{Pressed, Released};
    for (code, state) in [
        (125, Pressed),
        (key, Pressed),
        (key, Released),
        (125, Released),
    ] {
        server
            .nagi
            .process_keyboard_event(Keycode::from(code + 8), state, InputTime::now());
    }
}

#[test]
fn escape_releases_both_grants_until_keyboard_focus_changes() {
    let mut server = Server::new();
    let mut app = server.connect();
    let trace = Trace::default();
    let q = app.queue.handle();
    let seat = app.bind::<WlSeat>();
    let pointer = seat.get_pointer(&q, trace.clone());
    seat.get_keyboard(&q, ());
    let surface = app.editor(&mut server);
    let position = mapping(&server).global((32., 24.).into());
    server.nagi.pointer_absolute(InputTime::now(), position);
    let inhibitor = app
        .bind::<Inhibitors>()
        .inhibit_shortcuts(&surface, &seat, &q, trace.clone());
    app.bind::<Constraints>().lock_pointer(
        &surface,
        &pointer,
        None,
        Lifetime::Persistent,
        &q,
        trace.clone(),
    );
    assert_eq!(trace.read(&mut app, &mut server), [Active, Locked]);
    chord(&mut server, 47); // Super+V is forwarded.
    app.sync(&mut server);
    assert_eq!(app.events.keys, [125, 47, 47, 125]);
    assert!(!server.nagi.scene.overview.open());
    chord(&mut server, 1); // Super+Escape is reserved only during capture.
    server
        .nagi
        .pointer_absolute(InputTime::now(), position + Point::from((1., 0.)));
    assert_eq!(
        trace.read(&mut app, &mut server),
        [Inactive, Unlocked, Motion(33., 24.)]
    );
    assert_eq!(app.events.keys, [125, 47, 47, 125, 125, 125]);
    chord(&mut server, 47);
    assert!(server.nagi.scene.overview.open());
    assert!(server.nagi.set_overview(Some(false)));
    assert_eq!(trace.read(&mut app, &mut server), [Active]);
    assert!(server.nagi.set_overview(Some(true)));
    // Focus loss restores shortcuts without an explicit inactive event.
    assert!(trace.read(&mut app, &mut server).is_empty());
    inhibitor.destroy();
    app.sync(&mut server);
    assert!(server.nagi.set_overview(Some(false)));
    chord(&mut server, 47);
    assert!(server.nagi.scene.overview.open());
}
