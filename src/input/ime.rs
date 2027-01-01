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
    pub(super) suspended: bool,
    physical: Vec<Physical>,
    held: Vec<Held>,
    pending: VecDeque<GrabEvent>,
    modifiers: Option<KeyboardSource>,
    // Device presses rejected or retired locally may still produce a wire up.
    retired: Vec<(KeyboardSource, Keycode)>,
}

fn grabbed(keyboard: &KeyboardHandle<Nagi>) -> bool {
    keyboard.with_grab(|_, grab| grab.is::<InputMethodKeyboardGrab>()) == Some(true)
}

// A grab sees physical edges even when the editor sees none. Conversely,
// coalescing two owners can change the next enter without a wire event.
struct KeyUpdate {
    forward: bool,
    snapshot: Option<KeyState>,
}

impl KeyUpdate {
    fn apply(self, keyboard: &KeyboardHandle<Nagi>, code: Keycode, send: impl FnOnce()) {
        if self.forward {
            send();
        }
        if let Some(state) = self.snapshot {
            keyboard.set_forwarded_key_state(code, state);
        }
    }
}

impl ImeKeys {
    fn held(&self, code: Keycode) -> bool {
        self.held.iter().any(|key| key.code == code)
    }

    fn inherited(&self, code: Keycode) -> bool {
        self.held.iter().any(|key| key.code == code && key.enters) || self.active(code).is_some()
    }

