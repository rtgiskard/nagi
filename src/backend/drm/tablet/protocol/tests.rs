use super::*;
use crate::backend::drm::tablet::{Change, Contact, Pen};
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
    let client = handle.insert_client(server, Arc::new(())).unwrap();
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

#[test]
fn leaving_a_surface_releases_then_replays_contact_without_reusing_its_cursor() {
    let (mut display, binding, mut socket) = subscription();
    let mut instance = binding
        .tool(&TabletToolDescriptor {
            tool_type: TabletToolType::Pen,
            hardware_serial: 0,
            hardware_id_wacom: 0,
            capabilities: Caps::empty(),
        })
        .unwrap();
    flush(&mut display, &mut socket);
    let mut pen = Pen {
        cursor: crate::backend::drm::cursor::Cursor::new(),
        position: (0., 0.).into(),
        cursor_owner: Some(instance.resource.id()),
        focus: None,
        contact: Contact::default(),
    };
    instance.entered = Some(7);
    pen.cursor.image = CursorImageStatus::Hidden;
    pen.contact.update(Change::Tip(TabletToolTipState::Down));
    pen.contact
        .update(Change::Button(331, ButtonState::Pressed));
    pen.unfocus(std::slice::from_mut(&mut instance), 42);
    assert_eq!(pen.cursor.image, CursorImageStatus::default_named());
    assert_eq!(instance.entered, None);
    pen.contact.send(&instance.resource, true);
    let wire = flush(&mut display, &mut socket);
    let packets = events(&wire, &instance.resource);
    assert_eq!(
        packets.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
        ["up", "button", "proximity_out", "frame", "down", "button"]
    );
    assert_eq!(&packets[1].1[1..], &[331, 0]);
    assert_eq!(&packets[5].1[1..], &[331, 1]);
}
