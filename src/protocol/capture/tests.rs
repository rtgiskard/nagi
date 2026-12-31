use crate::{
    protocol::ime::tests::{Events, Server, presented},
    state::Nagi,
};
use smithay::output::Mode;
use std::sync::{Arc, Mutex};
use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum, delegate_noop, protocol::wl_output::WlOutput,
};
use wayland_protocols::ext::{
    image_capture_source::v1::client::{
        ext_image_capture_source_v1::ExtImageCaptureSourceV1,
        ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
    },
    image_copy_capture::v1::client::{
        ext_image_copy_capture_frame_v1::{Event, ExtImageCopyCaptureFrameV1, FailureReason},
        ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1, Options},
        ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
    },
};

delegate_noop!(Events: ignore ExtImageCaptureSourceV1);
delegate_noop!(Events: ignore ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(Events: ignore ExtImageCopyCaptureManagerV1);
delegate_noop!(Events: ignore ExtImageCopyCaptureSessionV1);

type Replies = Arc<Mutex<Vec<Event>>>;
impl Dispatch<ExtImageCopyCaptureFrameV1, Replies> for Events {
    fn event(
        _: &mut Self,
        _: &ExtImageCopyCaptureFrameV1,
        event: Event,
        replies: &Replies,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        replies.lock().unwrap().push(event);
    }
}

fn resize(server: &mut Server, width: i32) {
    server.output.change_current_state(
        Some(Mode {
            size: (width, 64).into(),
            refresh: 60_000,
        }),
        None,
        None,
        None,
    );
    server.nagi.set_output(&server.output);
}

#[test]
fn pending_copy_preserves_but_cannot_restore_callback_eligibility() {
    let (mut server, mut peer, _) = Server::new();
    resize(&mut server, 128);
    server
        .output
        .create_global::<Nagi>(&server.display.handle());
    let root = peer.editor(&mut server);
    let surface = server.nagi.keyboard_root_surface().unwrap();
    server.nagi.scene.sync_outputs();
    server
        .nagi
        .scene
        .render_candidates_for(&server.output)
        .for_each(drop);
    server.nagi.finish_frame(
        std::time::Instant::now(),
        &server.output,
        &presented(&surface),
        None,
    );
    let q = peer.queue.handle();
    let source = peer
        .bind::<ExtOutputImageCaptureSourceManagerV1>()
        .create_source(&peer.bind::<WlOutput>(), &q, ());
    let manager = peer.bind::<ExtImageCopyCaptureManagerV1>();
    for changed in [false, true] {
        if changed {
            root.attach(Some(&peer.buffer()), 0, 0);
            root.damage(0, 0, 128, 64);
            root.commit();
        }
        let session = manager.create_session(&source, Options::empty(), &q, ());
        let replies = Replies::default();
        let frame = session.create_frame(&q, replies.clone());
        frame.attach_buffer(&peer.buffer());
        frame.capture();
        root.frame(&q, true);
        root.commit();
        peer.sync(&mut server);
        assert_eq!(server.nagi.scanout_settled(&server.output), !changed);
        if !changed {
            server.dispatch_tick();
            peer.sync(&mut server);
            assert_eq!(peer.events.frames, 1);
        }
        server.nagi.capture.cancel_output(&server.output);
        peer.sync(&mut server);
        assert!(matches!(
            &replies.lock().unwrap()[..],
            [Event::Failed {
                reason: WEnum::Value(FailureReason::Stopped)
            }]
        ));
    }
}

#[test]
fn cancelling_one_frame_does_not_retire_another_session_or_its_replacement() {
    let (mut server, mut peer, _) = Server::new();
    resize(&mut server, 128);
    server
        .output
        .create_global::<Nagi>(&server.display.handle());
    peer.sync(&mut server);
    let q = peer.queue.handle();
    let source = peer
        .bind::<ExtOutputImageCaptureSourceManagerV1>()
        .create_source(&peer.bind::<WlOutput>(), &q, ());
    let manager = peer.bind::<ExtImageCopyCaptureManagerV1>();
    let first = manager.create_session(&source, Options::empty(), &q, ());
    let second = manager.create_session(&source, Options::empty(), &q, ());
    let pending = |session: &ExtImageCopyCaptureSessionV1| {
        let replies = Replies::default();
        let frame = session.create_frame(&q, replies.clone());
        let buffer = peer.buffer();
        frame.attach_buffer(&buffer);
        frame.capture();
        (frame, buffer, replies)
    };
    let (cancelled, old, _) = pending(&first);
    let (_, other, other_replies) = pending(&second);
    cancelled.destroy();
    let (_, _, replacement) = pending(&first);
    old.destroy();
    other.destroy();
    peer.sync(&mut server);
    assert!(replacement.lock().unwrap().is_empty());
    resize(&mut server, 96);
    server.nagi.capture.cancel();
    peer.sync(&mut server);
    for replies in [other_replies, replacement] {
        assert!(matches!(
            &replies.lock().unwrap()[..],
            [Event::Failed {
                reason: WEnum::Value(FailureReason::BufferConstraints)
            }]
        ));
    }
}

#[test]
fn frames_follow_live_size_and_survive_parent_destruction() {
    let (mut server, mut peer, _) = Server::new();
    resize(&mut server, 128);
    server
        .output
        .create_global::<Nagi>(&server.display.handle());
    peer.sync(&mut server);
    let queue = peer.queue.handle();
    let source = peer
        .bind::<ExtOutputImageCaptureSourceManagerV1>()
        .create_source(&peer.bind::<WlOutput>(), &queue, ());
    let manager = peer.bind::<ExtImageCopyCaptureManagerV1>();
    let session = manager.create_session(&source, Options::empty(), &queue, ());
    let replies = Replies::default();
    let frame = session.create_frame(&queue, replies.clone());
    let buffer = peer.buffer();
    frame.attach_buffer(&buffer);
    peer.sync(&mut server);
    // The frame was created against the old size. Reject it before a draw
    // even though its buffer is large enough for the smaller output.
    resize(&mut server, 96);
    frame.capture();
    peer.sync(&mut server);
    assert!(matches!(
        &replies.lock().unwrap()[..],
        [Event::Failed {
            reason: WEnum::Value(FailureReason::BufferConstraints)
        }]
    ));
    frame.destroy();
    replies.lock().unwrap().clear();
    resize(&mut server, 128);
    let frame = session.create_frame(&queue, replies.clone());
    frame.attach_buffer(&buffer);
    frame.capture();
    buffer.destroy();
    peer.sync(&mut server);
    assert!(matches!(
        &replies.lock().unwrap()[..],
        [Event::Failed {
            reason: WEnum::Value(FailureReason::BufferConstraints)
        }]
    ));
    frame.destroy();
    replies.lock().unwrap().clear();
    for before_request in [false, true] {
        let session = manager.create_session(&source, Options::empty(), &queue, ());
        let frame = session.create_frame(&queue, replies.clone());
        if before_request {
            session.destroy();
            peer.sync(&mut server);
        }
        frame.attach_buffer(&peer.buffer());
        frame.capture();
        if !before_request {
            session.destroy();
        }
        peer.sync(&mut server);
        assert!(replies.lock().unwrap().is_empty());
        server.nagi.capture.cancel_output(&server.output);
        peer.sync(&mut server);
        assert!(matches!(
            &replies.lock().unwrap()[..],
            [Event::Failed {
                reason: WEnum::Value(FailureReason::Stopped)
            }]
        ));
        frame.destroy();
        replies.lock().unwrap().clear();
    }
}
