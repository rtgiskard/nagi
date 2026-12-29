mod press;

use press::Press;
use smithay::{
    backend::input::{
        AbsolutePositionEvent, Axis, AxisSource, ButtonState, Event, InputBackend, InputEvent,
        InputTime, KeyState, KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent,
        PointerMotionEvent,
    },
    input::{
        keyboard::{FilterResult, keysyms},
        pointer::{AxisFrame, ButtonEvent, Focus, GrabStartData, MotionEvent, RelativeMotionEvent},
    },
    utils::{IsAlive, Logical, Physical, Point, Rectangle, SERIAL_COUNTER, Size},
};

use crate::{action::Action, backend::Backend, layout::FocusDirection, scene::Hit, state::Nagi};

#[derive(Default, PartialEq)]
enum Refresh {
    #[default]
    HitTest,
    Reroute,
    Current,
}

#[derive(Default)]
pub struct PointerState {
    hit: Option<Hit>,
    refresh: Refresh,
    tablets_dirty: bool,
    buttons: Vec<u32>,
}

pub(crate) fn clamp_pointer(
    position: Point<f64, Logical>,
    extent: Size<i32, Physical>,
    scale: f64,
) -> Point<f64, Logical> {
    (
        position.x.clamp(0., f64::from(extent.w - 1) / scale),
        position.y.clamp(0., f64::from(extent.h - 1) / scale),
    )
        .into()
}

// Preserve fractional wheel ticks separately for each device and axis.
pub(crate) struct ScrollScale {
    pub factor: f64,
    pub remainder: [f64; 2],
}

impl ScrollScale {
    fn steps(&mut self, axis: usize, amount: f64) -> i32 {
        let scaled = amount * self.factor + self.remainder[axis];
        let ticks = scaled.round();
        self.remainder[axis] = scaled - ticks;
        ticks as i32
    }
}

impl Nagi {
    pub(crate) fn reroute_pointer(&mut self) {
        self.pointer_state.refresh = Refresh::Reroute;
    }

    pub fn invalidate_pointer(&mut self) {
        // A geometry change must not downgrade a pending grab transition.
        if self.pointer_state.refresh == Refresh::Current {
            self.pointer_state.refresh = Refresh::HitTest;
        }
        self.pointer_state.tablets_dirty = true;
        self.touch_drag_dirty = self.touch_drag().is_some();
    }

    pub(crate) fn refresh_input_targets(&mut self) {
        self.refresh_pointer();
        if std::mem::take(&mut self.pointer_state.tablets_dirty) {
            self.refresh_tablets();
        }
        self.refresh_touch_drag();
    }

    pub(crate) fn press_start(
        &self,
        pointer: &smithay::input::pointer::PointerHandle<Self>,
        serial: smithay::utils::Serial,
    ) -> Option<GrabStartData<Self>> {
        pointer.with_grab(|active, grab| {
            let press = grab.downcast_ref::<Press>()?;
            if active != serial || !self.pointer_state.buttons.contains(&press.start.button) {
                return None;
            }
            let (origin, _) = press.start.focus.as_ref()?;
            self.scene.surface_mapping(origin)?;
            Some(press.start.clone())
        })?
    }

    pub fn refresh_pointer(&mut self) {
        if self.pointer_state.refresh == Refresh::Current {
            return;
        }
        let pointer = self.seat.get_pointer().expect("pointer device");
        self.dispatch_pointer(&pointer, pointer.current_location(), None, None);
    }

    pub(crate) fn sync_pointer_output(&mut self) {
        self.pointer_motion(InputTime::now(), None, |current, _| current);
    }

