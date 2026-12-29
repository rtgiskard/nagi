use super::*;
use crate::backend::drm::tablet::{Axes, AxisUpdate, Change, Contact, Motion, Pen};
use smithay::{
    backend::input::{ButtonState, TabletToolTipState, TabletToolType},
    input::tablet::TabletDescriptor,
    reexports::wayland_server::Display,
};
use std::{
    io::{ErrorKind, Read},
    os::unix::net::UnixStream,
    sync::Arc,
};

fn subscription() -> (Display<Nagi>, Subscription, UnixStream) {
    let display = Display::new().unwrap();
    let mut handle = display.handle();
    let (server, client_socket) = UnixStream::pair().unwrap();
    let client = handle
        .insert_client(server, Arc::new(crate::protocol::ClientState::default()))
        .unwrap();
    let seat = client
        .create_resource::<ZwpTabletSeatV2, _, Nagi>(&handle, 1, TabletData)
        .unwrap();
    (
        display,
        Subscription {
            display: handle,
            client,
            seat,
        },
        client_socket,
    )
}

// Inspect the actual server packets, without a DRM session or a running client.
fn flush(display: &mut Display<Nagi>, socket: &mut UnixStream) -> Vec<u32> {
    display.flush_clients().unwrap();
    socket.set_nonblocking(true).unwrap();
    let mut bytes = Vec::new();
    assert_eq!(
        socket.read_to_end(&mut bytes).unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
    let (words, tail) = bytes.as_chunks::<4>();
    assert!(tail.is_empty());
    words.iter().copied().map(u32::from_ne_bytes).collect()
}

fn events<'a, R: Resource>(mut words: &'a [u32], resource: &R) -> Vec<(&'static str, &'a [u32])> {
    let mut events = Vec::new();
    while !words.is_empty() {
        let end = (words[1] >> 16) as usize / 4;
        if words[0] == resource.id().protocol_id() {
            let opcode = (words[1] & 0xffff) as usize;
            events.push((R::interface().events[opcode].name, &words[2..end]));
        }
        words = &words[end..];
    }
    events
}

#[test]
fn tablet_ids_and_removal_reach_each_binding() {
    let (mut display, first, mut socket) = subscription();
    let second = Subscription {
        seat: first
            .client
            .create_resource::<ZwpTabletSeatV2, _, Nagi>(&first.display, 1, TabletData)
            .unwrap(),
        client: first.client.clone(),
        display: first.display.clone(),
    };
    let mut tablet = Tablet {
        descriptor: TabletDescriptor {
            name: "Tablet".into(),
            usb_id: Some((0x3456, 0x0123)),
            syspath: None,
        },
        instances: Vec::new(),
    };
    first.add_tablet(&mut tablet);
    second.add_tablet(&mut tablet);
    let resources = tablet.instances.clone();
    tablet.removed();
    let wire = flush(&mut display, &mut socket);
    assert_eq!(resources.len(), 2);
    for (_, resource) in resources {
        let packets = events(&wire, &resource);
        assert_eq!(
            &packets[1..],
            &[
                ("id", &[0x0123, 0x3456][..]),
                ("done", &[]),
                ("removed", &[])
            ]
        );
    }
}

#[test]
fn tool_ids_use_whole_words_and_absent_serial_is_not_advertised() {
    let (mut display, binding, mut socket) = subscription();
    let mut descriptor = TabletToolDescriptor {
        tool_type: TabletToolType::Pen,
        hardware_serial: 0x0001_0000,
        hardware_id_wacom: 0x0123_4567_89ab_cdef,
        capabilities: Caps::PRESSURE,
    };
    let unique = binding.tool(&descriptor).unwrap();
    descriptor.hardware_serial = 0;
    let anonymous = binding.tool(&descriptor).unwrap();
    let wire = flush(&mut display, &mut socket);
    let packets = events(&wire, &unique.resource);
    assert!(packets.contains(&("hardware_serial", &[0, 0x0001_0000])));
    assert!(packets.contains(&("hardware_id_wacom", &[0x0123_4567, 0x89ab_cdef])));
    assert!(
        !events(&wire, &anonymous.resource)
            .iter()
            .any(|(name, _)| *name == "hardware_serial")
    );
}

impl Dispatch2<WlSurface, Nagi> for TabletData {
    fn request(
        &self,
        _: &mut Nagi,
        _: &Client,
        _: &WlSurface,
        _: <WlSurface as Resource>::Request,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Nagi>,
    ) {
        unreachable!("server-only surface")
    }
}

