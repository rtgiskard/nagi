use std::cell::Cell;

use smithay::{
    backend::input::InputTime,
    desktop::{
        PopupKeyboardGrab, PopupKind, PopupManager, PopupPointerGrab, PopupUngrabStrategy,
        find_popup_root_surface, get_popup_toplevel_coords,
    },
    input::pointer::{Focus, MotionEvent},
    reexports::wayland_server::{
        Resource, Weak,
        protocol::{wl_output::WlOutput, wl_seat, wl_surface::WlSurface},
    },
    utils::{Logical, Point, SERIAL_COUNTER, Serial},
    wayland::compositor::with_states,
    wayland::input_method::InputMethodKeyboardGrab,
    wayland::shell::xdg::{
        PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
    },
};

use crate::{
    input::{ButtonGrab, InputTrigger},
    scene::Target,
    state::Nagi,
    window::{Mode, WindowId, tree_root},
};

// Smithay clears the role's parent *before* the null-buffer commit callback.
// Keep the owning tree only until the first unmap, dismissal or destruction.
#[derive(Default)]
struct PopupRoot(Cell<Option<Weak<WlSurface>>>);

fn remember_root(surface: &WlSurface, root: &WlSurface) {
    with_states(surface, |states| {
        states
            .data_map
            .get_or_insert(PopupRoot::default)
            .0
            .set(Some(root.downgrade()))
    });
}

fn take_root(surface: &WlSurface) -> Option<WlSurface> {
    with_states(surface, |states| {
        states.data_map.get::<PopupRoot>()?.0.take()?.upgrade().ok()
    })
}

impl XdgShellHandler for Nagi {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        self.scene.windows.insert(surface);
    }

    fn title_changed(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.scene.windows.id_for_surface(surface.wl_surface()) {
            let changed = self.scene.windows.rules.depends_on_title()
                && self
                    .scene
                    .windows
                    .refresh_policy(id, self.scene.layout.is_floating(id));
            if changed {
                self.invalidate_scene();
                self.request_redraw();
            }
            self.nagi_shell.metadata_changed(id);
        }
    }

    fn app_id_changed(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.scene.windows.id_for_surface(surface.wl_surface()) {
            let changed = self.scene.windows.rules.depends_on_app_id()
                && self
                    .scene
                    .windows
                    .refresh_policy(id, self.scene.layout.is_floating(id));
            if changed {
                self.invalidate_scene();
                self.request_redraw();
            }
            self.nagi_shell.metadata_changed(id);
        }
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        self.destroy_toplevel(surface.wl_surface());
    }

    fn move_request(&mut self, surface: ToplevelSurface, seat: wl_seat::WlSeat, serial: Serial) {
        self.request_window_drag(surface, seat, serial, None);
    }

    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        seat: wl_seat::WlSeat,
        serial: Serial,
        edges: smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::ResizeEdge,
    ) {
        self.request_window_drag(surface, seat, serial, Some(edges));
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        self.client_mode(surface, Mode::Maximize, true);
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        self.client_mode(surface, Mode::Maximize, false);
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, output: Option<WlOutput>) {
        let requested = output
            .as_ref()
            .and_then(smithay::output::Output::from_resource);
        self.client_fullscreen(surface, requested.as_ref());
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        self.client_mode(surface, Mode::Fullscreen, false);
    }

    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        crate::window::track_geometry(surface.wl_surface());
        let popup = PopupKind::Xdg(surface);
        if let Ok(root) = find_popup_root_surface(&popup) {
            remember_root(popup.wl_surface(), &root);
            self.inherit_scale(popup.wl_surface(), &root);
        }
        let _ = self.popups.track_popup(popup);
    }

    fn popup_destroyed(&mut self, surface: PopupSurface) {
        if smithay::utils::IsAlive::alive(surface.wl_surface()) {
            self.remove_popup(surface.wl_surface());
        }
    }

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        let bounds = self.layer_popup_bounds(&surface);
        surface.with_pending_state(|state| {
            state.geometry = bounds.map_or_else(
                || positioner.get_geometry(),
                |rect| positioner.get_unconstrained_geometry(rect),
            );
            state.positioner = positioner;
        });
        surface.send_repositioned(token);
    }

    fn grab(&mut self, surface: PopupSurface, seat: wl_seat::WlSeat, serial: Serial) {
        let popup = PopupKind::Xdg(surface.clone());
        let Ok(root) = find_popup_root_surface(&popup) else {
            surface.send_popup_done();
            return;
        };
        let owner = self.scene.owner(&root);
        let eligible = match &owner {
            Some(Target::Window(_)) => self.keyboard_root == owner,
            Some(Target::Layer(layer)) => {
                self.scene.exclusive_layer().is_none_or(|top| top == layer)
            }
            None => false,
        };
        if !self.seat.owns(&seat)
            || !eligible
            || !matches!(&self.input_trigger, Some(InputTrigger::Client { serial: s, target, .. })
                if *s == serial && Some(target) == owner.as_ref())
            || self.drag.is_some()
        {
            let _ = PopupManager::dismiss_popup(&root, &popup);
            return;
        }
        if let Ok(grab) = self
            .popups
            .grab_popup::<Self>(root, popup, &self.seat, serial)
        {
            if self.scene.overview.open() {
                self.settle_overview_swipe();
                self.cancel_overview_input();
            }
            // Retire the old keyboard grab before its pointer counterpart can
            // restore root focus or unset a submenu using the same serial.
            let keyboard = self.seat.get_keyboard().expect("keyboard device");
            let ime = keyboard.with_grab(|_, g| g.is::<InputMethodKeyboardGrab>()) == Some(true);
            if !ime && self.popup_grab.is_some() {
                keyboard.unset_grab(self);
            }
            if let Some(pointer) = self.seat.get_pointer() {
                let popup = ButtonGrab::Popup(PopupPointerGrab::new(&grab));
                pointer.set_grab(self, popup, serial, Focus::Keep);
            }
            // An IME grab forwards focus changes. Do not replace it: it can
            // remain active while the application opens a menu.
            if !ime {
                keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
            }
            keyboard.set_focus(
                self,
                grab.current_grab(),
                smithay::utils::SERIAL_COUNTER.next_serial(),
            );
            self.cancel_key_repeat();
            self.popup_grab = Some(grab);
            self.reroute_pointer();
        }
    }
}

