use super::InputTrigger;
use crate::{scene::Target, state::Nagi, window::WindowId};
use smithay::{
    input::SeatHandler, reexports::wayland_server::protocol::wl_surface::WlSurface, utils::Serial,
    wayland::shell::wlr_layer::KeyboardInteractivity,
};

impl Nagi {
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
        // A panel can lose input while the keyboard stays on the same window.
        // Neither its press serial nor its menu may survive that transition.
        if let Some(InputTrigger::Client {
            target: Target::Layer(root),
            ..
        }) = &self.input_trigger
            && self.scene.layer_input(root).is_none()
        {
            self.input_trigger = None;
        }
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
        self.cancel_window_drag();
        self.input_trigger = None;
        let previous = self.focused_window();
        self.keyboard_root = target;
        self.desktop_changed();
        let focused = self.focused_window();
        // The layout can stay selected while a layer owns the keyboard.
        if let Some(id) = self.scene.windows.activate(previous, focused)
            && (self.scene.windows.render_window(id).1.focus_ring.enabled
                || self.scene.tab_indicator_owner(id).is_some())
        {
            self.window_content_changed(id, false);
        }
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
            if pending.keyboard.replace(serial).is_none() {
                self.sync_text_input();
            }
            return;
        }
        let focus = if let Some(grab) = self.popup_grab.as_ref().filter(|grab| !grab.has_ended()) {
            grab.current_grab()
        } else {
            self.keyboard_root_surface()
        };
        let keyboard = self.seat.get_keyboard().expect("keyboard device");
        if focus.is_none() {
            // Smithay reports keyboard entry but not the transition to None.
            self.focus_changed(&self.seat.clone(), None);
        }
        keyboard.set_focus(self, focus, serial);
    }
}
