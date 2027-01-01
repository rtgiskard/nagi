use crate::{scene::Target, state::Nagi, window::WindowId};
use smithay::{
    backend::input::{InputTime, KeyState, Keycode},
    input::{SeatHandler, keyboard::KeyboardSource},
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{SERIAL_COUNTER, Serial},
    wayland::shell::wlr_layer::KeyboardInteractivity,
};

// A physical release sent to the grab clears Smithay's enter set before the
// editor sees the matching virtual release. Only that focus still needs it.
#[derive(PartialEq)]
enum Hold {
    Physical,
    Virtual,
    Releasing,
}

struct ImeKey {
    code: Keycode,
    hold: Hold,
    // None while the IME may still consume the press.
    delivered_by: Option<KeyboardSource>,
}

// The virtual keyboard carries no focus serial. Only an unchanged wire
// event can be correlated with the grab; a synthetic key has its own clock.
struct GrabEvent {
    code: Keycode,
    state: KeyState,
    millis: u32,
    stale: bool,
}

#[derive(Default)]
pub(crate) struct ImeKeys {
    keys: Vec<ImeKey>,
    pending: std::collections::VecDeque<GrabEvent>,
    pub(crate) modifiers: Option<KeyboardSource>,
}

impl ImeKeys {
    fn press(&mut self, key: ImeKey) {
        if let Some(old) = self.keys.iter_mut().find(|old| old.code == key.code) {
            *old = key;
        } else {
            self.keys.push(key);
        }
    }

    pub(super) fn take_pending_release(&mut self, code: Keycode) -> bool {
        let Some(i) = self
            .keys
            .iter()
            .position(|k| k.code == code && k.hold == Hold::Releasing)
        else {
            return false;
        };
        self.keys.swap_remove(i);
        true
    }

    pub(super) fn physical(
        &mut self,
        code: Keycode,
        state: KeyState,
        time: InputTime,
        grabbed: bool,
    ) {
        if grabbed {
            // Consumed events never receive an acknowledgement. Keep a bounded
            // burst of in-flight transitions, without retaining any surfaces.
            const MAX_PENDING: usize = 64;
            if self.pending.len() == MAX_PENDING {
                self.pending.pop_front();
            }
            self.pending.push_back(GrabEvent {
                code,
                state,
                millis: time.millis(),
                stale: false,
            });
        }
        if state == KeyState::Pressed {
            self.press(ImeKey {
                code,
                hold: Hold::Physical,
                delivered_by: (!grabbed).then_some(KeyboardSource::MAIN),
            });
        } else if let Some(i) = self.keys.iter().position(|key| key.code == code) {
            if grabbed && self.keys[i].delivered_by.is_some() {
                self.keys[i].hold = Hold::Releasing;
            } else {
                self.keys.swap_remove(i);
            }
        }
    }

    pub(crate) fn forward(
        &mut self,
        source: KeyboardSource,
        code: Keycode,
        state: KeyState,
        time: InputTime,
    ) -> bool {
        // Prefer a fresh physical transition if two presses share a timestamp.
        // Test before touching a newer hold or issuing an activation serial.
        let echo = self.pending.iter().rposition(|event| {
            event.code == code && event.state == state && event.millis == time.millis()
        });
        if echo
            .and_then(|i| self.pending.remove(i))
            .is_some_and(|event| event.stale)
        {
            return false;
        }
        let index = self.keys.iter().position(|key| key.code == code);
        if state == KeyState::Released {
            let Some(i) = index else { return false };
            let Some(owner) = self.keys[i].delivered_by else {
                return false;
            };
            if owner != source && owner != KeyboardSource::MAIN {
                return false;
            }
            self.keys.swap_remove(i);
            return true;
        }
        if let Some(i) = index {
            let key = &mut self.keys[i];
            if key.hold == Hold::Releasing {
                key.hold = Hold::Virtual;
            }
            key.delivered_by = Some(source);
        } else {
            self.keys.push(ImeKey {
                code,
                hold: Hold::Virtual,
                delivered_by: Some(source),
            });
        }
        true
    }

    pub(crate) fn end_grab(&mut self) {
        self.pending.clear();
    }

    pub(crate) fn entered(&mut self) {
        for event in self
            .pending
            .iter_mut()
            .rev()
            .take_while(|event| !event.stale)
        {
            event.stale = true;
        }
        self.modifiers = None;
        self.keys.retain_mut(|key| {
            // wl_keyboard.enter carries keys still down across a focus transfer.
            key.delivered_by.get_or_insert(KeyboardSource::MAIN);
            key.hold != Hold::Releasing
        });
    }
}

impl Nagi {
    // A grab can disappear before the virtual keyboard's synthetic releases.
    // Retire only previously delivered keys, never trust a defunct sender.
    pub(crate) fn release_ime_keys(&mut self, source: Option<KeyboardSource>) {
        let Some(mut keys) = self.ime_keys.take() else {
            return;
        };
        let keyboard = self.seat.get_keyboard().unwrap();
        keys.keys.retain_mut(|key| {
            if source.is_some() && key.delivered_by != source {
                return true;
            }
            if key.hold == Hold::Physical {
                key.delivered_by = Some(KeyboardSource::MAIN);
                return true;
            }
            keyboard.input_forward_bypassing_grab(
                self,
                key.code,
                KeyState::Released,
                SERIAL_COUNTER.next_serial(),
                InputTime::now(),
                false,
            );
            false
        });
        if keys.modifiers.is_some() && (source.is_none() || keys.modifiers == source) {
            keys.modifiers = None;
            keyboard.advertise_modifier_state(self);
        }
        self.ime_keys = Some(keys);
    }

