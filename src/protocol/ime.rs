use crate::state::Nagi;
use smithay::{
    backend::{
        input::{Event, InputEvent, KeyState, KeyboardKeyEvent},
        renderer::utils::with_renderer_surface_state,
    },
    input::keyboard::KeyboardTarget,
    reexports::wayland_server::{DisplayHandle, protocol::wl_surface::WlSurface},
    utils::{Logical, Rectangle, SERIAL_COUNTER},
    wayland::{
        input_method::{
            InputMethodHandler, InputMethodManagerState, InputMethodSeat, PopupSurface,
        },
        text_input::{TextInputActivation, TextInputManagerState},
        virtual_keyboard::{
            VirtualKeyboardBackend, VirtualKeyboardDevice, VirtualKeyboardHandler,
            VirtualKeyboardManagerState, VirtualKeyboardSpecialEvent,
        },
    },
};

impl Nagi {
    pub(crate) fn register_input_method(display: &DisplayHandle) {
        TextInputManagerState::new::<Self>(display);
        // Only the compositor-created socket may read surrounding text, grab
        // keys or return unhandled keys. A normal display connection cannot.
        InputMethodManagerState::new::<Self, _>(display, super::client::is_input_method);
        VirtualKeyboardManagerState::new::<Self, _>(display, super::client::is_input_method);
    }

    fn input_popup_changed(&mut self) {
        self.scene.invalidate_surface_input();
        self.invalidate_pointer();
        self.request_redraw();
    }

    pub(super) fn input_popup_commit(&mut self, root: &WlSurface) {
        if self.scene.commit_input_popup(root) {
            self.input_popup_changed();
        }
    }

    pub(super) fn dismiss_input_popup(&mut self) {
        if self.scene.clear_input_popup() {
            self.input_popup_changed();
        }
    }
}

// Smithay pairs text-input enter/leave with wl_keyboard focus and forwards
// committed state, preedit and text between the two protocol endpoints.
impl TextInputActivation for Nagi {}

impl InputMethodHandler for Nagi {
    fn new_popup(&mut self, surface: PopupSurface) {
        if self.scene.set_input_popup(surface) {
            self.input_popup_changed();
        }
    }

    fn dismiss_popup(&mut self, surface: PopupSurface) {
        if self.scene.input_popup_role() == Some(&surface) {
            self.dismiss_input_popup();
        }
    }

    fn popup_repositioned(&mut self, surface: PopupSurface) {
        if self.scene.reposition_input_popup(&surface) {
            self.input_popup_changed();
        }
    }

    fn parent_geometry(&self, parent: &WlSurface) -> Rectangle<i32, Logical> {
        let Some(mapping) = self.scene.surface_mapping(parent) else {
            return Rectangle::default();
        };
        let size = with_renderer_surface_state(parent, |s| s.surface_size())
            .flatten()
            .unwrap_or_default();
        Rectangle::new(mapping.global(Default::default()).to_i32_round(), size)
    }
}

impl VirtualKeyboardHandler for Nagi {
    fn process_virtual_keyboard_event(&mut self, event: InputEvent<VirtualKeyboardBackend>) {
        // This endpoint only echoes keys from the seat's keymap. The physical
        // event already advanced XKB and ran the shortcut filter. Doing either
        // again would eat key presses or feed them back to the IME indefinitely.
        let returning = |device: &VirtualKeyboardDevice| {
            device.client().is_some_and(|client| {
                self.seat.input_method().keyboard_grab_client().as_ref() == Some(&client)
            })
        };
        let keyboard = self.seat.get_keyboard().expect("keyboard device");
        match event {
            InputEvent::Keyboard { event } => {
                if !returning(&event.device())
                    || !self
                        .ime_keys
                        .as_mut()
                        .is_some_and(|keys| keys.forward(event.key_code(), event.state()))
                {
                    return;
                }
                let serial = SERIAL_COUNTER.next_serial();
                keyboard.input_forward_bypassing_grab(
                    self,
                    event.key_code(),
                    event.state(),
                    serial,
                    event.time(),
                    false,
                );
                if event.state() == KeyState::Pressed {
                    self.input_trigger = keyboard
                        .current_focus()
                        .and_then(|surface| self.scene.owner(&surface))
                        .map(|target| crate::input::InputTrigger::new(serial, target));
                }
            }
            InputEvent::Special(VirtualKeyboardSpecialEvent::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                device,
            }) if returning(&device) => {
                // A delayed virtual mask belongs to the client, not to the
                // physical keyboard used to resolve the next shortcut.
                if let Some(focus) = keyboard.current_focus() {
                    let mut mods = keyboard.modifier_state();
                    mods.serialized.depressed = mods_depressed;
                    mods.serialized.latched = mods_latched;
                    mods.serialized.locked = mods_locked;
                    mods.serialized.layout_effective = group;
                    focus.modifiers(&self.seat.clone(), self, mods, SERIAL_COUNTER.next_serial());
                }
            }
            _ => (),
        }
    }
}