    fn pointer_motion(
        &mut self,
        time: InputTime,
        relative: Option<RelativeMotionEvent>,
        position: impl FnOnce(Point<f64, Logical>, Rectangle<i32, Logical>) -> Point<f64, Logical>,
    ) {
        let pointer = self.seat.get_pointer().expect("pointer device");
        let current = pointer.current_location();
        let location = if let Some(bounds) = self.scene.bounds() {
            let p = position(current, bounds);
            if self.direct_session() {
                clamp_pointer(p, self.scene.physical_size().unwrap(), self.scene.scale())
            } else {
                p
            }
        } else {
            current
        };
        self.dispatch_pointer(&pointer, location, Some(time), relative);
        if location != current
            && let Some(Backend::Drm(direct)) = &mut self.backend
        {
            direct.cursor_moved();
        }
    }

    fn dispatch_pointer(
        &mut self,
        pointer: &smithay::input::pointer::PointerHandle<Self>,
        location: Point<f64, Logical>,
        time: Option<InputTime>,
        relative: Option<RelativeMotionEvent>,
    ) {
        // Smithay discards dead grabs *inside* motion. Supply a fresh target
        // for the default grab that will receive that same event.
        let pressed = pointer.with_grab(|_, grab| {
            grab.is::<Press>()
                && grab
                    .start_data()
                    .focus
                    .as_ref()
                    .is_none_or(|(s, _)| s.alive())
        }) == Some(true);
        let hit = if pressed {
            None
        } else {
            self.scene.hit(location)
        };
        let refresh = std::mem::replace(&mut self.pointer_state.refresh, Refresh::Current);
        if time.is_none()
            && !pressed
            && refresh != Refresh::Reroute
            && hit == self.pointer_state.hit
            && pointer.current_focus().as_ref() == hit.as_ref().map(|h| &h.surface)
        {
            return;
        }
        self.pointer_state.hit = hit;
        let target = self
            .pointer_state
            .hit
            .as_ref()
            .filter(|h| {
                !matches!(&self.drag, Some(crate::protocol::SeatDrag::Pointer(drag)) if !drag.allows(&h.surface))
            })
            .map(|h| (h.surface.clone(), h.event_offset));
        let motion = MotionEvent {
            location,
            serial: SERIAL_COUNTER.next_serial(),
            time: time.unwrap_or_else(InputTime::now),
        };
        if let Some(relative) = relative {
            pointer.motion(self, target.clone(), &motion);
            pointer.relative_motion(self, target, &relative);
        } else {
            pointer.motion(self, target, &motion);
        }
        pointer.frame(self);
    }

    pub(crate) fn focus_input_window(
        &mut self,
        id: crate::window::WindowId,
        serial: smithay::utils::Serial,
    ) {
        self.change_focus(serial, |layout| {
            layout.focused_window() != Some(id) && layout.focus_window(id)
        });
    }

    pub(crate) fn pointer_absolute(&mut self, time: InputTime, position: Point<f64, Logical>) {
        self.pointer_motion(time, None, |_, _| position);
    }

    pub(crate) fn send_axis(&mut self, frame: AxisFrame) {
        self.refresh_pointer();
        let pointer = self.seat.get_pointer().expect("pointer device");
        pointer.axis(self, frame);
        pointer.frame(self);
    }

