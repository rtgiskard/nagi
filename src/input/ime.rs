use super::InputTrigger;
use crate::state::Nagi;
use smithay::{
    backend::input::{Event, InputEvent, InputTime, KeyState, KeyboardKeyEvent, Keycode},
    input::keyboard::{KeyboardHandle, KeyboardSource, KeyboardTarget},
    utils::{SERIAL_COUNTER, Serial},
    wayland::{
        input_method::InputMethodSeat,
        text_input::TextInputSeat,
        virtual_keyboard::{
            VirtualKeyboardBackend, VirtualKeyboardDevice, VirtualKeyboardHandler,
            VirtualKeyboardSpecialEvent,
        },
    },
};
use std::collections::VecDeque;

// Match virtual returns to physical cycles. Smithay owns the keyboard's
// delivered and inherited sets; a press seen only by a grab belongs to neither.
struct Physical {
    code: Keycode,
    press: u64,
    expired: bool,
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
    revoked: bool,
}

#[derive(Default)]
pub(crate) struct ImeKeys {
    next_press: u64,
    physical: Vec<Physical>,
    held: Vec<Held>,
    pending: VecDeque<GrabEvent>,
    modifiers: Option<KeyboardSource>,
}

impl ImeKeys {
    fn held(&self, code: Keycode) -> bool {
        self.held.iter().any(|key| key.code == code)
    }

