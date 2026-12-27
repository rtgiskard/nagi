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
};

use crate::state::Nagi;

impl Nagi {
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
                let keyboard = self.seat.get_keyboard().expect("keyboard device");
                let serial = SERIAL_COUNTER.next_serial();
                if event.state() == ButtonState::Pressed
                    && !pointer.is_grabbed()
                    && let Some((window, _)) = self
                        .space
                        .element_under(pointer.current_location())
                        .map(|(window, location)| (window.clone(), location))
                {
                    self.space.raise_element(&window, true);
                    window.set_activated(true);
                    window
                        .toplevel()
                        .expect("xdg toplevel")
                        .send_pending_configure();
                    keyboard.set_focus(
                        self,
                        Some(
                            window
                                .toplevel()
                                .expect("xdg toplevel")
                                .wl_surface()
                                .clone(),
                        ),
                        serial,
                    );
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
        let first_surface = self.space.elements().next().map(|window| {
            let surface = window
                .toplevel()
                .expect("xdg toplevel")
                .wl_surface()
                .clone();
            window.set_activated(true);
            window
                .toplevel()
                .expect("xdg toplevel")
                .send_pending_configure();
            surface
        });
        let keyboard = self.seat.get_keyboard().expect("keyboard device");
        if keyboard.current_focus().is_none()
            && let Some(surface) = first_surface
        {
            keyboard.set_focus(self, Some(surface), serial);
        }
        keyboard.input::<(), _>(
            self,
            event.key_code(),
            event.state(),
            serial,
            time,
            move |state, _mods, key| {
                if pressed
                    && key.modified_sym() == keysyms::KEY_Escape.into()
                    && let Some(surface) = state
                        .seat
                        .get_keyboard()
                        .and_then(|keyboard| keyboard.current_focus())
                    && let Some(window) = state.space.elements().find(|window| {
                        window
                            .toplevel()
                            .is_some_and(|toplevel| toplevel.wl_surface() == &surface)
                    })
                {
                    window.toplevel().expect("xdg toplevel").send_close();
                }
                FilterResult::Forward
            },
        );
    }
}
