//! Filter releases at the grab boundary, after Smithay has updated the seat.
use crate::state::Nagi;
use smithay::{
    desktop::PopupPointerGrab,
    input::pointer::{self, GrabStartData, MotionEvent, PointerGrab, PointerInnerHandle},
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Point},
};

type Target = Option<(WlSurface, Point<f64, Logical>)>;
type Handle<'a> = PointerInnerHandle<'a, Nagi>;

pub(crate) enum ButtonGrab {
    Press {
        sequence: smithay::utils::Serial,
        start: GrabStartData<Nagi>,
        mapping: Option<crate::scene::SurfaceMapping>,
        epoch: u64,
    },
    Window(GrabStartData<Nagi>),
    Popup(PopupPointerGrab<Nagi>),
    Discard(GrabStartData<Nagi>),
}

macro_rules! forward_gestures {
    ($($name:ident: $event:ident),*) => {$(
        fn $name(&mut self, data: &mut Nagi, handle: &mut Handle<'_>, event: &pointer::$event) {
            handle.$name(data, event);
        }
    )*};
}

impl PointerGrab<Nagi> for ButtonGrab {
    fn motion(
        &mut self,
        data: &mut Nagi,
        handle: &mut Handle<'_>,
        focus: Target,
        event: &MotionEvent,
    ) {
        let (start, mapping, epoch) = match self {
            Self::Window(start) => {
                if event.location != handle.current_location() {
                    handle.motion(data, None, event);
                    data.drag_window(event.location - start.location);
                }
                return;
            }
            Self::Popup(_) if data.popup_grab.is_none() => {
                handle.unset_grab(self, data, event.serial, event.time, false);
                return;
            }
            Self::Popup(grab) => return grab.motion(data, handle, focus, event),
            Self::Discard(_) => unreachable!("synchronous release only"),
            Self::Press {
                start,
                mapping,
                epoch,
                ..
            } => (start, mapping, epoch),
        };
        // Keep the recipient fixed, not its position on a moving workspace.
        let target = start.focus.as_ref().and_then(|(surface, _)| {
            if *epoch != data.scene.geometry_epoch() {
                *mapping = data.scene.grab_mapping(surface, *mapping);
                *epoch = data.scene.geometry_epoch();
            }
            Some((surface.clone(), (*mapping)?.offset(event.location)))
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
        let forward = !data.pointer_state.suppress_release;
        match self {
            Self::Window(start) => {
                if event.state == smithay::backend::input::ButtonState::Released
                    && event.button == start.button
                {
                    data.finish_window_drag();
                }
                if !data.pointer_state.buttons.is_empty() {
                    return;
                }
            }
            Self::Popup(grab) => {
                if forward {
                    grab.button(data, handle, event);
                }
                return;
            }
            Self::Press { sequence, .. } => {
                if forward {
                    handle.button(data, event);
                }
                // Stale holds from a previous grab cannot extend this one.
                if data.pointer_state.holds_sequence(*sequence) {
                    return;
                }
            }
            Self::Discard(_) => {}
        }
        // In particular, a discarded release must not restore pending_focus.
        handle.unset_grab(self, data, event.serial, event.time, false);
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
        match self {
            Self::Press { start, .. } | Self::Window(start) | Self::Discard(start) => start,
            Self::Popup(grab) => grab.start_data(),
        }
    }

    fn unset(&mut self, data: &mut Nagi) {
        match self {
            Self::Press { .. } => {
                if matches!(data.drag, Some(crate::protocol::SeatDrag::Pointer(_))) {
                    // DnD owns these buttons now, including after cancellation.
                    for button in &mut data.pointer_state.buttons {
                        button.recipient = None;
                    }
                }
                data.invalidate_pointer();
            }
            Self::Window(_) => {
                data.finish_window_drag();
                data.reroute_pointer();
            }
            Self::Popup(grab) => grab.unset(data),
            Self::Discard(_) => {}
        }
    }
}
