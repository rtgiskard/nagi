use smithay::{
    backend::input::{InputTime, TouchSlot},
    input::touch::{
        DownEvent, GrabStartData, MotionEvent, OrientationEvent, ShapeEvent, TouchGrab,
        TouchHandle, TouchInnerHandle, TouchTarget, UpEvent,
    },
    reexports::wayland_server::{
        Client, Resource,
        protocol::{wl_surface::WlSurface, wl_touch::WlTouch},
    },
    utils::{IsAlive, Logical, Point, SERIAL_COUNTER, Serial},
};

use std::cell::Cell;

use crate::{protocol::client_compositor_state, scene::SurfaceMapping, state::Nagi};

// Only downs admitted on the current output belong to the seat's gesture.
// libinput's seat slots are unique across devices, including single-touch ones.
#[derive(Default)]
pub(crate) struct Contacts(Vec<(DownEvent, usize)>);

impl Contacts {
    pub(crate) fn uses(&self, device: usize) -> bool {
        self.0.iter().any(|(_, d)| *d == device)
    }

    pub(crate) fn contains(&self, slot: u32) -> bool {
        self.0.iter().any(|(e, _)| e.slot == Some(slot).into())
    }

    fn owns(&self, slot: TouchSlot, serial: Serial) -> bool {
        self.0
            .iter()
            .any(|(e, _)| e.slot == slot && e.serial == serial)
    }

    fn replay(
        &self,
        resources: impl Iterator<Item = WlTouch>,
        target: &WlSurface,
        project: impl Fn(Point<f64, Logical>) -> Point<f64, Logical>,
        scale: f64,
        pending: bool,
    ) {
        // New<WlTouch> hides the id. Smithay appends in new_touch and
        // client_touch iterates in registration order, skipping dead objects.
        let Some(resource) = resources.last() else {
            return;
        };
        let time = InputTime::now().millis();
        for (contact, _) in &self.0 {
            let local = project(contact.location);
            resource.down(
                contact.serial.into(),
                time,
                target,
                contact.slot.into(),
                local.x * scale,
                local.y * scale,
            );
        }
        // An open frame already includes this resource at the next TouchFrame.
        if !pending {
            resource.frame();
        }
    }

    fn take_over_drag(&mut self, slot: TouchSlot) {
        self.0.retain(|(event, _)| event.slot == slot);
    }

    fn cancel(&mut self) {
        self.0.clear();
    }

    fn release(&mut self, slot: TouchSlot) -> bool {
        let Some(index) = self.0.iter().position(|(e, _)| e.slot == slot) else {
            return false;
        };
        self.0.swap_remove(index);
        true
    }
}

fn send_frame(touch: &TouchHandle<Nagi>, client: &Client) {
    for resource in touch.client_touch(client) {
        resource.frame();
    }
}

impl Nagi {
    pub(crate) fn contact_drag_matches(&self, origin: &WlSurface, serial: Serial) -> bool {
        if self.session_lock_active() {
            return false;
        }
        self.seat.get_touch().and_then(|touch| {
            touch.with_grab(|active, grab| {
                active == serial
                    && grab.downcast_ref::<ContactGrab>().is_some_and(|grab| {
                        grab.target() == origin
                            && self.contacts.owns(grab.start.slot, serial)
                            && grab.mapping(self).is_some()
                    })
            })
        }) == Some(true)
    }

    pub(crate) fn refresh_touch_contacts(&mut self) {
        if !self.contacts.0.is_empty() && self.touch_drag().is_none() {
            let touch = self.seat.get_touch().expect("active touch");
            self.validate_touch_target(&touch);
        }
    }

    fn validate_touch_target(&mut self, touch: &TouchHandle<Self>) {
        if touch.with_grab(|_, grab| {
            grab.downcast_ref::<ContactGrab>()
                .is_some_and(|grab| grab.mapping(self).is_none())
        }) == Some(true)
        {
            touch.cancel(self);
        }
    }

