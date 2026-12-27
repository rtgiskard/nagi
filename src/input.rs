use smithay::{
    backend::input::{
        AbsolutePositionEvent, ButtonState, Event, InputBackend, InputEvent, KeyState,
        KeyboardKeyEvent, PointerButtonEvent,
    },
    desktop::WindowSurfaceType,
    input::{
        keyboard::{FilterResult, keysyms},
        pointer::{ButtonEvent, MotionEvent},
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Point, SERIAL_COUNTER},
    wayland::seat::WaylandFocus,
};

use crate::{action::Action, layout::FocusDirection, state::Nagi};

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

    pub fn process_input_event<I: InputBackend>(&mut self, event: InputEvent<I>) {
        match event {
            InputEvent::Keyboard { event, .. } => self.process_keyboard_event::<I>(event),
            InputEvent::PointerMotionAbsolute { event, .. } => {
                let Some(output) = self.space.outputs().next() else {
                    return;
                };
                let output_geometry = self.space.output_geometry(output).expect("output geometry");
                let position =
                    event.position_transformed(output_geometry.size) + output_geometry.loc.to_f64();
                let pointer = self.seat.get_pointer().expect("pointer device");
                let serial = SERIAL_COUNTER.next_serial();
                pointer.motion(
                    self,
                    self.surface_under(position),
                    &MotionEvent {
                        location: position,
                        serial,
                        time: Event::time_msec(&event),
                    },
                );
                pointer.frame(self);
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
            _ => {}
        }
    }

    fn process_keyboard_event<I>(&mut self, event: I::KeyboardKeyEvent)
    where
        I: InputBackend,
    {
        let serial = SERIAL_COUNTER.next_serial();
        let time = Event::time_msec(&event);
        let pressed = event.state() == KeyState::Pressed;
        let code = event.key_code();
        let keyboard = self.seat.get_keyboard().expect("keyboard device");
        let action = keyboard.input(
            self,
            code,
            event.state(),
            serial,
            time,
            move |state, _mods, key| {
                if let Some(index) = state.consumed_keys.iter().position(|key| *key == code) {
                    if !pressed {
                        state.consumed_keys.swap_remove(index);
                    }
                    return FilterResult::Intercept(None);
                }
                if !pressed {
                    return FilterResult::Forward;
                }
                let action = match key.modified_sym() {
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
