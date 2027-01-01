use super::InputTrigger;
use crate::state::Nagi;
use smithay::{
    backend::input::{Event, InputEvent, InputTime, KeyState, KeyboardKeyEvent, Keycode},
    input::keyboard::{KeyboardHandle, KeyboardSource, KeyboardTarget},
    utils::{SERIAL_COUNTER, Serial},
    wayland::{
        input_method::{InputMethodKeyboardGrab, InputMethodSeat},
        virtual_keyboard::{
            VirtualKeyboardBackend, VirtualKeyboardDevice, VirtualKeyboardHandler,
            VirtualKeyboardSpecialEvent,
        },
    },
};
use std::collections::VecDeque;

// A grab sees the physical transition before the editor sees its return.
// A key can therefore be down for the editor but absent from the next enter,
// or already present in enter while the IME is still deciding whether to type.
struct Physical {
    code: Keycode,
    press: u64,
}

struct Held {
    code: Keycode,
    source: KeyboardSource,
    // Independent virtual keys have no physical counterpart.
    press: Option<u64>,
    enters: bool,
}

struct GrabEvent {
    code: Keycode,
    state: KeyState,
    millis: u32,
    press: Option<u64>,
}

#[derive(Default)]
pub(crate) struct ImeKeys {
    next_press: u64,
    physical: Vec<Physical>,
    held: Vec<Held>,
    pending: VecDeque<GrabEvent>,
    modifiers: Option<KeyboardSource>,
}

pub(super) fn grabbed(keyboard: &KeyboardHandle<Nagi>) -> bool {
    keyboard.with_grab(|_, grab| grab.is::<InputMethodKeyboardGrab>()) == Some(true)
}

impl ImeKeys {
    fn held(&self, code: Keycode) -> bool {
        self.held.iter().any(|key| key.code == code)
    }

    pub(super) fn inherited(&self, code: Keycode) -> bool {
        self.held.iter().any(|key| key.code == code && key.enters) || self.active(code).is_some()
    }

    fn active(&self, code: Keycode) -> Option<u64> {
        self.physical
            .iter()
            .find(|key| key.code == code)
            .map(|key| key.press)
    }

    fn inherit(&mut self, code: Keycode, press: u64) {
        if !self.held.iter().any(|key| key.press == Some(press)) {
            self.held.push(Held {
                code,
                source: KeyboardSource::MAIN,
                press: Some(press),
                enters: true,
            });
        }
    }

    pub(super) fn take_pending_release(&mut self, code: Keycode) -> bool {
        // A re-press finishes the previous physical cycle, not an unrelated
        // virtual key with the same code. Ignore backend repeats.
        if self.active(code).is_some() {
            return false;
        }
        let before = self.held.len();
        self.held
            .retain(|key| key.code != code || key.press.is_none());
        self.held.len() != before && !self.held(code)
    }

    // Physical input always reaches an active IME. Without it, forward only
    // logical edges, never an orphan release when a grab has gone away.
    pub(super) fn physical(
        &mut self,
        code: Keycode,
        state: KeyState,
        time: InputTime,
        grabbed: bool,
    ) -> bool {
        let mut forward = true;
        let press = if state == KeyState::Pressed {
            self.next_press = self.next_press.wrapping_add(1);
            let press = self.next_press;
            self.physical.push(Physical { code, press });
            if !grabbed {
                forward = !self.held(code);
                self.inherit(code, press);
            }
            Some(press)
        } else {
            let press = self
                .physical
                .iter()
                .position(|key| key.code == code)
                .map(|i| self.physical.swap_remove(i).press);
            forward = false;
            if grabbed {
                // Only this physical cycle expires. A separate virtual hold of the
                // same key must survive even while the grab is deciding on key-up.
                if let Some(press) = press
                    && let Some(key) = self.held.iter_mut().find(|key| key.press == Some(press))
                {
                    key.enters = false;
                }
            } else if let Some(press) = press
                && let Some(i) = self.held.iter().position(|key| key.press == Some(press))
            {
                self.held.swap_remove(i);
                forward = !self.held(code);
            }
            press
        };
        if grabbed {
            // Consumed keys have no acknowledgement. Keep only a bounded
            // burst of wire transitions, with no references to old surfaces.
            if self.pending.len() == 64 {
                self.pending.pop_front();
            }
            self.pending.push_back(GrabEvent {
                code,
                state,
                millis: time.millis(),
                press,
            });
        }
        grabbed || forward
    }