impl Nagi {
    pub(super) fn attach_layer_popup(&mut self, root: &WlSurface, popup: PopupSurface) {
        remember_root(popup.wl_surface(), root);
        self.inherit_scale(popup.wl_surface(), root);
        // Transfer from Smithay's parentless list before an explicit grab can
        // be denied or dismissed, even before the first wl_surface.commit.
        self.popups.commit(popup.wl_surface());
    }

    fn layer_popup_bounds(
        &self,
        popup: &PopupSurface,
    ) -> Option<smithay::utils::Rectangle<i32, Logical>> {
        let kind = PopupKind::Xdg(popup.clone());
        let root = find_popup_root_surface(&kind).ok()?;
        let mut bounds = self.scene.panel_bounds(&root)?;
        bounds.loc -= get_popup_toplevel_coords(&kind);
        Some(bounds)
    }

    pub(super) fn handle_popup_commit(&mut self, surface: &WlSurface) {
        self.popups.commit(surface);
        let Some(PopupKind::Xdg(popup)) = self.popups.find_popup(surface) else {
            return;
        };
        crate::window::apply_popup_geometry(&popup);
        if popup.get_parent_surface().is_none() {
            let Some(root) = take_root(surface) else {
                return;
            };
            let before = PopupManager::popups_for_surface(&root);
            // The missing parent now makes this popup the root of precisely
            // the removed subtree. Keep any grabbing ancestor underneath it.
            if let Some(grab) = &mut self.popup_grab {
                while !grab.has_ended()
                    && grab
                        .current_grab()
                        .is_some_and(|top| tree_root(&top).as_ref() == surface)
                {
                    grab.ungrab(PopupUngrabStrategy::Topmost);
                }
            }
            let _ = PopupManager::dismiss_popup(&root, &PopupKind::Xdg(popup));
            self.finish_dismissal(&root, before);
            self.cleanup_popup_grab();
        } else if !popup.is_initial_configure_sent() {
            if let Some(bounds) = self.layer_popup_bounds(&popup) {
                popup.with_pending_state(|state| {
                    state.geometry = state.positioner.get_unconstrained_geometry(bounds)
                });
            }
            if let Err(error) = popup.send_configure() {
                self.fail(error.into());
            }
        }
    }

    pub(super) fn remove_popup(&mut self, surface: &WlSurface) {
        let root = take_root(surface);
        self.popups.cleanup();
        self.cleanup_popup_grab();
        if let Some(root) = root {
            self.leave_surface_tree(surface);
            self.popup_tree_changed(&root);
        }
    }

    fn popup_tree_changed(&mut self, root: &WlSurface) {
        let redraw = if let Some(id) = self.scene.windows.id_for_surface(root) {
            self.update_window_tree(id)
        } else {
            self.layer_tree_changed(root)
        };
        if redraw {
            self.request_redraw();
        }
    }