    // The layout retains its selection while a launcher owns the keyboard.
    // An exclusive layer always wins, including over newly mapped windows.
    pub(crate) fn focus_input_target(&mut self, target: Option<Target>, serial: Serial) {
        if self.session_lock_active() {
            return;
        }
        let Some(target) = target else {
            return;
        };
        if self.scene.exclusive_layer().is_some() {
            return;
        }
        match target {
            Target::Window(id) => {
                if self.scene.layout.focused_window() == Some(id) {
                    self.focus_selection(serial);
                } else {
                    self.change_focus(serial, |layout| layout.focus_window(id));
                }
            }
            Target::Layer(root) => {
                // The launcher and its menus already own this interaction.
                // Closing overview could hide a Top launcher behind fullscreen.
                if self.scene.overview.launcher.as_ref() == Some(&root) {
                    return;
                }
                if self
                    .scene
                    .layer_input(&root)
                    .is_some_and(|mode| mode != KeyboardInteractivity::None)
                {
                    self.dismiss_overview();
                    // Dismissal can hide a Top panel behind fullscreen again.
                    self.selected_layer = Some(root);
                    self.refresh_keyboard_root(serial);
                }
            }
        }
    }

    pub(crate) fn focused_window(&self) -> Option<WindowId> {
        match self.keyboard_root {
            Some(Target::Window(id)) => Some(id),
            _ => None,
        }
    }

    pub(crate) fn refresh_keyboard_root(&mut self, serial: Serial) {
        if self.session_lock_active() {
            self.set_keyboard_root(None, serial);
            return;
        }
        // A non-focusable panel can own a menu grab without changing the
        // keyboard root. Fullscreen can hide it while keeping the same window.
        if let Some(root) = self
            .popup_grab
            .as_ref()
            .and_then(|grab| grab.keyboard_grab_start_data().focus.as_ref())
            && self.scene.owner(root).is_none()
        {
            self.release_popup(serial);
        }
        if let Some(layer) = &self.selected_layer
            && !self
                .scene
                .layer_input(layer)
                .is_some_and(|mode| mode != KeyboardInteractivity::None)
        {
            self.selected_layer = None;
        }
        let layer = self.scene.exclusive_layer().cloned();
        if layer.is_none() && self.scene.overview.open() {
            // Stacking selects the first recipient, not the owner of an
            // ongoing edit. Never transfer it to another launcher on reload.
            if let Some(root) = &self.scene.overview.launcher
                && !self
                    .scene
                    .overview_launchers()
                    .any(|candidate| candidate == root)
            {
                self.scene.overview.launcher = None;
            }
            let target = self.scene.overview.launcher.clone().map(Target::Layer);
            if target != self.keyboard_root {
                // Lower layers are interactive only while editing in them.
                self.invalidate_pointer();
            }
            self.set_keyboard_root(target, serial);
            return;
        }
        if layer.is_some() {
            self.dismiss_overview();
            self.cancel_key_repeat();
        }
        let target = layer
            .or_else(|| self.selected_layer.clone())
            .map(Target::Layer)
            .or_else(|| self.scene.layout.focused_window().map(Target::Window));
        self.set_keyboard_root(target, serial);
    }

    pub(crate) fn focus_selection(&mut self, serial: Serial) {
        // Navigation by shortcut or IPC must reveal the selection just like
        // overview navigation, without disturbing other strips.
        if self.scene.overview.open()
            && self
                .scene
                .overview
                .pan
                .remove(&self.scene.layout.active_workspace_id())
                .is_some()
        {
            self.redraw_active_placement();
        }
        self.selected_layer = None;
        self.refresh_keyboard_root(serial);
    }

    fn set_keyboard_root(&mut self, target: Option<Target>, serial: Serial) {
        if self.keyboard_root == target {
            return;
        }
        self.finish_window_drag();
        self.input_trigger = None;
        let previous = self.focused_window();
        self.keyboard_root = target;
        self.desktop_changed();
        let focused = self.focused_window();
        self.scene.windows.activate(previous, focused);
        // Ending a popup restores the root. Publish the new owner first so
        // locking never briefly re-enters the old client.
        if self.popup_grab.is_some() {
            self.release_popup(serial);
        } else {
            self.restore_keyboard_root(serial);
        }
    }

    pub(crate) fn keyboard_root_surface(&self) -> Option<WlSurface> {
        match &self.keyboard_root {
            Some(Target::Layer(root)) => Some(root.clone()),
            Some(Target::Window(id)) => self.scene.windows.focus_surface(*id),
            None => None,
        }
    }

    pub(crate) fn restore_keyboard_root(&mut self, serial: Serial) {
        if let Some(pending) = &mut self.deferred_focus {
            pending.keyboard = Some(serial);
            return;
        }
        let focus = self.keyboard_root_surface();
        let keyboard = self.seat.get_keyboard().expect("keyboard device");
        if focus.is_none() {
            // Smithay reports keyboard entry but not the transition to None.
            self.focus_changed(&self.seat.clone(), None);
        }
        keyboard.set_focus(self, focus, serial);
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