#[test]
fn stationary_pen_tracks_scrolling_and_replays_only_absolute_state_after_unmap() {
    let (mut display, binding, mut socket) = subscription();
    let surface = || {
        binding
            .client
            .create_resource::<WlSurface, _, Nagi>(&binding.display, 1, TabletData)
            .unwrap()
    };
    let first = surface();
    let second = surface();
    let mut tablet = Tablet {
        descriptor: TabletDescriptor {
            name: "Tablet".into(),
            usb_id: None,
            syspath: None,
        },
        instances: Vec::new(),
    };
    binding.add_tablet(&mut tablet);
    let caps = Caps::PRESSURE | Caps::WHEEL;
    let mut instances = [binding
        .tool(&TabletToolDescriptor {
            tool_type: TabletToolType::Pen,
            hardware_serial: 0,
            hardware_id_wacom: 0,
            capabilities: caps,
        })
        .unwrap()];
    let resource = instances[0].resource.clone();
    let position = (100., 100.).into();
    let mut pen = Pen {
        cursor: crate::backend::drm::cursor::Cursor::new(&Default::default()),
        position,
        cursor_owner: None,
        focus: None,
        axes: Axes {
            pressure: 12345,
            ..Default::default()
        },
        contact: Contact::default(),
    };
    pen.contact
        .update(Change::Button(331, ButtonState::Pressed));
    let motion = |target| Motion {
        position,
        target,
        change: Change::Motion,
        time: 42,
    };
    pen.dispatch(
        &tablet,
        &mut instances,
        caps,
        Motion {
            change: Change::Tip(TabletToolTipState::Down),
            ..motion(Some((first.clone(), (1., 2.).into())))
        },
        Some(AxisUpdate {
            changed: Caps::PRESSURE,
            wheel: Some((15., 1)),
        }),
    );
    let entered = instances[0].entered.unwrap();
    assert!(pen.set_cursor(&instances[0], entered, || Some((
        CursorImageStatus::Hidden,
        false
    ))));
    let wire = flush(&mut display, &mut socket);
    assert!(
        events(&wire, &resource)
            .iter()
            .any(|(name, _)| *name == "wheel")
    );

    for x in [1., 3., 3.] {
        pen.dispatch(
            &tablet,
            &mut instances,
            caps,
            motion(Some((first.clone(), (x, 2.).into()))),
            None,
        );
    }
    let wire = flush(&mut display, &mut socket);
    assert_eq!(
        events(&wire, &resource),
        [("motion", &[768, 512][..]), ("frame", &[42])]
    );
    assert_eq!(pen.cursor.image, CursorImageStatus::Hidden);
    assert_eq!(instances[0].entered, Some(entered));

    pen.dispatch(&tablet, &mut instances, caps, motion(None), None);
    assert_eq!(pen.cursor.image, CursorImageStatus::default_named());
    assert!(pen.cursor_owner.is_none());
    assert_eq!(instances[0].entered, None);
    pen.dispatch(
        &tablet,
        &mut instances,
        caps,
        motion(Some((second.clone(), (3., 2.).into()))),
        None,
    );
    let next = instances[0].entered.unwrap();
    assert_ne!(next, entered);
    let shape = || Some((CursorImageStatus::Named(CursorIcon::Crosshair), false));
    assert!(!pen.set_cursor(&instances[0], entered, shape));
    assert_eq!(pen.cursor.image, CursorImageStatus::default_named());
    assert!(pen.set_cursor(&instances[0], next, shape));
    assert_eq!(
        pen.cursor.image,
        CursorImageStatus::Named(CursorIcon::Crosshair)
    );
    assert_eq!(pen.cursor_owner, Some(resource.id()));
    let wire = flush(&mut display, &mut socket);
    let packets = events(&wire, &resource);
    assert_eq!(
        packets.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
        [
            "up",
            "button",
            "proximity_out",
            "frame",
            "proximity_in",
            "motion",
            "pressure",
            "down",
            "button",
            "frame"
        ]
    );
    assert_eq!(&packets[1].1[1..], &[331, 0]);
    assert_eq!(packets[4].1[2], second.id().protocol_id());
    assert_eq!(packets[6].1, &[12345]);
    assert_eq!(&packets[8].1[1..], &[331, 1]);
}