    // Finish events that belong only to existing resources before Smithay
    // registers the new one. In particular a stale grab must not leak a cancel.
    pub(crate) fn prepare_touch_bind(&mut self, client: &Client) {
        let Some(touch) = self.seat.get_touch() else {
            return;
        };
        let completed = &mut self.completed_touches;
        if let Some(index) = completed.iter().position(|c| c == client) {
            completed.swap_remove(index);
            send_frame(&touch, client);
        }
        self.validate_touch_target(&touch);
    }

    // ContactGrab projects directly to WlSurface, so Smithay has no
    // TouchInternal focus to replay in wl_seat.get_touch.
    pub(crate) fn replay_touch_bind(&mut self, client: &Client) {
        let Some(touch) = self.seat.get_touch() else {
            return;
        };
        touch.with_grab(|_, grab| {
            let Some(grab) = grab.downcast_ref::<ContactGrab>() else {
                return;
            };
            if &grab.client != client {
                return;
            }
            let mapping = grab.projection.get().1;
            self.contacts.replay(
                touch.client_touch(client),
                grab.target(),
                |p| mapping.local(p),
                client_compositor_state(client).client_scale(),
                grab.pending,
            );
        });
    }

    pub(crate) fn cancel_dead_touch_drag(&mut self) {
        if self.touch_drag().is_some_and(|drag| !drag.alive()) {
            self.cancel_touch();
        }
    }

    pub(crate) fn finish_touch_frame(&mut self) {
        let Some(touch) = self.seat.get_touch() else {
            return;
        };
        while let Some(client) = self.completed_touches.pop() {
            send_frame(&touch, &client);
        }
        if touch.is_grabbed() {
            touch.frame(self);
        }
    }

    pub(crate) fn touch_down(
        &mut self,
        device: usize,
        slot: u32,
        location: Point<f64, Logical>,
        time: InputTime,
    ) {
        let Some(touch) = self.seat.get_touch() else {
            return;
        };
        if self.touch_drag().is_some() {
            return;
        }
        // Retire the stale gesture before admitting this slot or issuing its serial.
        self.validate_touch_target(&touch);
        let first = self.contacts.0.is_empty();
        let event = DownEvent {
            slot: Some(slot).into(),
            location,
            serial: SERIAL_COUNTER.next_serial(),
            time,
        };
        let locked = self.session_lock_active();
        let epoch = self.scene.geometry_epoch();
        let target = if locked {
            // The lock surface fills the output. A blank output accepts no
            // downs and must never fall through to a desktop hit or serial.
            if first {
                let Some(surface) = self.lock_input_surface() else {
                    return;
                };
                Some((surface, SurfaceMapping::identity()))
            } else {
                None
            }
        } else if first || self.popup_grab.is_some() {
            if first {
                self.input_trigger = None;
            }
            let hit = self.scene.hit(location);
            if self.dismiss_outside_popup(hit.as_ref().map(|h| &h.surface), event.serial, time) {
                return;
            }
            if first {
                let Some(hit) = hit else { return };
                self.settle_overview_swipe();
                if self.popup_grab.is_none() {
                    self.focus_input_target(hit.target, event.serial);
                }
                Some((hit.surface, hit.mapping))
            } else {
                None
            }
        } else {
            None
        };
        if let Some((surface, mapping)) = target {
            let Some(client) = surface.client() else {
                return;
            };
            self.completed_touches.retain(|c| c.id() != client.id());
            let grab = ContactGrab::new(&event, surface, client, epoch, mapping);
            touch.set_grab(self, grab, event.serial);
        }
        self.contacts.0.push((event.clone(), device));
        if !locked {
            self.input_trigger = touch
                .with_grab(|_, grab| {
                    let (target, _) = grab.start_data().focus.as_ref()?;
                    self.scene
                        .owner(target)
                        .map(|target| crate::input::InputTrigger::new(event.serial, target))
                })
                .flatten();
        }
        touch.down(self, None, &event);
    }

    pub(crate) fn touch_motion(
        &mut self,
        slot: u32,
        location: Point<f64, Logical>,
        time: InputTime,
    ) {
        let Some((contact, _)) = self
            .contacts
            .0
            .iter_mut()
            .find(|(contact, _)| contact.slot == Some(slot).into())
        else {
            return;
        };
        contact.location = location;
        let slot = contact.slot;
        self.dispatch_touch_motion(slot, location, time);
    }