    fn finish_dismissal(
        &mut self,
        root: &WlSurface,
        before: impl Iterator<Item = (PopupKind, Point<i32, Logical>)>,
    ) {
        // Dismissal removes whole subtrees from Smithay immediately. Surviving
        // siblings keep their stacking order; don't send them a spurious leave.
        let mut remaining = PopupManager::popups_for_surface(root).peekable();
        for (popup, _) in before {
            let surface = popup.wl_surface();
            if remaining
                .next_if(|(p, _)| p.wl_surface() == surface)
                .is_none()
            {
                take_root(surface);
                self.leave_surface_tree(surface);
            }
        }
        self.popup_tree_changed(root);
    }

    pub(crate) fn dismiss_window_popups(&mut self, id: WindowId) {
        let root = self
            .scene
            .windows
            .get(id)
            .toplevel()
            .unwrap()
            .wl_surface()
            .clone();
        self.dismiss_root_popups(&root);
    }

    pub(crate) fn dismiss_root_popups(&mut self, root: &WlSurface) {
        if self
            .popup_grab
            .as_ref()
            .is_some_and(|grab| grab.keyboard_grab_start_data().focus.as_ref() == Some(root))
        {
            self.release_popup(SERIAL_COUNTER.next_serial());
        }
        // Do not resurrect ungrabbed menus on a later remap.
        for (popup, _) in PopupManager::popups_for_surface(root) {
            take_root(popup.wl_surface());
            self.leave_surface_tree(popup.wl_surface());
            let _ = PopupManager::dismiss_popup(root, &popup);
        }
    }

    pub(crate) fn dismiss_outside_popup(
        &mut self,
        hit: Option<&WlSurface>,
        serial: Serial,
        time: InputTime,
    ) -> bool {
        let Some(grab) = &self.popup_grab else {
            return false;
        };
        if let Some(hit) = hit
            && let Some(popup) = grab.current_grab()
            && popup.id().same_client_as(&hit.id())
        {
            return false;
        }
        self.dismiss_grab(serial, time);
        true
    }

    pub(crate) fn release_popup(&mut self, serial: Serial) {
        if self.popup_grab.is_some() {
            self.dismiss_grab(serial, InputTime::now());
        }
    }

    fn dismiss_grab(&mut self, serial: Serial, time: InputTime) {
        // The outside click is consumed, so neither focus nor a new trigger
        // necessarily replaces the authorization for this menu chain.
        self.input_trigger = None;
        let mut grab = self.popup_grab.take().unwrap();
        let root = grab.keyboard_grab_start_data().focus.clone().unwrap();
        let before = PopupManager::popups_for_surface(&root);
        grab.ungrab(PopupUngrabStrategy::All);
        self.finish_dismissal(&root, before);
        self.end_popup_focus(serial, time);
    }

    fn cleanup_popup_grab(&mut self) {
        if let Some(grab) = &self.popup_grab
            && grab.has_ended()
        {
            // A client closing its last popup may already have received a
            // new press for a different menu. Retire only the used serial.
            if matches!(&self.input_trigger, Some(InputTrigger::Client { serial, .. }) if *serial == grab.serial())
            {
                self.input_trigger = None;
            }
            self.popup_grab = None;
            self.end_popup_focus(SERIAL_COUNTER.next_serial(), InputTime::now());
        }
    }

    fn end_popup_focus(&mut self, serial: Serial, time: InputTime) {
        // A panel can open a menu without accepting keyboard focus itself.
        // Do not let the pointer grab restore focus to the panel in that case.
        if let Some(keyboard) = self.seat.get_keyboard()
            && keyboard.with_grab(|_, g| g.is::<PopupKeyboardGrab<Self>>()) == Some(true)
        {
            keyboard.unset_grab(self);
        }
        self.restore_keyboard_root(serial);
        if let Some(pending) = &mut self.deferred_focus {
            pending.popup_end = Some((serial, time));
        } else {
            self.unset_popup_pointer(serial, time);
        }
    }

    pub(super) fn unset_popup_pointer(&mut self, serial: Serial, time: InputTime) {
        // Public unset_grab restores pending_focus, which can still point at
        // the dismissed menu. End from inside the grab without restoring it;
        // hit-test once the current scene update (possibly unmap) is complete.
        if let Some(pointer) = self.seat.get_pointer()
            && pointer.with_grab(|_, g| {
                matches!(g.downcast_ref::<ButtonGrab>(), Some(ButtonGrab::Popup(_)))
            }) == Some(true)
        {
            let motion = MotionEvent {
                location: pointer.current_location(),
                serial,
                time,
            };
            pointer.motion(self, None, &motion);
        }
        self.invalidate_pointer();
    }
}