    pub fn process_input_event<I: InputBackend>(&mut self, event: InputEvent<I>) {
        match event {
            InputEvent::Keyboard { event, .. } => self.process_keyboard_event::<I>(event),
            InputEvent::PointerMotion { event, .. } => {
                let delta = event.delta();
                let time = event.time();
                self.pointer_motion(
                    time,
                    Some(RelativeMotionEvent {
                        delta,
                        delta_unaccel: event.delta_unaccel(),
                        time,
                    }),
                    |current, _| current + delta,
                );
            }
            InputEvent::PointerMotionAbsolute { event, .. } => {
                self.pointer_motion(event.time(), None, |_, bounds| {
                    event.position_transformed(bounds.size) + bounds.loc.to_f64()
                });
            }
            InputEvent::PointerButton { event, .. } => {
                let button = event.button_code();
                let pointer = self.seat.get_pointer().expect("pointer device");
                self.refresh_pointer();
                let serial = SERIAL_COUNTER.next_serial();
                if event.state() == ButtonState::Pressed {
                    if self.popup_grab.is_some()
                        && self.dismiss_outside_popup(
                            pointer.current_focus().as_ref(),
                            serial,
                            event.time(),
                        )
                    {
                        return;
                    }
                    self.pointer_state.buttons.push(button);
                } else {
                    let buttons = &mut self.pointer_state.buttons;
                    let Some(index) = buttons.iter().position(|&b| b == button) else {
                        return; // Consumed dismiss or already released on suspend.
                    };
                    buttons.swap_remove(index);
                }
                if event.state() == ButtonState::Pressed && !pointer.is_grabbed() {
                    let focus = self
                        .pointer_state
                        .hit
                        .as_ref()
                        .map(|hit| (hit.surface.clone(), hit.event_offset));
                    let start = GrabStartData {
                        focus,
                        button: event.button_code(),
                        location: pointer.current_location(),
                    };
                    let mapping = self.pointer_state.hit.as_ref().map(|h| h.mapping);
                    let press = Press {
                        start,
                        mapping,
                        epoch: self.scene.geometry_epoch(),
                    };
                    pointer.set_grab(self, press, serial, Focus::Keep);
                    if let Some(hit) = &self.pointer_state.hit {
                        self.focus_input_window(hit.window, serial);
                    }
                }
                if event.state() == ButtonState::Pressed && pointer.current_focus().is_some() {
                    self.popup_trigger = Some(serial);
                }
                pointer.button(
                    self,
                    &ButtonEvent {
                        button: event.button_code(),
                        state: event.state(),
                        serial,
                        time: event.time(),
                    },
                );
                self.sync_pointer_drag();
                pointer.frame(self);
            }
            InputEvent::PointerAxis { event, .. } => self.send_axis(axis_frame::<I>(&event, None)),
            _ => {}
        }
    }

    pub(crate) fn suspend_input(&mut self) {
        self.popup_trigger = None;
        self.cancel_pointer_drag();
        let keyboard = self.seat.get_keyboard().expect("keyboard device");
        let time = InputTime::from_millis(0);
        for code in keyboard.pressed_keys() {
            let serial = SERIAL_COUNTER.next_serial();
            keyboard.input(
                self,
                code,
                KeyState::Released,
                serial,
                time,
                |state, _, _| {
                    if state.consumed_keys.contains(&code) {
                        FilterResult::Intercept(())
                    } else {
                        FilterResult::Forward
                    }
                },
            );
        }

        self.consumed_keys.clear();
        let pointer = self.seat.get_pointer().expect("pointer device");
        while let Some(button) = self.pointer_state.buttons.pop() {
            pointer.button(
                self,
                &ButtonEvent {
                    button,
                    state: ButtonState::Released,
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                },
            );
        }
        self.sync_pointer_drag();
        pointer.frame(self);
    }