    fn dispatch_touch_motion(
        &mut self,
        slot: TouchSlot,
        location: Point<f64, Logical>,
        time: InputTime,
    ) {
        let touch = self.seat.get_touch().expect("active touch");
        let focus = self.touch_drag().and_then(|drag| {
            self.scene
                .hit(location)
                .filter(|h| drag.allows(&h.surface))
                .map(|h| (h.surface, h.event_offset))
        });
        if let Some(crate::protocol::SeatDrag::Touch(drag)) = &mut self.drag {
            drag.target_changed(focus.as_ref().map(|(surface, _)| surface));
            if self.scene.move_icon(location) {
                self.request_active_redraw();
            }
        }
        self.touch_drag_dirty = false;
        touch.motion(
            self,
            focus,
            &MotionEvent {
                slot,
                location,
                time,
            },
        );
    }

    pub(crate) fn refresh_touch_drag(&mut self) {
        if self.touch_drag().is_none() || !self.touch_drag_dirty {
            return;
        }
        if let Some((contact, _)) = self.contacts.0.first() {
            let (slot, location) = (contact.slot, contact.location);
            self.dispatch_touch_motion(slot, location, InputTime::now());
        }
    }

    pub(crate) fn touch_up(&mut self, slot: u32, time: InputTime) {
        self.cancel_dead_touch_drag();
        self.refresh_touch_drag();
        let slot = Some(slot).into();
        if self.contacts.release(slot) {
            let touch = self.seat.get_touch().expect("active touch");
            if self.touch_drag().is_some_and(|drag| drag.rejected()) {
                touch.cancel(self);
                self.end_touch_drag();
                return;
            }
            touch.up(
                self,
                &UpEvent {
                    slot,
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                },
            );
            self.end_touch_drag();
        }
    }

    pub(crate) fn cancel_touch(&mut self) {
        if self.contacts.0.is_empty() {
            return;
        }
        let touch = self.seat.get_touch().expect("active touch");
        // DnDGrab only commits on up; cancellation disables the offer and leaves.
        if self.end_touch_drag() {
            self.contacts.cancel();
        }
        touch.cancel(self);
    }
}

// TouchInternal freezes the down origin and skips cancellation for already
// framed contacts. Project each event here and group frames by client ourselves:
// Smithay only issues FrameMarkers for events dispatched through TouchInternal.
struct ContactGrab {
    start: GrabStartData<Nagi>,
    client: Client,
    projection: Cell<(u64, SurfaceMapping)>,
    pending: bool,
}

impl ContactGrab {
    fn new(
        event: &DownEvent,
        target: WlSurface,
        client: Client,
        epoch: u64,
        mapping: SurfaceMapping,
    ) -> Self {
        Self {
            client,
            start: GrabStartData {
                focus: Some((target, mapping.offset(event.location))),
                slot: event.slot,
                location: event.location,
            },
            projection: Cell::new((epoch, mapping)),
            pending: false,
        }
    }

    fn target(&self) -> &WlSurface {
        &self.start.focus.as_ref().expect("active contact").0
    }

    fn promote(&mut self, next: &DownEvent) -> Self {
        let (epoch, mapping) = self.projection.get();
        let (target, _) = self.start.focus.take().expect("active contact");
        let mut grab = Self::new(next, target, self.client.clone(), epoch, mapping);
        grab.pending = self.pending;
        grab
    }

    fn mapping(&self, data: &Nagi) -> Option<SurfaceMapping> {
        let surface = self.target();
        if !surface.alive() {
            return None;
        }
        if data.session_lock_active() {
            return (data.lock_input_surface().as_ref() == Some(surface))
                .then(SurfaceMapping::identity);
        }
        let scene = &data.scene;
        let epoch = scene.geometry_epoch();
        let (cached, mapping) = self.projection.get();
        if cached == epoch {
            return Some(mapping);
        }
        let mapping = scene.surface_mapping(surface)?;
        self.projection.set((epoch, mapping));
        Some(mapping)
    }
}

impl TouchGrab<Nagi> for ContactGrab {
    fn down(
        &mut self,
        data: &mut Nagi,
        _: &mut TouchInnerHandle<'_, Nagi>,
        _: Option<(WlSurface, Point<f64, Logical>)>,
        event: &DownEvent,
    ) {
        let mut local = event.clone();
        local.location = self.projection.get().1.local(event.location);
        self.target().down(&data.seat.clone(), data, &local);
        self.pending = true;
    }

