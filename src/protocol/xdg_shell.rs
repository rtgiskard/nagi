use smithay::{
    desktop::{
        PopupKeyboardGrab, PopupKind, PopupManager, PopupPointerGrab, find_popup_root_surface,
    },
    input::pointer::Focus,
    reexports::wayland_server::protocol::{wl_output::WlOutput, wl_seat, wl_surface::WlSurface},
    utils::Serial,
    wayland::shell::xdg::{
        PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
    },
};

use crate::state::Nagi;

impl XdgShellHandler for Nagi {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        self.scene.windows.insert(surface);
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        self.destroy_toplevel(surface.wl_surface());
    }

    // Decline these requests without sending a configure before the initial commit.
    fn maximize_request(&mut self, surface: ToplevelSurface) {
        decline(surface);
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        decline(surface);
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, _output: Option<WlOutput>) {
        decline(surface);
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        decline(surface);
    }

    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        let _ = self.popups.track_popup(PopupKind::Xdg(surface));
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
        surface.with_pending_state(|state| {
            state.geometry = positioner.get_geometry();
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
        if !self.seat.owns(&seat)
            || self.popup_trigger != Some(serial)
            || self.scene.windows.id_for_surface(&root) != self.scene.layout.focused_window()
            || self.scene.layout.focused_window().is_none()
            || self.pointer_drag.is_some()
            || self.touch_drag.is_some()
        {
            let _ = PopupManager::dismiss_popup(&root, &popup);
            return;
        }
        if let Ok(grab) = self
            .popups
            .grab_popup::<Self>(root, popup, &self.seat, serial)
        {
            // Retire the old keyboard grab before its pointer counterpart can
            // restore root focus or unset a submenu using the same serial.
            let keyboard = self.seat.get_keyboard().expect("keyboard device");
            if self.popup_grab.is_some() {
                keyboard.unset_grab(self);
            }
            if let Some(pointer) = self.seat.get_pointer() {
                pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
            }
            keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
            keyboard.set_focus(
                self,
                grab.current_grab(),
                smithay::utils::SERIAL_COUNTER.next_serial(),
            );
            self.popup_grab = Some(grab);
            self.invalidate_pointer();
        }
    }
}

impl Nagi {
    pub(crate) fn release_popup(&mut self, serial: Serial) {
        let Some(mut grab) = self.popup_grab.take() else {
            return;
        };
        grab.ungrab(smithay::desktop::PopupUngrabStrategy::All);
        // Unsetting the popup pointer grab also restores the keyboard.
        if let Some(pointer) = self.seat.get_pointer()
            && pointer.with_grab(|_, g| g.is::<PopupPointerGrab<Self>>()) == Some(true)
        {
            pointer.unset_grab(self, serial, smithay::backend::input::InputTime::now());
        }
    }
}

fn decline(surface: ToplevelSurface) {
    if surface.is_initial_configure_sent() {
        surface.send_configure();
    }
}

pub(super) fn handle_popup_commit(popups: &mut PopupManager, surface: &WlSurface) {
    popups.commit(surface);
    if let Some(PopupKind::Xdg(popup)) = popups.find_popup(surface)
        && !popup.is_initial_configure_sent()
    {
        popup.send_configure().expect("initial popup configure");
    }
}
