//! Implicit pointer grab. Keep the recipient fixed, not its position on a
//! moving workspace. Smithay still owns buttons, serials and grab replacement.
use crate::state::Nagi;
use smithay::{
    input::pointer::{self, GrabStartData, MotionEvent, PointerGrab, PointerInnerHandle},
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Point},
};

type Target = Option<(WlSurface, Point<f64, Logical>)>;
type Handle<'a> = PointerInnerHandle<'a, Nagi>;

pub(super) struct Press {
    pub start: GrabStartData<Nagi>,
    pub mapping: Option<crate::scene::SurfaceMapping>,
    pub epoch: u64,
}

macro_rules! forward_gestures {
    ($($name:ident: $event:ident),*) => {$(
        fn $name(&mut self, data: &mut Nagi, handle: &mut Handle<'_>, event: &pointer::$event) {
            handle.$name(data, event);
        }
    )*};
}

impl PointerGrab<Nagi> for Press {
    fn motion(&mut self, data: &mut Nagi, handle: &mut Handle<'_>, _: Target, event: &MotionEvent) {
        let target = self.start.focus.as_ref().and_then(|(surface, _)| {
            if self.epoch != data.scene.geometry_epoch() {
                self.mapping = data.scene.surface_mapping(surface);
                self.epoch = data.scene.geometry_epoch();
            }
            Some((surface.clone(), self.mapping?.offset(event.location)))
        });
        if event.location != handle.current_location() || target != handle.current_focus() {
            handle.motion(data, target, event);
        }
    }

    fn relative_motion(
        &mut self,
        data: &mut Nagi,
        handle: &mut Handle<'_>,
        _: Target,
        event: &pointer::RelativeMotionEvent,
    ) {
        handle.relative_motion(data, handle.current_focus(), event);
    }

    fn button(&mut self, data: &mut Nagi, handle: &mut Handle<'_>, event: &pointer::ButtonEvent) {
        handle.button(data, event);
        if handle.current_pressed().is_empty() {
            handle.unset_grab(self, data, event.serial, event.time, false);
        }
    }

    fn axis(&mut self, data: &mut Nagi, handle: &mut Handle<'_>, frame: pointer::AxisFrame) {
        handle.axis(data, frame);
    }

    fn frame(&mut self, data: &mut Nagi, handle: &mut Handle<'_>) {
        handle.frame(data);
    }

    forward_gestures! {
        gesture_swipe_begin: GestureSwipeBeginEvent,
        gesture_swipe_update: GestureSwipeUpdateEvent,
        gesture_swipe_end: GestureSwipeEndEvent,
        gesture_pinch_begin: GesturePinchBeginEvent,
        gesture_pinch_update: GesturePinchUpdateEvent,
        gesture_pinch_end: GesturePinchEndEvent,
        gesture_hold_begin: GestureHoldBeginEvent,
        gesture_hold_end: GestureHoldEndEvent
    }

    fn start_data(&self) -> &GrabStartData<Nagi> {
        &self.start
    }

    fn unset(&mut self, data: &mut Nagi) {
        data.invalidate_pointer();
    }
}