    fn forward(
        &mut self,
        source: KeyboardSource,
        code: Keycode,
        state: KeyState,
        time: InputTime,
    ) -> bool {
        // Prefer the latest transition on a timestamp collision. A recognized
        // release may only retire its own press, even across focus changes.
        let echo = self
            .pending
            .iter()
            .rposition(|event| {
                event.code == code && event.state == state && event.millis == time.millis()
            })
            .and_then(|i| self.pending.remove(i));
        let press = match echo {
            Some(event) if event.press.is_none() => return false,
            Some(event) => event.press,
            None => None,
        };
        if state == KeyState::Released {
            let owner = |source| {
                self.held.iter().position(|key| {
                    key.code == code
                        && key.source == source
                        && (press.is_none() || key.press == press)
                })
            };
            let Some(i) = owner(source).or_else(|| owner(KeyboardSource::MAIN)) else {
                return false;
            };
            let released = self.held.swap_remove(i);
            if let Some(press) = released.press {
                self.physical.retain(|key| key.press != press);
            }
            return !self.held(code);
        }
        let active = self.active(code);
        if press.is_some() && active.is_some() && press != active {
            // A late pair must not clear the new physical key from enter.
            return false;
        }
        // A keyboard may rewrite timestamps. Associate only an unclaimed
        // physical press; never replace another device's hold.
        let press = press
            .or_else(|| active.filter(|id| !self.held.iter().any(|key| key.press == Some(*id))));
        if self.held.iter().any(|key| {
            key.code == code
                && match press {
                    Some(_) => key.press == press,
                    None => key.source == source,
                }
        }) {
            return false;
        }
        let forward = !self.held(code);
        let enters = press.is_none() || forward || active.is_some();
        self.held.push(Held {
            code,
            source,
            press,
            enters,
        });
        forward
    }

    fn invalidate_returns(&mut self) {
        // Releases still have to close delivered keys. Invalidate only the
        // right to start a new key in a different editing session.
        for event in &mut self.pending {
            if event.state == KeyState::Pressed {
                event.press = None;
            }
        }
    }

    pub(crate) fn entered(&mut self) {
        self.invalidate_returns();
        self.modifiers = None;
        self.held.retain(|key| key.enters);
        for i in 0..self.physical.len() {
            let Physical { code, press } = self.physical[i];
            self.inherit(code, press);
        }
    }
}

impl Nagi {
    pub(crate) fn end_ime_grab(&mut self) {
        if let Some(keys) = &mut self.ime_keys {
            keys.pending.clear();
            self.release_ime_keys(None);
        }
    }

    pub(super) fn suspend_ime_keys(&mut self) {
        if let Some(keys) = &mut self.ime_keys {
            keys.invalidate_returns();
            self.release_ime_keys(None);
        }
    }

