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
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, _output: Option<WlOutput>) {
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        if self.popups.track_popup(PopupKind::Xdg(surface)).is_ok() {
            self.request_redraw();
        }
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
        self.invalidate_scene();
        self.request_redraw();
    }

    fn grab(&mut self, surface: PopupSurface, _seat: wl_seat::WlSeat, serial: Serial) {
        let popup = PopupKind::Xdg(surface);
        let Ok(root) = find_popup_root_surface(&popup) else {
            return;
        };
        if let Ok(grab) = self
            .popups
            .grab_popup::<Self>(root, popup, &self.seat, serial)
        {
            if let Some(keyboard) = self.seat.get_keyboard() {
                keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
            }
            if let Some(pointer) = self.seat.get_pointer() {
                pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
            }
            self.popup_grab = Some(grab);
            self.invalidate_pointer();
        }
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
