use crate::protocol::test_support::{Events, Server};
use std::sync::{Arc, Mutex};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop, protocol::wl_seat::WlSeat};
use wayland_protocols::{
    ext::idle_notify::v1::client::{
        ext_idle_notification_v1::{Event, ExtIdleNotificationV1},
        ext_idle_notifier_v1::ExtIdleNotifierV1,
    },
    wp::idle_inhibit::zv1::client::{
        zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1,
        zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1,
    },
};

delegate_noop!(Events: ignore ExtIdleNotifierV1);
delegate_noop!(Events: ignore ZwpIdleInhibitManagerV1);
delegate_noop!(Events: ignore ZwpIdleInhibitorV1);
type Replies = Arc<Mutex<Vec<Event>>>;
impl Dispatch<ExtIdleNotificationV1, Replies> for Events {
    fn event(
        _: &mut Self,
        _: &ExtIdleNotificationV1,
        event: Event,
        replies: &Replies,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        replies.lock().unwrap().push(event);
    }
}

#[test]
fn a_clipped_subsurface_only_inhibits_while_inside_the_window_mask() {
    use wayland_client::protocol::{
        wl_compositor::WlCompositor, wl_subcompositor::WlSubcompositor,
    };
    use wayland_protocols::xdg::shell::client::xdg_wm_base::XdgWmBase;

    let mut server = Server::new();
    let mut app = server.connect();
    let q = app.queue.handle();
    let compositor = app.bind::<WlCompositor>();
    let root = compositor.create_surface(&q, ());
    let xdg = app.bind::<XdgWmBase>().get_xdg_surface(&root, &q, ());
    xdg.get_toplevel(&q, ());
    root.commit();
    app.sync(&mut server);
    let child = compositor.create_surface(&q, ());
    let sub = app
        .bind::<WlSubcompositor>()
        .get_subsurface(&child, &root, &q, ());
    child.attach(Some(&app.buffer()), 0, 0);
    child.commit();
    root.attach(Some(&app.buffer()), 0, 0);
    xdg.set_window_geometry(0, 0, 128, 64);
    app.bind::<ZwpIdleInhibitManagerV1>()
        .create_inhibitor(&child, &q, ());
    let replies = Replies::default();
    app.bind::<ExtIdleNotifierV1>().get_idle_notification(
        0,
        &app.bind::<WlSeat>(),
        &q,
        replies.clone(),
    );
    // Outside, one corner pixel only, visible, then outside again. The
    // toplevel's fixed geometry and the union of both buffers are distinct.
    for (x, y, expected) in [(128, 0, 1), (127, 63, 1), (96, 0, 2), (128, 0, 3)] {
        sub.set_position(x, y);
        root.commit();
        app.sync(&mut server);
        server.nagi.scene.sync_outputs();
        server.nagi.refresh_idle_inhibition();
        server.dispatch_zero();
        app.sync(&mut server);
        assert_eq!(
            replies.lock().unwrap().len(),
            expected,
            "child at ({x}, {y})"
        );
    }
    assert!(matches!(
        &replies.lock().unwrap()[..],
        [Event::Idled, Event::Resumed, Event::Idled]
    ));
}

#[test]
fn visible_inhibitors_block_timeout_until_the_last_owner_leaves() {
    let mut server = Server::new();
    let mut app = server.connect();
    let surface = app.editor(&mut server);
    let queue = app.queue.handle();
    let manager = app.bind::<ZwpIdleInhibitManagerV1>();
    let first = manager.create_inhibitor(&surface, &queue, ());
    let second = manager.create_inhibitor(&surface, &queue, ());
    let replies = Replies::default();
    app.bind::<ExtIdleNotifierV1>().get_idle_notification(
        0,
        &app.bind::<WlSeat>(),
        &queue,
        replies.clone(),
    );
    app.sync(&mut server);
    let _ = server
        .nagi
        .scene
        .render_candidates_for(&server.output)
        .count();
    server.nagi.scene.sync_outputs();
    server.nagi.refresh_idle_inhibition();
    first.destroy();
    app.sync(&mut server);
    server.nagi.refresh_idle_inhibition();
    server.dispatch_zero();
    app.sync(&mut server);
    assert!(replies.lock().unwrap().is_empty());
    // Last drawn frame still contains the editor. Membership follows the
    // workspace immediately, including when we switch back without drawing.
    for direction in ["next", "prev"] {
        let state = &mut server.nagi;
        assert!(
            state
                .execute_operation(
                    &crate::operation::Operation::parse(
                        "focus-workspace",
                        Some(direction),
                        None,
                        None,
                    )
                    .unwrap()
                )
                .applied()
        );
        state.scene.sync_outputs();
        state.refresh_idle_inhibition();
        server.dispatch_zero();
        app.sync(&mut server);
        if direction == "next" {
            assert!(matches!(&replies.lock().unwrap()[..], [Event::Idled]));
            server.nagi.idle_activity();
            app.sync(&mut server);
            assert!(matches!(
                &replies.lock().unwrap()[..],
                [Event::Idled, Event::Resumed]
            ));
            replies.lock().unwrap().clear();
        }
    }
    assert!(replies.lock().unwrap().is_empty());
    second.destroy();
    app.sync(&mut server);
    server.nagi.refresh_idle_inhibition();
    server.dispatch_zero();
    app.sync(&mut server);
    assert!(matches!(&replies.lock().unwrap()[..], [Event::Idled]));
    server.nagi.idle_activity();
    app.sync(&mut server);
    assert!(matches!(
        &replies.lock().unwrap()[..],
        [Event::Idled, Event::Resumed]
    ));
}