    // A virtual keyboard may disappear without returning releases. Keep
    // delivered physical keys until key-up, never promote a consumed press.
    fn release_ime_keys(&mut self, source: Option<KeyboardSource>) {
        let mut keys = self.ime_keys.take().unwrap();
        let keyboard = self.seat.get_keyboard().unwrap();
        if source.is_none() {
            // No return can arrive for an unclaimed press after the grab ends.
            // Retire it without issuing an orphan release to the current editor.
            keys.physical.retain(|p| {
                if keys.held.iter().any(|key| key.press == Some(p.press)) {
                    return true;
                }
                keyboard.set_forwarded_key_state(p.code, KeyState::Released);
                false
            });
        }
        for i in (0..keys.held.len()).rev() {
            let held = &mut keys.held[i];
            if source.is_some_and(|source| held.source != source) {
                continue;
            }
            if keys
                .physical
                .iter()
                .any(|key| Some(key.press) == held.press)
            {
                held.source = KeyboardSource::MAIN;
                continue;
            }
            let removed = keys.held.swap_remove(i);
            let code = removed.code;
            if !keys.held(code) {
                keyboard.input_forward_bypassing_grab(
                    self,
                    code,
                    KeyState::Released,
                    SERIAL_COUNTER.next_serial(),
                    InputTime::now(),
                    false,
                );
                if keys.active(code).is_some() {
                    keyboard.set_forwarded_key_state(code, KeyState::Pressed);
                }
            } else if removed.enters && !keys.inherited(code) {
                keyboard.set_forwarded_key_state(code, KeyState::Released);
            }
        }
        // Enter announces the physical mask too. A later physical change may
        // have gone exclusively to the grab, even without a virtual mask.
        if source.is_none() || keys.modifiers == source {
            keys.modifiers = None;
            keyboard.advertise_modifier_state(self);
        }
        self.ime_keys = Some(keys);
    }

    // Client dispatch postpones wl_keyboard.leave, not revocation of input
    // authority. A live popup can legitimately own focus instead of the root.
    fn ime_focus_current(&self, keyboard: &KeyboardHandle<Self>) -> bool {
        if let Some(grab) = &self.popup_grab {
            return !grab.has_ended() && keyboard.current_focus() == grab.current_grab();
        }
        self.deferred_focus
            .as_ref()
            .is_none_or(|pending| pending.keyboard.is_none())
            || keyboard.current_focus() == self.keyboard_root_surface()
    }

    pub(super) fn keyboard_trigger(&mut self, keyboard: &KeyboardHandle<Self>, serial: Serial) {
        self.input_trigger = keyboard
            .current_focus()
            .and_then(|surface| self.scene.owner(&surface))
            .map(|target| InputTrigger::new(serial, target));
    }
}