    fn up(&mut self, data: &mut Nagi, handle: &mut TouchInnerHandle<'_, Nagi>, event: &UpEvent) {
        if self.mapping(data).is_none() {
            self.cancel(data, handle);
            return;
        }
        self.target().up(&data.seat.clone(), data, event);
        self.pending = true;
        let Some((next, _)) = data.contacts.0.first() else {
            self.start.focus = None;
            data.completed_touches.push(self.client.clone());
            handle.unset_grab(self, data);
            return;
        };
        if self.start.slot == event.slot {
            // The released slot and its serial can no longer start a drag.
            let serial = next.serial;
            let grab = self.promote(next);
            handle.set_grab(self, data, serial, grab);
        }
    }

    fn motion(
        &mut self,
        data: &mut Nagi,
        handle: &mut TouchInnerHandle<'_, Nagi>,
        _: Option<(WlSurface, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        let Some(mapping) = self.mapping(data) else {
            self.cancel(data, handle);
            return;
        };
        let mut local = event.clone();
        local.location = mapping.local(event.location);
        self.target().motion(&data.seat.clone(), data, &local);
        self.pending = true;
    }

    fn frame(&mut self, data: &mut Nagi, _: &mut TouchInnerHandle<'_, Nagi>) {
        if std::mem::take(&mut self.pending) {
            let touch = data.seat.get_touch().expect("active touch");
            send_frame(&touch, &self.client);
        }
    }

    fn cancel(&mut self, data: &mut Nagi, handle: &mut TouchInnerHandle<'_, Nagi>) {
        handle.unset_grab(self, data);
    }

    fn shape(&mut self, data: &mut Nagi, _: &mut TouchInnerHandle<'_, Nagi>, event: &ShapeEvent) {
        self.target().shape(&data.seat.clone(), data, event);
        self.pending = true;
    }

    fn orientation(
        &mut self,
        data: &mut Nagi,
        _: &mut TouchInnerHandle<'_, Nagi>,
        event: &OrientationEvent,
    ) {
        self.target().orientation(&data.seat.clone(), data, event);
        self.pending = true;
    }

    fn start_data(&self) -> &GrabStartData<Nagi> {
        &self.start
    }

    fn unset(&mut self, data: &mut Nagi) {
        if self.start.focus.is_none() {
            return; // Last up or promotion of another contact.
        }
        let touch = data.seat.get_touch().expect("active touch");
        for resource in touch.client_touch(&self.client) {
            resource.cancel();
        }
        let dragging = data.touch_drag().is_some();
        let contacts = &mut data.contacts;
        if dragging {
            contacts.take_over_drag(self.start.slot);
        } else {
            contacts.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::test_support::{Peer, Server, TouchNotice::*};
    use wayland_client::protocol::{
        wl_compositor::WlCompositor, wl_seat::WlSeat, wl_subcompositor::WlSubcompositor,
    };

    fn touch_editor() -> (
        Server,
        Peer,
        wayland_client::protocol::wl_surface::WlSurface,
    ) {
        let mut server = Server::new();
        let mut app = server.connect();
        server.nagi.seat.add_touch();
        app.bind::<WlSeat>().get_touch(&app.queue.handle(), ());
        let root = app.editor(&mut server);
        (server, app, root)
    }

    fn press(server: &mut Server, slot: u32) {
        let root = server.nagi.keyboard_root_surface().unwrap();
        let mapping = server.nagi.scene.surface_mapping(&root).unwrap();
        let point = mapping.global((24., 24.).into());
        server.nagi.touch_down(1, slot, point, InputTime::now());
    }

    #[test]
    fn empty_first_contact_revokes_the_previous_press_without_retargeting() {
        let (mut server, mut app, root) = touch_editor();
        press(&mut server, 0);
        server.nagi.touch_up(0, InputTime::now());
        server.nagi.finish_touch_frame();
        let empty = app
            .bind::<WlCompositor>()
            .create_region(&app.queue.handle(), ());
        root.set_input_region(Some(&empty));
        root.commit();
        app.sync(&mut server);
        assert!(server.nagi.input_trigger.is_some());
        let editor = server.nagi.keyboard_root_surface().unwrap();
        press(&mut server, 1);
        assert!(server.nagi.input_trigger.is_none());
        assert_eq!(server.nagi.keyboard_root_surface(), Some(editor));
        app.sync(&mut server);
        assert_eq!(app.events.touch, [Down, Up, Frame]);
    }

    #[test]
    fn stationary_contacts_end_when_a_child_unmaps_even_if_it_returns_in_the_same_batch() {
        let (mut server, mut app, root) = touch_editor();
        let q = app.queue.handle();
        let child = app.bind::<WlCompositor>().create_surface(&q, ());
        let role = app
            .bind::<WlSubcompositor>()
            .get_subsurface(&child, &root, &q, ());
        child.attach(Some(&app.buffer()), 0, 0);
        child.commit();
        root.commit();
        app.sync(&mut server);
        press(&mut server, 0);
        press(&mut server, 1);
        server.nagi.finish_touch_frame();
        role.set_position(8, 0);
        root.commit();
        app.sync(&mut server);
        assert_eq!(app.events.touch, [Down, Down, Frame]);

        child.attach(None, 0, 0);
        child.commit();
        root.commit();
        child.attach(Some(&app.buffer()), 0, 0);
        child.commit();
        root.commit();
        app.sync(&mut server);
        assert_eq!(app.events.touch, [Down, Down, Frame, Cancel]);
        app.events.touch.clear();
        press(&mut server, 2);
        for slot in [0, 1, 2] {
            server.nagi.touch_up(slot, InputTime::now());
        }
        server.nagi.finish_touch_frame();
        app.sync(&mut server);
        assert_eq!(app.events.touch, [Down, Up, Frame]);
    }

    #[test]
    fn switching_workspaces_releases_a_stationary_touch_for_overview() {
        let (mut server, mut app, _) = touch_editor();
        press(&mut server, 0);
        server.nagi.finish_touch_frame();
        assert!(
            server
                .nagi
                .execute_operation(
                    &crate::operation::Operation::parse(
                        "focus-workspace",
                        Some("next"),
                        None,
                        None
                    )
                    .unwrap()
                )
                .applied()
        );
        server.nagi.refresh_input_targets();
        app.sync(&mut server);
        assert_eq!(app.events.touch, [Down, Frame, Cancel]);
        assert!(server.nagi.set_overview(Some(true)));
    }

    #[test]
    fn a_touch_drag_keeps_its_contact_when_the_origin_unmaps() {
        use wayland_client::protocol::wl_data_device_manager::WlDataDeviceManager;
        let (mut server, mut app, root) = touch_editor();
        let data = app.bind::<WlDataDeviceManager>().get_data_device(
            &app.bind::<WlSeat>(),
            &app.queue.handle(),
            (),
        );
        press(&mut server, 0);
        server.nagi.finish_touch_frame();
        let touch = server.nagi.seat.get_touch().unwrap();
        let serial = touch.with_grab(|serial, _| serial).unwrap();
        data.start_drag(None, &root, None, serial.into());
        root.attach(None, 0, 0);
        root.commit();
        app.sync(&mut server);
        server.nagi.refresh_input_targets();
        assert!(touch.has_grab(serial));
        server.nagi.touch_up(0, InputTime::now());
        app.sync(&mut server);
        assert_eq!(app.events.touch, [Down, Frame, Cancel]);
        assert!(server.nagi.set_overview(Some(true)));
    }

    fn down(slot: u32) -> DownEvent {
        DownEvent {
            slot: Some(slot).into(),
            location: (10., 20.).into(),
            serial: (slot + 1).into(),
            time: InputTime::from_millis(0),
        }
    }

    #[test]
    fn reused_slot_cannot_claim_a_released_serial() {
        let mut contacts = Contacts(vec![(down(0), 7), (down(1), 8)]);
        let slot = Some(0).into();
        assert!(contacts.release(slot));
        contacts.0.push((
            DownEvent {
                serial: 3.into(),
                ..down(0)
            },
            7,
        ));
        assert!(!contacts.owns(slot, 1.into()));
        assert!(!contacts.owns(slot, 2.into()));
        assert!(contacts.owns(slot, 3.into()));
        assert!(contacts.owns(Some(1).into(), 2.into()));
    }

    #[test]
    fn late_binding_replays_only_live_slots_on_the_new_resource() {
        use smithay::reexports::wayland_server::{DataInit, Dispatch, Display, DisplayHandle};
        use std::{
            io::{ErrorKind, Read},
            os::unix::net::UnixStream,
            sync::Arc,
        };

        struct Wire;
        impl<I: Resource> Dispatch<I, ()> for Wire {
            fn request(
                _: &mut Self,
                _: &Client,
                _: &I,
                _: I::Request,
                _: &(),
                _: &DisplayHandle,
                _: &mut DataInit<'_, Self>,
            ) {
                unreachable!("the peer only reads events")
            }
        }

        let mut display = Display::<Wire>::new().unwrap();
        let mut handle = display.handle();
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        let client = handle.insert_client(server, Arc::new(())).unwrap();
        let surface = client
            .create_resource::<WlSurface, _, Wire>(&handle, 1, ())
            .unwrap();
        let bind = || {
            client
                .create_resource::<WlTouch, _, Wire>(&handle, 1, ())
                .unwrap()
        };
        let mut contacts = Contacts(vec![(down(0), 7), (down(1), 8), (down(2), 9)]);
        assert!(contacts.release(Some(2).into()));
        contacts.0[1].0.location = (24., 31.).into();
        let mut existing = bind();
        for pending in [false, true] {
            let new = bind();
            let id = new.id().protocol_id();
            contacts.replay(
                [existing, new.clone()].into_iter(),
                &surface,
                |p| p - Point::from((3., 5.)),
                2.,
                pending,
            );
            display.flush_clients().unwrap();

            // Read wl_touch.down on the wire, including Wayland's 24.8 coordinates.
            let mut word = || {
                let mut bytes = [0; 4];
                peer.read_exact(&mut bytes).unwrap();
                u32::from_ne_bytes(bytes)
            };
            for (slot, x, y) in [(0, 14, 30), (1, 42, 52)] {
                assert_eq!((word(), word(), word()), (id, 32 << 16, slot + 1));
                let _time = word();
                assert_eq!((word(), word()), (surface.id().protocol_id(), slot));
                assert_eq!((word(), word()), (x * 256, y * 256));
            }
            if !pending {
                assert_eq!((word(), word()), (id, (8 << 16) | 3));
            }
            assert_eq!(
                peer.read(&mut [0]).unwrap_err().kind(),
                ErrorKind::WouldBlock
            );
            existing = new;
        }
    }

    #[test]
    fn drag_takeover_ignores_removal_and_release_of_other_fingers() {
        let mut contacts = Contacts(vec![(down(0), 7), (down(1), 8)]);
        contacts.take_over_drag(Some(1).into());
        assert!(!contacts.uses(7));
        assert!(!contacts.release(Some(0).into()));
        assert!(contacts.uses(8));
        assert!(contacts.release(Some(1).into()));
    }

    #[test]
    fn cancelled_drag_discards_the_promoted_slots_late_up() {
        let mut contacts = Contacts(vec![(down(0), 7), (down(1), 8), (down(2), 9)]);
        assert!(contacts.release(Some(0).into()));
        contacts.take_over_drag(Some(2).into());
        assert!(contacts.contains(2));
        assert!(!contacts.contains(1));
        contacts.cancel();
        contacts.0.push((down(3), 7));
        assert!(!contacts.release(Some(2).into()));
        assert!(contacts.contains(3));
    }

    #[test]
    fn unadmitted_contacts_cannot_release_a_new_gesture() {
        let mut contacts = Contacts(vec![(down(1), 7)]);
        assert!(!contacts.release(Some(0).into()));
        assert!(!contacts.contains(0));
        assert!(!contacts.uses(8));
        assert!(contacts.contains(1));
        assert!(contacts.uses(7));
        assert!(contacts.release(Some(1).into()));
        assert!(!contacts.contains(1));
        assert!(!contacts.release(Some(1).into()));
    }
}
