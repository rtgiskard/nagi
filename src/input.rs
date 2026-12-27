use smithay::{
    backend::input::{
        AbsolutePositionEvent, ButtonState, Event, InputBackend, InputEvent, KeyState,
        KeyboardKeyEvent, PointerButtonEvent,
    },
    input::{
        keyboard::{FilterResult, keysyms},
        pointer::{ButtonEvent, MotionEvent},
    },
    utils::SERIAL_COUNTER,
    wayland::seat::WaylandFocus,
};

use crate::{action::Action, layout::FocusDirection, state::Nagi};

use smithay::{
    desktop::WindowSurfaceType,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Point},
};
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
                        time: Event::time(&event).try_into().unwrap_or(u32::MAX),
                    },
                );
                pointer.frame(self);
            }
            InputEvent::PointerButton { event, .. } => {
                let pointer = self.seat.get_pointer().expect("pointer device");
                let serial = SERIAL_COUNTER.next_serial();
                let target = self
                    .space
                    .element_under(pointer.current_location())
                    .and_then(|(window, _)| window.wl_surface())
                    .as_ref()
                    .and_then(|surface| self.windows.id_for_surface(surface));
                if event.state() == ButtonState::Pressed
                    && !pointer.is_grabbed()
                    && let Some(id) = target
                {
                    self.focus_window_with_serial(id, serial);
                }
                pointer.button(
                    self,
                    &ButtonEvent {
                        button: event.button_code(),
                        state: event.state(),
                        serial,
                        time: Event::time(&event).try_into().unwrap_or(u32::MAX),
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
        let time = Event::time(&event).try_into().unwrap_or(u32::MAX);
        let pressed = event.state() == KeyState::Pressed;
        if self.windows.focused().is_none()
            && let Some(id) = self.layout.focused_window()
        {
            self.focus_window_with_serial(id, serial);
        }

        let keyboard = self.seat.get_keyboard().expect("keyboard device");
        keyboard.input::<(), _>(
            self,
            event.key_code(),
            event.state(),
            serial,
            time,
            move |state, _mods, key| {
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
                if let Some(action) = action {
                    state.execute_action(action);
                }
                FilterResult::Forward
            },
        );
    }
}