impl VirtualKeyboardHandler for Nagi {
    fn process_virtual_keyboard_event(&mut self, event: InputEvent<VirtualKeyboardBackend>) {
        if self.session_lock_active() {
            return;
        }
        let returning = |device: &VirtualKeyboardDevice| {
            device.client().is_some_and(|client| {
                self.seat.input_method().keyboard_grab_client().as_ref() == Some(&client)
            })
        };
        let keyboard = self.seat.get_keyboard().expect("keyboard device");
        match event {
            InputEvent::Keyboard { event } => {
                let device = event.device();
                let pressed = event.state() == KeyState::Pressed;
                if !returning(&device) || (pressed && !self.ime_focus_current(&keyboard)) {
                    return;
                }
                let code = event.key_code();
                let keys = self.ime_keys.as_mut().unwrap();
                let inherited = keys.inherited(code);
                let forward = keys.forward(device.source(), code, event.state(), event.time());
                let inherit = keys.inherited(code);
                if !forward {
                    // Coalescing equal keycodes can change ownership without a wire edge.
                    if inherited != inherit {
                        keyboard.set_forwarded_key_state(code, event.state());
                    }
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
                if pressed {
                    self.keyboard_trigger(&keyboard, serial);
                } else if inherit {
                    keyboard.set_forwarded_key_state(code, KeyState::Pressed);
                }
            }
            InputEvent::Special(VirtualKeyboardSpecialEvent::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                device,
            }) if returning(&device) && self.ime_focus_current(&keyboard) => {
                // A virtual mask belongs to the editor, not physical XKB.
                if let Some(focus) = keyboard.current_focus() {
                    self.ime_keys.as_mut().unwrap().modifiers = Some(device.source());
                    let mut mods = keyboard.modifier_state();
                    mods.serialized.depressed = mods_depressed;
                    mods.serialized.latched = mods_latched;
                    mods.serialized.locked = mods_locked;
                    mods.serialized.layout_effective = group;
                    focus.modifiers(&self.seat.clone(), self, mods, SERIAL_COUNTER.next_serial());
                }
            }
            InputEvent::DeviceRemoved { device } => self.release_ime_keys(Some(device.source())),
            _ => (),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composition_does_not_leak_orphan_releases_to_the_editor() {
        let mut keys = ImeKeys::default();
        let letter = Keycode::from(38u32);
        let ctrl = Keycode::from(37u32);
        let source = KeyboardSource::new_auxiliary();
        let time = InputTime::from_millis(42);
        keys.physical(ctrl, KeyState::Pressed, time, true);
        assert!(keys.forward(source, ctrl, KeyState::Pressed, time));
        keys.physical(letter, KeyState::Pressed, time, true);
        keys.physical(letter, KeyState::Released, time, true);
        assert!(!keys.forward(source, letter, KeyState::Released, time));
        assert!(keys.forward(source, ctrl, KeyState::Released, time));
        keys.physical(letter, KeyState::Pressed, time, true);
        assert!(keys.forward(source, letter, KeyState::Pressed, time));
        assert!(keys.forward(source, letter, KeyState::Released, time));
        keys.physical(ctrl, KeyState::Pressed, time, true);
        keys.entered();
        assert!(keys.forward(source, ctrl, KeyState::Released, time));
    }

    #[test]
    fn a_return_cannot_steal_the_same_devices_independent_key() {
        let mut keys = ImeKeys::default();
        let source = KeyboardSource::new_auxiliary();
        let code = Keycode::from(38u32);
        let time = InputTime::from_millis;
        assert!(keys.forward(source, code, KeyState::Pressed, time(1)));
        keys.physical(code, KeyState::Pressed, time(2), true);
        assert!(!keys.forward(source, code, KeyState::Pressed, time(2)));
        keys.physical(code, KeyState::Released, time(3), true);
        assert!(!keys.forward(source, code, KeyState::Released, time(3)));
        assert!(keys.forward(source, code, KeyState::Released, time(4)));
    }

    #[test]
    fn old_echo_cannot_release_a_repress_in_the_new_focus() {
        let mut keys = ImeKeys::default();
        let source = KeyboardSource::new_auxiliary();
        let code = Keycode::from(38u32);
        let time = InputTime::from_millis;
        keys.physical(code, KeyState::Pressed, time(10), true);
        keys.physical(code, KeyState::Released, time(11), true);
        keys.entered();
        keys.physical(code, KeyState::Pressed, time(12), true);
        assert!(keys.forward(source, code, KeyState::Pressed, time(12)));
        assert!(!keys.forward(source, code, KeyState::Pressed, time(10)));
        assert!(!keys.forward(source, code, KeyState::Released, time(11)));
        keys.physical(code, KeyState::Released, time(13), true);
        assert!(keys.forward(source, code, KeyState::Released, time(13)));
    }

    #[test]
    fn only_inherited_keys_can_be_released_to_the_next_focus() {
        let mut keys = ImeKeys::default();
        let source = KeyboardSource::new_auxiliary();
        let other = KeyboardSource::new_auxiliary();
        let released = Keycode::from(38u32);
        let held = Keycode::from(39u32);
        let time = InputTime::from_millis(42);
        for code in [released, held] {
            keys.physical(code, KeyState::Pressed, time, true);
            assert!(keys.forward(source, code, KeyState::Pressed, time));
        }
        keys.physical(released, KeyState::Released, time, true);
        keys.entered();
        assert!(!keys.forward(source, released, KeyState::Released, time));
        assert!(!keys.forward(other, held, KeyState::Released, time));
        assert!(keys.forward(source, held, KeyState::Released, time));
    }
}