    fn update(
        &mut self,
        code: Keycode,
        state: KeyState,
        change: impl FnOnce(&mut Self) -> bool,
    ) -> KeyUpdate {
        let before = self.inherited(code);
        let forward = change(self);
        // Smithay automatically records every forwarded edge for the next enter.
        let recorded = if forward {
            state == KeyState::Pressed
        } else {
            before
        };
        let held = self.inherited(code);
        let snapshot = (held != recorded).then_some(if held {
            KeyState::Pressed
        } else {
            KeyState::Released
        });
        KeyUpdate { forward, snapshot }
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

    // Physical input always reaches an active IME. Without it, forward only
    // logical edges, never an orphan release when a grab has gone away.
    fn physical(
        &mut self,
        code: Keycode,
        state: KeyState,
        time: InputTime,
        grabbed: bool,
    ) -> KeyUpdate {
        if grabbed && self.pending.len() == 64 {
            self.expire_oldest();
        }
        let mut forward = true;
        let mut track = grabbed;
        let press = if state == KeyState::Pressed {
            self.next_press = self.next_press.wrapping_add(1);
            let press = self.next_press;
            self.physical.push(Physical {
                code,
                press,
                expired: false,
            });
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
                .map(|i| {
                    let key = self.physical.swap_remove(i);
                    track &= !key.expired;
                    key.press
                });
            forward = false;
            if grabbed {
                // Only this physical cycle expires. A separate virtual hold of the
                // same key must survive even while the grab is deciding on key-up.
                if let Some(press) = press
                    && let Some(key) = self.held.iter_mut().find(|key| key.press == Some(press))
                {
                    key.enters = false;
                    // An inherited or echoed hold still has an identifiable owner.
                    track = true;
                }
            } else if let Some(press) = press
                && let Some(i) = self.held.iter().position(|key| key.press == Some(press))
            {
                self.held.swap_remove(i);
                forward = !self.held(code);
            }
            press
        };
        if track {
            self.pending.push_back(GrabEvent {
                code,
                state,
                millis: time.millis(),
                press,
                revoked: false,
            });
        }
        // Only a grabbed release shared with another owner can disagree
        // with the physical edge Smithay records for the next focus.
        let shared = grabbed && state == KeyState::Released && self.inherited(code);
        KeyUpdate {
            forward: grabbed || forward,
            snapshot: shared.then_some(KeyState::Pressed),
        }
    }

    fn forward(
        &mut self,
        source: KeyboardSource,
        code: Keycode,
        state: KeyState,
        time: InputTime,
    ) -> bool {
        let retired = self.take_retired(source, code);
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
            // Retirement rules out only the device fallback, not a paired release.
            None if retired && state == KeyState::Released => return false,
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

    fn take_retired(&mut self, source: KeyboardSource, code: Keycode) -> bool {
        let Some(i) = self.retired.iter().position(|key| *key == (source, code)) else {
            return false;
        };
        self.retired.swap_remove(i);
        true
    }

    fn retire(&mut self, source: KeyboardSource, code: Keycode) {
        if !self.retired.contains(&(source, code)) {
            self.retired.push((source, code));
        }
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

    pub(crate) fn entered(&mut self) {
        self.focus_lost();
        for i in 0..self.physical.len() {
            let Physical { code, press, .. } = self.physical[i];
            self.inherit(code, press);
        }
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
        let grabbed = self.ime_keys.is_some() && grabbed(keyboard);
        let update = match &mut self.ime_keys {
            Some(keys) => keys.physical(code, state, time, grabbed),
            None => KeyUpdate {
                forward: true,
                snapshot: None,
            },
        };
        if !update.forward && changed {
            keyboard.advertise_modifier_state(self);
        }
        update.apply(keyboard, code, || {
            keyboard.input_forward(self, code, state, serial, time, changed);
            // A popup grab can change focus while forwarding this key.
            if state == KeyState::Pressed && !grabbed {
                self.keyboard_trigger(keyboard, serial);
            }
        });
    }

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
            let code = held.code;
            let update = keys.update(code, KeyState::Released, |keys| {
                let removed = keys.held.swap_remove(i);
                if source.is_none() && removed.source != KeyboardSource::MAIN {
                    keys.retire(removed.source, code);
                }
                !keys.held(code)
            });
            update.apply(&keyboard, code, || {
                keyboard.input_forward_bypassing_grab(
                    self,
                    code,
                    KeyState::Released,
                    SERIAL_COUNTER.next_serial(),
                    InputTime::now(),
                    false,
                );
            });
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
    pub(crate) fn ime_focus_current(&self) -> bool {
        if self.ime_suspended() {
            return false;
        }
        let focus = || {
            self.seat
                .get_keyboard()
                .expect("keyboard device")
                .current_focus()
        };
        if let Some(grab) = &self.popup_grab {
            return !grab.has_ended() && focus() == grab.current_grab();
        }
        self.deferred_focus
            .as_ref()
            .is_none_or(|pending| pending.keyboard.is_none())
            || focus() == self.keyboard_root_surface()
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
        let locked = self.session_lock_active();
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
                let code = event.key_code();
                let allowed = !locked
                    && returning(&device)
                    && (!pressed || (keyboard.is_focused() && self.ime_focus_current()));
                let keys = self.ime_keys.as_mut().unwrap();
                if !allowed {
                    if pressed {
                        keys.retire(device.source(), code);
                    } else {
                        keys.take_retired(device.source(), code);
                    }
                    return;
                }
                let update = keys.update(code, event.state(), |keys| {
                    keys.forward(device.source(), code, event.state(), event.time())
                });
                update.apply(&keyboard, code, || {
                    let serial = SERIAL_COUNTER.next_serial();
                    keyboard.input_forward_bypassing_grab(
                        self,
                        code,
                        event.state(),
                        serial,
                        event.time(),
                        false,
                    );
                    if pressed {
                        self.keyboard_trigger(&keyboard, serial);
                    }
                });
            }
            InputEvent::Special(VirtualKeyboardSpecialEvent::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                device,
            }) if !locked && returning(&device) && self.ime_focus_current() => {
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
            InputEvent::DeviceRemoved { device } => {
                let source = device.source();
                self.ime_keys
                    .as_mut()
                    .unwrap()
                    .retired
                    .retain(|key| key.0 != source);
                if !locked {
                    self.release_ime_keys(Some(source));
                }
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
    fn newest_matching_edge_wins_even_if_an_old_focus_used_the_same_millisecond() {
        use KeyState::{Pressed, Released};
        let mut keys = ImeKeys::default();
        let source = KeyboardSource::new_auxiliary();
        let code = Keycode::from(38u32);
        let time = InputTime::from_millis(17);
        keys.physical(code, Pressed, time, true);
        keys.physical(code, Released, time, true);
        keys.entered();
        keys.physical(code, Pressed, time, true);
        assert!(keys.forward(source, code, Pressed, time));
        assert!(!keys.forward(source, code, Pressed, time));
        assert!(!keys.forward(source, code, Released, time));
        keys.physical(code, Released, time, true);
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
                keys.physical(
                    key,
                    if t % 2 == 0 { Pressed } else { Released },
                    time(t),
                    true,
                );
            }
            keys.entered();
            // An evicted press is indistinguishable from independent input.
            assert_eq!(keys.forward(source, code, Pressed, time(0)), edges == 65);
            assert_eq!(keys.forward(source, code, Released, time(1)), edges == 65);
            assert!(!keys.inherited(code));
        }
    }

    #[test]
    fn evicting_an_inherited_press_keeps_its_release_paired_across_repress() {
        use KeyState::{Pressed, Released};
        let mut keys = ImeKeys::default();
        let source = KeyboardSource::new_auxiliary();
        let code = Keycode::from(38u32);
        let time = InputTime::from_millis;
        keys.physical(code, Pressed, time(0), true);
        keys.entered();
        for t in 1..=62 {
            keys.physical(
                Keycode::from(39u32),
                if t % 2 == 1 { Pressed } else { Released },
                time(t),
                true,
            );
        }
        keys.physical(code, Released, time(63), true);
        // The old press falls outside the window, but its release is recent.
        keys.physical(Keycode::from(39u32), Pressed, time(64), true);
        assert!(keys.take_pending_release(code));
        keys.physical(code, Pressed, time(65), true);
        assert!(keys.forward(source, code, Pressed, time(65)));
        assert!(!keys.forward(source, code, Released, time(63)));
        assert!(keys.inherited(code));
    }

    #[test]
    fn an_unclaimed_long_press_can_expire_before_the_physical_release() {
        use KeyState::{Pressed, Released};
        let mut keys = ImeKeys::default();
        let source = KeyboardSource::new_auxiliary();
        let code = Keycode::from(38u32);
        let time = InputTime::from_millis;
        keys.physical(code, Pressed, time(0), true);
        for t in 1..=64 {
            keys.physical(
                Keycode::from(39u32),
                if t % 2 == 1 { Pressed } else { Released },
                time(t),
                true,
            );
        }
        keys.physical(code, Released, time(65), true);
        assert!(keys.forward(source, code, Pressed, time(0)));
        assert!(keys.forward(source, code, Released, time(65)));
        assert!(!keys.inherited(code));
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
