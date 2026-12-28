use smithay::{
    backend::input::{InputTime, TouchSlot},
    desktop::{PopupPointerGrab, PopupUngrabStrategy},
    input::touch::{
        DownEvent, GrabStartData, MotionEvent, OrientationEvent, ShapeEvent, TouchGrab,
        TouchHandle, TouchInnerHandle, TouchTarget, UpEvent,
    },
    reexports::{
        input::Device,
        wayland_server::{Client, Resource, protocol::wl_surface::WlSurface},
    },
    utils::{IsAlive, Logical, Point, SERIAL_COUNTER, Serial},
};

use std::cell::Cell;

use crate::{
    scene::{Scene, SurfaceMapping},
    state::Nagi,
};

// Only downs admitted on the current output belong to the seat's gesture.
// libinput's seat slots are unique across devices, including single-touch ones.
pub(super) struct Contacts<D>(Vec<(DownEvent, D)>);

impl<D> Default for Contacts<D> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<D: PartialEq> Contacts<D> {
    pub(super) fn uses(&self, device: &D) -> bool {
        self.0.iter().any(|(_, d)| d == device)
    }

    pub(super) fn contains(&self, slot: u32) -> bool {
        self.0.iter().any(|(e, _)| e.slot == Some(slot).into())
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
    pub(crate) fn cancel_dead_touch_drag(&mut self) {
        if self.touch_drag.as_ref().is_some_and(|drag| !drag.alive()) {
            self.cancel_touch();
        }
    }

    pub(super) fn finish_touch_frame(&mut self) {
        let Some(touch) = self.seat.get_touch() else {
            return;
        };
        while let Some(client) = self.direct().devices.completed_touches.pop() {
            send_frame(&touch, &client);
        }
        if touch.is_grabbed() {
            touch.frame(self);
        }
    }

    pub(super) fn touch_down(
        &mut self,
        device: Device,
        slot: u32,
        location: Point<f64, Logical>,
        time: InputTime,
    ) {
        let Some(touch) = self.seat.get_touch() else {
            return;
        };
        if self.touch_drag.is_some() {
            return;
        }
        let first = match touch.with_grab(|_, grab| {
            grab.downcast_ref::<ContactGrab>()
                .and_then(|grab| grab.mapping(&self.scene))
        }) {
            None => true,
            Some(Some(_)) => false,
            Some(None) => {
                // Retire the stale gesture before admitting this slot or issuing its serial.
                self.cancel_touch();
                true
            }
        };
        let event = DownEvent {
            slot: Some(slot).into(),
            location,
            serial: SERIAL_COUNTER.next_serial(),
            time,
        };
        if first || self.popup_grab.is_some() {
            let hit = self.scene.hit(location);
            if self.dismiss_popup_on_touch(hit.as_ref().map(|h| &h.surface), event.serial, time) {
                return;
            }
            if first {
                let Some(hit) = hit else { return };
                let Some(client) = hit.surface.client() else {
                    return;
                };
                let epoch = self.scene.geometry_epoch();
                if self.popup_grab.is_none() {
                    self.focus_input_window(hit.window, event.serial);
                }
                // A new gesture on this client shares the unfinished libinput frame.
                self.direct()
                    .devices
                    .completed_touches
                    .retain(|c| c.id() != client.id());
                let grab = ContactGrab::new(&event, hit.surface, client, epoch, hit.mapping);
                touch.set_grab(self, grab, event.serial);
            }
        }
        self.direct()
            .devices
            .contacts
            .0
            .push((event.clone(), device));
        self.popup_trigger = Some(event.serial);
        touch.down(self, None, &event);
    }

    // Match PopupPointerGrab's same-client rule, including subsurfaces. Never
    // activate the window under a dismissing touch or pass its down through.
    fn dismiss_popup_on_touch(
        &mut self,
        hit: Option<&WlSurface>,
        serial: Serial,
        time: InputTime,
    ) -> bool {
        let Some(grab) = &mut self.popup_grab else {
            return false;
        };
        let pointer = self.seat.get_pointer().expect("pointer device");
        if pointer.with_grab(|_, g| g.is::<PopupPointerGrab<Self>>()) != Some(true) {
            self.popup_grab = None;
            return false;
        }
        if grab.has_ended() {
            self.popup_grab = None;
            pointer.unset_grab(self, serial, time);
            return false;
        }
        if let Some(hit) = hit
            && let Some(popup) = grab.current_grab()
            && popup.id().same_client_as(&hit.id())
        {
            return false;
        }
        grab.ungrab(PopupUngrabStrategy::All);
        self.popup_grab = None;
        // PopupPointerGrab restores the keyboard to the root on unset.
        pointer.unset_grab(self, serial, time);
        self.invalidate_scene();
        self.request_redraw();
        true
    }

    pub(super) fn touch_motion(
        &mut self,
        slot: u32,
        location: Point<f64, Logical>,
        time: InputTime,
    ) {
        let Some((contact, _)) = self
            .direct()
            .devices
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
        let focus = self.touch_drag.as_ref().and_then(|drag| {
            self.scene
                .hit(location)
                .filter(|h| drag.allows(&h.surface))
                .map(|h| (h.surface, h.event_offset))
        });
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
        if self.touch_drag.is_none() || !self.touch_drag_dirty {
            return;
        }
        if let Some((contact, _)) = self.direct().devices.contacts.0.first() {
            let (slot, location) = (contact.slot, contact.location);
            self.dispatch_touch_motion(slot, location, InputTime::now());
        }
    }

    pub(super) fn touch_up(&mut self, slot: u32, time: InputTime) {
        self.cancel_dead_touch_drag();
        self.refresh_touch_drag();
        let slot = Some(slot).into();
        if self.direct().devices.contacts.release(slot) {
            let touch = self.seat.get_touch().expect("active touch");
            touch.up(
                self,
                &UpEvent {
                    slot,
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                },
            );
            self.touch_drag = None;
        }
    }

    pub(super) fn cancel_touch(&mut self) {
        if self.direct().devices.contacts.0.is_empty() {
            return;
        }
        let touch = self.seat.get_touch().expect("active touch");
        // DnDGrab only commits on up; cancellation disables the offer and leaves.
        if self.touch_drag.take().is_some() {
            self.direct().devices.contacts.cancel();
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

    fn mapping(&self, scene: &Scene) -> Option<SurfaceMapping> {
        let surface = self.target();
        if !surface.alive() {
            return None;
        }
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
        self.target().up(&data.seat.clone(), data, event);
        self.pending = true;
        let Some((next, _)) = data.direct().devices.contacts.0.first() else {
            self.start.focus = None;
            data.direct()
                .devices
                .completed_touches
                .push(self.client.clone());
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
        let Some(mapping) = self.mapping(&data.scene) else {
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
        let dragging = data.touch_drag.is_some();
        let contacts = &mut data.direct().devices.contacts;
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

    fn down(slot: u32) -> DownEvent {
        DownEvent {
            slot: Some(slot).into(),
            location: (10., 20.).into(),
            serial: (slot + 1).into(),
            time: InputTime::from_millis(0),
        }
    }

    #[test]
    fn drag_takeover_ignores_removal_and_release_of_other_fingers() {
        let mut contacts = Contacts(vec![(down(0), 7), (down(1), 8)]);
        contacts.take_over_drag(Some(1).into());
        assert!(!contacts.uses(&7));
        assert!(!contacts.release(Some(0).into()));
        assert!(contacts.uses(&8));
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
        assert!(!contacts.uses(&8));
        assert!(contacts.contains(1));
        assert!(contacts.uses(&7));
        assert!(contacts.release(Some(1).into()));
        assert!(!contacts.contains(1));
        assert!(!contacts.release(Some(1).into()));
    }
}