    fn process_keyboard_event<I>(&mut self, event: I::KeyboardKeyEvent)
    where
        I: InputBackend,
    {
        let code = event.key_code();
        let keyboard = self.seat.get_keyboard().expect("keyboard device");
        let serial = SERIAL_COUNTER.next_serial();
        let time = event.time();
        let pressed = event.state() == KeyState::Pressed;
        let direct = self.direct_session();
        let action = keyboard.input(
            self,
            code,
            event.state(),
            serial,
            time,
            move |state, mods, key| {
                if let Some(index) = state.consumed_keys.iter().position(|key| *key == code) {
                    if !pressed {
                        state.consumed_keys.swap_remove(index);
                    }
                    return FilterResult::Intercept(None);
                }
                if !pressed {
                    return FilterResult::Forward;
                }
                let sym = key.modified_sym();
                if direct && mods.ctrl && mods.alt {
                    // XKB may translate Ctrl+Alt+Fn to XF86Switch_VT_n.
                    let raw = key.raw_latin_sym_or_raw_current_sym().unwrap_or(sym).raw();
                    match raw {
                        keysyms::KEY_F1..=keysyms::KEY_F12 => {
                            state.switch_vt((raw - keysyms::KEY_F1 + 1) as i32)
                        }
                        keysyms::KEY_BackSpace => state.loop_signal.stop(),
                        _ => return FilterResult::Forward,
                    }
                    state.consumed_keys.push(code);
                    return FilterResult::Intercept(None);
                }
                state.popup_trigger = Some(serial);
                if state
                    .popup_grab
                    .as_ref()
                    .is_some_and(|grab| !grab.has_ended())
                {
                    return FilterResult::Forward;
                }
                let action = match sym {
                    value if value == keysyms::KEY_Escape.into() => Some(Action::CloseFocused),
                    value if value == keysyms::KEY_Left.into() => {
                        Some(Action::Focus(FocusDirection::Left))
                    }
                    value if value == keysyms::KEY_Right.into() => {
                        Some(Action::Focus(FocusDirection::Right))
                    }
                    value if value == keysyms::KEY_Up.into() => {
                        Some(Action::Focus(FocusDirection::Up))
                    }
                    value if value == keysyms::KEY_Down.into() => {
                        Some(Action::Focus(FocusDirection::Down))
                    }
                    _ => None,
                };
                if action.is_some() {
                    state.popup_trigger = None;
                    state.consumed_keys.push(code);
                    FilterResult::Intercept(action)
                } else {
                    FilterResult::Forward
                }
            },
        );
        if let Some(action) = action.flatten() {
            self.execute_action(action);
        }
    }
}

pub(crate) fn axis_frame<I: InputBackend>(
    event: &I::PointerAxisEvent,
    mut scale: Option<&mut ScrollScale>,
) -> AxisFrame {
    let source = event.source();
    let factor = scale.as_ref().map_or(1.0, |s| s.factor);
    let mut frame = AxisFrame::new(event.time()).source(source);
    for (index, axis) in [Axis::Horizontal, Axis::Vertical].into_iter().enumerate() {
        frame = frame.relative_direction(axis, event.relative_direction(axis));
        let steps = event.amount_v120(axis);
        if let Some(amount) = event.amount(axis).or_else(|| steps.map(|s| s / 8.0)) {
            frame = frame.value(axis, amount * factor);
            if source == AxisSource::Finger && amount == 0.0 {
                frame = frame.stop(axis);
            }
        }
        if let Some(amount) = steps {
            let ticks = scale
                .as_deref_mut()
                .map_or(amount as i32, |s| s.steps(index, amount));
            if ticks != 0 {
                frame = frame.v120(axis, ticks);
            }
        }
    }
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fine_wheel_steps_accumulate_independently_across_axes() {
        let mut wheel = ScrollScale {
            factor: 0.25,
            remainder: [0.0; 2],
        };
        assert_eq!(wheel.steps(0, 1.0), 0);
        assert_eq!(wheel.steps(1, -1.0), 0);
        assert_eq!((0..3).map(|_| wheel.steps(0, 1.0)).sum::<i32>(), 1);
        assert_eq!(wheel.steps(1, -3.0), -1);
    }

    #[test]
    fn pointer_stays_on_screen_after_switching_to_a_smaller_output() {
        let bounds = (800, 600).into();
        assert_eq!(
            clamp_pointer((1919., 1079.).into(), bounds, 1.),
            (799., 599.).into()
        );
        assert_eq!(
            clamp_pointer((-3., 600.).into(), bounds, 1.),
            (0., 599.).into()
        );
        assert_eq!(
            clamp_pointer((23.5, 82.25).into(), bounds, 1.),
            (23.5, 82.25).into()
        );
        for scale in [0.5, 1.25, 2.] {
            let p = clamp_pointer((4000., 4000.).into(), (1920, 1080).into(), scale);
            assert_eq!(
                p.to_physical_precise_round::<_, i32>(scale),
                (1919, 1079).into()
            );
        }
    }
}