    fn active(&self, code: Keycode) -> Option<u64> {
        self.physical
            .iter()
            .find(|key| key.code == code)
            .map(|key| key.press)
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

    // Never remember only the release of an unclaimed, expired press. Its
    // eventual echo would start an independent key with no way to close it.
    fn expire_oldest(&mut self) {
        let event = self.pending.pop_front().unwrap();
        if event.state == KeyState::Released || self.held.iter().any(|key| key.press == event.press)
        {
            return;
        }
        if let Some(key) = self
            .physical
            .iter_mut()
            .find(|key| Some(key.press) == event.press)
        {
            key.expired = true;
        } else if let Some(i) = self
            .pending
            .iter()
            .position(|other| other.press == event.press)
        {
            self.pending.remove(i);
        }
    }

    // Only edges reaching the grab need echo attribution. A release with no
    // matching press may close a key delivered before the grab was installed.
    fn physical(&mut self, code: Keycode, state: KeyState, time: InputTime) -> bool {
        if self.pending.len() == 64 {
            self.expire_oldest();
        }
        let press = if state == KeyState::Pressed {
            self.next_press = self.next_press.wrapping_add(1);
            self.physical.push(Physical {
                code,
                press: self.next_press,
                expired: false,
            });
            Some(self.next_press)
        } else {
            // Smithay retires inheritance by keycode at the physical up, but
            // the current editor can still be waiting for a virtual release.
            for key in self.held.iter_mut().filter(|key| key.code == code) {
                key.enters = false;
            }
            if let Some(i) = self.physical.iter().position(|key| key.code == code) {
                let key = self.physical.swap_remove(i);
                if key.expired && !self.held.iter().any(|held| held.press == Some(key.press)) {
                    return false;
                }
                Some(key.press)
            } else {
                None
            }
        };
        self.pending.push_back(GrabEvent {
            code,
            state,
            millis: time.millis(),
            press,
            revoked: false,
        });
        press.is_none() && !self.held(code)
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
            Some(event) if event.revoked || event.press.is_none() => return false,
            Some(event) => event.press,
            None => None,
        };
        if state == KeyState::Released {
            // A rewritten timestamp is sufficient only on the owning device.
            // After device removal a replacement must echo the physical up.
            let Some(i) = self.held.iter().position(|key| {
                key.code == code
                    && match press {
                        Some(_) => {
                            key.press == press
                                && (key.source == source || key.source == KeyboardSource::MAIN)
                        }
                        None => key.source == source,
                    }
            }) else {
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
        let enters = forward || self.held.iter().any(|key| key.code == code && key.enters);
        self.held.push(Held {
            code,
            source,
            press,
            enters,
        });
        forward
    }

    // Keep transferred holds in the set until all virtual owners have left:
    // the last virtual owner must not release a still-delivered physical key.
    fn detach(&mut self, i: usize, source: Option<KeyboardSource>) -> Option<Keycode> {
        let held = &mut self.held[i];
        if source.is_some_and(|source| held.source != source) {
            return None;
        }
        if self.physical.iter().any(|p| Some(p.press) == held.press) {
            held.source = KeyboardSource::MAIN;
            return None;
        }
        let code = self.held.swap_remove(i).code;
        (!self.held(code)).then_some(code)
    }

    fn invalidate_returns(&mut self) {
        // Releases still have to close delivered keys. Invalidate only the
        // right to start a new key in a different editing session.
        for event in &mut self.pending {
            if event.state == KeyState::Pressed {
                event.revoked = true;
            }
        }
    }

    // Focus loss invalidates returns from the old editing session, but does not
    // make consumed physical presses belong to the next one.
    pub(crate) fn focus_lost(&mut self) {
        self.invalidate_returns();
        self.modifiers = None;
        self.held.retain(|key| key.enters);
    }
}

impl Nagi {
    pub(super) fn forward_physical(
        &mut self,
        keyboard: &KeyboardHandle<Self>,
        code: Keycode,
        state: KeyState,
        serial: Serial,
        time: InputTime,
        changed: bool,
    ) {
        let grabbed =
            self.seat.input_method().keyboard_grabbed() && !self.seat.text_input().is_suspended();
        if grabbed && self.ime_keys.physical(code, state, time) {
            keyboard.input_forward_bypassing_grab(self, code, state, serial, time, changed);
        }
        keyboard.input_forward(self, code, state, serial, time, changed);
        if state == KeyState::Pressed && !grabbed {
            self.keyboard_trigger(keyboard, serial);
        }
    }

    pub(crate) fn end_ime_grab(&mut self) {
        self.ime_keys.pending.clear();
        self.release_ime_keys(None);
    }

    pub(super) fn suspend_ime_keys(&mut self) {
        self.ime_keys.invalidate_returns();
        self.release_ime_keys(None);
    }

    // A virtual keyboard may disappear without returning releases. Keep
    // delivered physical keys until key-up, never promote a consumed press.
    fn release_ime_keys(&mut self, source: Option<KeyboardSource>) {
        let keyboard = self.seat.get_keyboard().unwrap();
        for i in (0..self.ime_keys.held.len()).rev() {
            if let Some(code) = self.ime_keys.detach(i, source) {
                keyboard.input_forward_bypassing_grab(
                    self,
                    code,
                    KeyState::Released,
                    SERIAL_COUNTER.next_serial(),
                    InputTime::now(),
                    false,
                );
            }
        }
        if source.is_none() {
            // After ungrab Smithay alone owns the remaining physical ups.
            self.ime_keys.held.clear();
            self.ime_keys.physical.clear();
        }
        if self.ime_keys.modifiers.is_some()
            && (source.is_none() || self.ime_keys.modifiers == source)
        {
            self.ime_keys.modifiers = None;
            keyboard.advertise_modifier_state(self);
        }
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
        let blocked = || self.keyboard_focus_pending() || self.seat.text_input().is_suspended();
        let returning = |device: &VirtualKeyboardDevice| {
            device.client().is_some_and(|client| {
                self.seat.input_method().keyboard_grab_client().as_ref() == Some(&client)
            })
        };
        match event {
            InputEvent::Keyboard { event } => {
                let device = event.device();
                // A deferred focus change revokes new input immediately. Allow
                // outstanding releases until the old keyboard target leaves.
                if !returning(&device) {
                    return;
                }
                let keyboard = self.seat.get_keyboard().expect("keyboard device");
                let state = event.state();
                let allowed = match state {
                    KeyState::Pressed => !blocked() && keyboard.is_focused(),
                    KeyState::Released => !self.session_lock_active() && !self.input_suspended,
                };
                let code = event.key_code();
                let time = event.time();
                if !allowed || !self.ime_keys.forward(device.source(), code, state, time) {
                    return;
                }
                let serial = SERIAL_COUNTER.next_serial();
                keyboard.input_forward_bypassing_grab(self, code, state, serial, time, false);
                if state == KeyState::Pressed {
                    self.keyboard_trigger(&keyboard, serial);
                }
            }
            InputEvent::Special(VirtualKeyboardSpecialEvent::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                device,
            }) if !blocked() && returning(&device) => {
                let keyboard = self.seat.get_keyboard().expect("keyboard device");
                // A virtual mask belongs to the editor, not physical XKB.
                if let Some(focus) = keyboard.current_focus() {
                    self.ime_keys.modifiers = Some(device.source());
                    let mut mods = keyboard.modifier_state();
                    mods.serialized.depressed = mods_depressed;
                    mods.serialized.latched = mods_latched;
                    mods.serialized.locked = mods_locked;
                    mods.serialized.layout_effective = group;
                    focus.modifiers(&self.seat.clone(), self, mods, SERIAL_COUNTER.next_serial());
                }
            }
            InputEvent::DeviceRemoved { device } if !self.session_lock_active() => {
                self.release_ime_keys(Some(device.source()));
            }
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
        keys.physical(ctrl, KeyState::Pressed, time);
        assert!(keys.forward(source, ctrl, KeyState::Pressed, time));
        keys.physical(letter, KeyState::Pressed, time);
        keys.physical(letter, KeyState::Released, time);
        assert!(!keys.forward(source, letter, KeyState::Released, time));
        assert!(keys.forward(source, ctrl, KeyState::Released, time));
        keys.physical(letter, KeyState::Pressed, time);
        assert!(keys.forward(source, letter, KeyState::Pressed, time));
        assert!(keys.forward(source, letter, KeyState::Released, time));
        keys.physical(ctrl, KeyState::Pressed, time);
        keys.focus_lost();
        assert!(!keys.forward(source, ctrl, KeyState::Released, time));
    }

    #[test]
    fn a_return_cannot_steal_the_same_devices_independent_key() {
        let mut keys = ImeKeys::default();
        let source = KeyboardSource::new_auxiliary();
        let code = Keycode::from(38u32);
        let time = InputTime::from_millis;
        assert!(keys.forward(source, code, KeyState::Pressed, time(1)));
        keys.physical(code, KeyState::Pressed, time(2));
        assert!(!keys.forward(source, code, KeyState::Pressed, time(2)));
        keys.physical(code, KeyState::Released, time(3));
        assert!(!keys.forward(source, code, KeyState::Released, time(3)));
        assert!(keys.forward(source, code, KeyState::Released, time(4)));
    }

    #[test]
    fn newest_matching_edge_wins_even_if_an_old_focus_used_the_same_millisecond() {
        use KeyState::{Pressed, Released};
        let mut keys = ImeKeys::default();
        let source = KeyboardSource::new_auxiliary();
        let code = Keycode::from(38u32);
        let time = InputTime::from_millis(17);
        keys.physical(code, Pressed, time);
        keys.physical(code, Released, time);
        keys.focus_lost();
        keys.physical(code, Pressed, time);
        assert!(keys.forward(source, code, Pressed, time));
        assert!(!keys.forward(source, code, Pressed, time));
        assert!(!keys.forward(source, code, Released, time));
        keys.physical(code, Released, time);
        assert!(keys.forward(source, code, Released, time));
    }

    #[test]
    fn stale_returns_are_identifiable_only_inside_the_wire_history() {
        use KeyState::{Pressed, Released};
        let source = KeyboardSource::new_auxiliary();
        let code = Keycode::from(38u32);
        let time = InputTime::from_millis;
        for edges in [64, 65] {
            let mut keys = ImeKeys::default();
            for t in 0..edges {
                let key = if t < 2 { code } else { Keycode::from(39u32) };
                keys.physical(key, if t % 2 == 0 { Pressed } else { Released }, time(t));
            }
            keys.focus_lost();
            // An evicted press is indistinguishable from independent input.
            assert_eq!(keys.forward(source, code, Pressed, time(0)), edges == 65);
            assert_eq!(keys.forward(source, code, Released, time(1)), edges == 65);
            assert!(!keys.held(code));
        }
    }

    #[test]
    fn evicting_an_inherited_press_keeps_its_release_paired_across_repress() {
        use KeyState::{Pressed, Released};
        let mut keys = ImeKeys::default();
        let source = KeyboardSource::new_auxiliary();
        let code = Keycode::from(38u32);
        let time = InputTime::from_millis;
        keys.physical(code, Pressed, time(0));
        // A rewritten timestamp leaves the claimed press in the eviction queue.
        assert!(keys.forward(source, code, Pressed, time(100)));
        keys.focus_lost();
        for t in 1..=62 {
            keys.physical(
                Keycode::from(39u32),
                if t % 2 == 1 { Pressed } else { Released },
                time(t),
            );
        }
        keys.physical(code, Released, time(63));
        // The old press falls outside the window, but its release is recent.
        keys.physical(Keycode::from(39u32), Pressed, time(64));
        assert!(keys.take_pending_release(code));
        keys.physical(code, Pressed, time(65));
        assert!(keys.forward(source, code, Pressed, time(65)));
        assert!(!keys.forward(source, code, Released, time(63)));
        assert!(keys.held(code));
    }

    #[test]
    fn an_unclaimed_long_press_can_expire_before_the_physical_release() {
        use KeyState::{Pressed, Released};
        let mut keys = ImeKeys::default();
        let source = KeyboardSource::new_auxiliary();
        let code = Keycode::from(38u32);
        let time = InputTime::from_millis;
        keys.physical(code, Pressed, time(0));
        for t in 1..=64 {
            keys.physical(
                Keycode::from(39u32),
                if t % 2 == 1 { Pressed } else { Released },
                time(t),
            );
        }
        keys.physical(code, Released, time(65));
        assert!(keys.forward(source, code, Pressed, time(0)));
        assert!(keys.forward(source, code, Released, time(65)));
        assert!(!keys.held(code));
    }

    #[test]
    fn old_echo_cannot_release_a_repress_in_the_new_focus() {
        let mut keys = ImeKeys::default();
        let source = KeyboardSource::new_auxiliary();
        let code = Keycode::from(38u32);
        let time = InputTime::from_millis;
        keys.physical(code, KeyState::Pressed, time(10));
        keys.physical(code, KeyState::Released, time(11));
        keys.focus_lost();
        keys.physical(code, KeyState::Pressed, time(12));
        assert!(keys.forward(source, code, KeyState::Pressed, time(12)));
        assert!(!keys.forward(source, code, KeyState::Pressed, time(10)));
        assert!(!keys.forward(source, code, KeyState::Released, time(11)));
        keys.physical(code, KeyState::Released, time(13));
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
            keys.physical(code, KeyState::Pressed, time);
            assert!(keys.forward(source, code, KeyState::Pressed, time));
        }
        keys.physical(released, KeyState::Released, time);
        keys.focus_lost();
        assert!(!keys.forward(source, released, KeyState::Released, time));
        assert!(!keys.forward(other, held, KeyState::Released, time));
        assert!(keys.forward(source, held, KeyState::Released, time));
    }
}
