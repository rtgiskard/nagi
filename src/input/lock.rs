use super::*;
use smithay::input::{keyboard::KeyboardSource, touch};

impl Nagi {
    // Lock input is output-local. Never run desktop hit tests, activation,
    // shortcut filters, or the input method's keyboard grab on these events.
    pub(crate) fn lock_input<I: InputBackend>(&mut self, event: InputEvent<I>) {
        match event {
            InputEvent::Keyboard { event } => {
                self.lock_key(event.key_code(), event.state(), event.time());
            }
            InputEvent::PointerMotion { event } => {
                let pointer = self.seat.get_pointer().unwrap();
                self.lock_motion(pointer.current_location() + event.delta(), event.time());
            }
            InputEvent::PointerMotionAbsolute { event } => {
                if let Some(bounds) = self.scene.bounds() {
                    self.lock_motion(event.position_transformed(bounds.size), event.time());
                }
            }
            InputEvent::PointerButton { event } => {
                let pointer = self.seat.get_pointer().unwrap();
                self.lock_motion(pointer.current_location(), event.time());
                let button = ButtonEvent {
                    button: event.button_code(),
                    state: event.state(),
                    time: event.time(),
                    serial: SERIAL_COUNTER.next_serial(),
                };
                if button.state == ButtonState::Released {
                    let Some(held) = self.pointer_state.take_button(button.button) else {
                        return;
                    };
                    self.release_button(&pointer, held, &button);
                } else {
                    let Some(owner) = self.lock_input_surface() else {
                        return;
                    };
                    if pointer.current_focus().as_ref() != Some(&owner) {
                        return;
                    }
                    self.pointer_state.buttons.push(HeldButton {
                        code: button.button,
                        serial: button.serial,
                        sequence: button.serial,
                        recipient: Some(owner),
                    });
                    pointer.button(self, &button);
                }
                pointer.frame(self);
            }
            InputEvent::PointerAxis { event } => {
                let pointer = self.seat.get_pointer().unwrap();
                if let Some(owner) = self.lock_input_surface()
                    && pointer.current_focus().as_ref() == Some(&owner)
                    && let Some(frame) =
                        axis_frame::<I>(&event, &mut self.pointer_state.scroll, None).frame
                {
                    pointer.axis(self, frame);
                    pointer.frame(self);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn lock_key(&mut self, code: Keycode, state: KeyState, time: InputTime) {
        let keyboard = self.seat.get_keyboard().unwrap();
        if state == KeyState::Pressed {
            let Some(owner) = self.lock_input_surface() else {
                return;
            };
            if keyboard.current_focus().as_ref() != Some(&owner) {
                return;
            }
        }
        if let Some(((), changed)) =
            keyboard.input_intercept(KeyboardSource::MAIN, self, code, state, |_, _, _| ())
        {
            keyboard.input_forward_bypassing_grab(
                self,
                code,
                state,
                SERIAL_COUNTER.next_serial(),
                time,
                changed,
            );
        }
    }

    pub(crate) fn lock_motion(&mut self, location: Point<f64, Logical>, time: InputTime) {
        let Some(size) = self.scene.physical_size() else {
            return;
        };
        let pointer = self.seat.get_pointer().unwrap();
        let location = clamp_pointer(location, size, self.scene.scale());
        let target = self.lock_input_surface().map(|s| (s, Default::default()));
        let moved = pointer.current_location() != location;
        pointer.motion(
            self,
            target,
            &MotionEvent {
                location,
                time,
                serial: SERIAL_COUNTER.next_serial(),
            },
        );
        pointer.frame(self);
        if moved && let Some(Backend::Drm(direct)) = &mut self.backend {
            direct.cursor_moved(self.scene.layout.active_output());
        }
    }

    pub(crate) fn lock_touch_down(
        &mut self,
        slot: u32,
        location: Point<f64, Logical>,
        time: InputTime,
    ) {
        if let Some(surface) = self.lock_input_surface()
            && let Some(touch) = self.seat.get_touch()
        {
            touch.down(
                self,
                Some((surface, Default::default())),
                &touch::DownEvent {
                    slot: Some(slot).into(),
                    location,
                    time,
                    serial: SERIAL_COUNTER.next_serial(),
                },
            );
        }
    }

    pub(crate) fn lock_touch_motion(
        &mut self,
        slot: u32,
        location: Point<f64, Logical>,
        time: InputTime,
    ) {
        if let Some(touch) = self.seat.get_touch() {
            touch.motion(
                self,
                None,
                &touch::MotionEvent {
                    slot: Some(slot).into(),
                    location,
                    time,
                },
            );
        }
    }

    pub(crate) fn lock_touch_up(&mut self, slot: u32, time: InputTime) {
        if let Some(touch) = self.seat.get_touch() {
            touch.up(
                self,
                &touch::UpEvent {
                    slot: Some(slot).into(),
                    time,
                    serial: SERIAL_COUNTER.next_serial(),
                },
            );
        }
    }
}
