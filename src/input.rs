use smithay::{
    backend::input::{
        AbsolutePositionEvent, Axis, AxisSource, ButtonState, Event, InputBackend, InputEvent,
        KeyState, KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent, PointerMotionEvent,
    },
    desktop::WindowSurfaceType,
    input::{
        keyboard::{FilterResult, keysyms},
        pointer::{AxisFrame, ButtonEvent, MotionEvent, RelativeMotionEvent},
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Clock, Logical, Monotonic, Point, Rectangle, SERIAL_COUNTER},
    wayland::seat::WaylandFocus,
};

use crate::{action::Action, backend::Backend, layout::FocusDirection, state::Nagi};

fn clamp_pointer(
    mut position: Point<f64, Logical>,
    bounds: Rectangle<i32, Logical>,
) -> Point<f64, Logical> {
    // The right and bottom edges are outside the last addressable pixel.
    let origin = bounds.loc.to_f64();
    position.x = position
        .x
        .clamp(origin.x, origin.x + (bounds.size.w - 1).max(0) as f64);
    position.y = position
        .y
        .clamp(origin.y, origin.y + (bounds.size.h - 1).max(0) as f64);
    position
}

impl Nagi {
    pub fn surface_under(
        &self,
        position: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        self.space
            .element_under(position)
            .and_then(|(window, location)| {
                window
                    .surface_under(position - location.to_f64(), WindowSurfaceType::ALL)
                    .map(|(surface, surface_position)| {
                        (surface, (surface_position + location).to_f64())
                    })
            })
    }

    pub(crate) fn sync_pointer_output(&mut self) {
        let time = Clock::<Monotonic>::new().now().as_millis();
        self.pointer_motion(time, None, |current, _| current);
    }

    fn pointer_motion(
        &mut self,
        time: u32,
        relative: Option<RelativeMotionEvent>,
        position: impl FnOnce(Point<f64, Logical>, Rectangle<i32, Logical>) -> Point<f64, Logical>,
    ) {
        let pointer = self.seat.get_pointer().expect("pointer device");
        let current = pointer.current_location();
        let bounds = self
            .space
            .outputs()
            .next()
            .and_then(|output| self.space.output_geometry(output));
        let (location, target) = if let Some(bounds) = bounds {
            let mut location = position(current, bounds);
            if self.direct_session() {
                location = clamp_pointer(location, bounds);
            }
            (location, self.surface_under(location))
        } else {
            (current, None)
        };
        let motion = MotionEvent {
            location,
            serial: SERIAL_COUNTER.next_serial(),
            time,
        };
        if let Some(relative) = relative {
            pointer.motion(self, target.clone(), &motion);
            pointer.relative_motion(self, target, &relative);
        } else {
            pointer.motion(self, target, &motion);
        }
        pointer.frame(self);
        if location != current
            && let Some(Backend::Drm(direct)) = &mut self.backend
        {
            direct.cursor_moved();
        }
    }

    pub fn process_input_event<I: InputBackend>(&mut self, event: InputEvent<I>) {
        match event {
            InputEvent::Keyboard { event, .. } => self.process_keyboard_event::<I>(event),
            InputEvent::PointerMotion { event, .. } => {
                let delta = event.delta();
                self.pointer_motion(
                    event.time_msec(),
                    Some(RelativeMotionEvent {
                        delta,
                        delta_unaccel: event.delta_unaccel(),
                        utime: event.time(),
                    }),
                    |current, _| current + delta,
                );
            }
            InputEvent::PointerMotionAbsolute { event, .. } => {
                self.pointer_motion(event.time_msec(), None, |_, bounds| {
                    event.position_transformed(bounds.size) + bounds.loc.to_f64()
                });
            }
            InputEvent::PointerButton { event, .. } => {
                let pointer = self.seat.get_pointer().expect("pointer device");
                let serial = SERIAL_COUNTER.next_serial();
                if event.state() == ButtonState::Pressed
                    && !pointer.is_grabbed()
                    && let Some((window, _)) = self.space.element_under(pointer.current_location())
                    && let Some(surface) = window.wl_surface()
                    && let Some(id) = self.windows.id_for_surface(&surface)
                {
                    self.focus_window_with_serial(id, serial);
                }
                pointer.button(
                    self,
                    &ButtonEvent {
                        button: event.button_code(),
                        state: event.state(),
                        serial,
                        time: Event::time_msec(&event),
                    },
                );
                pointer.frame(self);
            }
            InputEvent::PointerAxis { event, .. } => {
                let pointer = self.seat.get_pointer().expect("pointer device");
                let time = Event::time_msec(&event);
                let source = event.source();
                let mut frame = AxisFrame::new(time).source(source);
                for axis in [Axis::Horizontal, Axis::Vertical] {
                    frame = frame.relative_direction(axis, event.relative_direction(axis));
                    let steps = event.amount_v120(axis);
                    if let Some(amount) = event.amount(axis).or_else(|| steps.map(|s| s / 8.0)) {
                        frame = frame.value(axis, amount);
                        if source == AxisSource::Finger && amount == 0.0 {
                            frame = frame.stop(axis);
                        }
                    }
                    if let Some(amount) = steps {
                        frame = frame.v120(axis, amount as i32);
                    }
                }
                pointer.axis(self, frame);
                pointer.frame(self);
            }
            _ => {}
        }
    }

    pub(crate) fn suspend_input(&mut self, buttons: &[u32]) {
        let keyboard = self.seat.get_keyboard().expect("keyboard device");
        for code in keyboard.pressed_keys() {
            let serial = SERIAL_COUNTER.next_serial();
            keyboard.input(self, code, KeyState::Released, serial, 0, |state, _, _| {
                if state.consumed_keys.contains(&code) {
                    FilterResult::Intercept(())
                } else {
                    FilterResult::Forward
                }
            });
        }

        self.consumed_keys.clear();
        let pointer = self.seat.get_pointer().expect("pointer device");
        for &button in buttons {
            pointer.button(
                self,
                &ButtonEvent {
                    button,
                    state: ButtonState::Released,
                    serial: SERIAL_COUNTER.next_serial(),
                    time: 0,
                },
            );
        }
        pointer.frame(self);
    }

    fn process_keyboard_event<I>(&mut self, event: I::KeyboardKeyEvent)
    where
        I: InputBackend,
    {
        let code = event.key_code();
        let keyboard = self.seat.get_keyboard().expect("keyboard device");
        let serial = SERIAL_COUNTER.next_serial();
        let time = Event::time_msec(&event);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_stays_on_screen_after_switching_to_a_smaller_output() {
        let bounds = Rectangle::new((0, 0).into(), (800, 600).into());
        assert_eq!(
            clamp_pointer((1919., 1079.).into(), bounds),
            (799., 599.).into()
        );
        assert_eq!(clamp_pointer((-3., 600.).into(), bounds), (0., 599.).into());
        assert_eq!(
            clamp_pointer((23.5, 82.25).into(), bounds),
            (23.5, 82.25).into()
        );
    }
}
