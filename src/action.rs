use smithay::{
    reexports::wayland_server::Resource,
    utils::{SERIAL_COUNTER, Serial},
    wayland::seat::WaylandFocus,
};

use crate::{layout::FocusDirection, state::Nagi, window::WindowId};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    CloseFocused,
    Focus(FocusDirection),
}

impl Nagi {
    pub fn execute_action(&mut self, action: Action) -> bool {
        match action {
            Action::CloseFocused => self.close_focused_window(),
            Action::Focus(direction) => {
                let Some(id) = self.layout.focused_in_direction(direction) else {
                    return false;
                };
                self.focus_window(id)
            }
        }
    }

    pub(crate) fn focus_window(&mut self, id: WindowId) -> bool {
        self.focus_window_with_serial(id, SERIAL_COUNTER.next_serial())
    }

    pub(crate) fn focus_window_with_serial(&mut self, id: WindowId, serial: Serial) -> bool {
        let Some(window) = self.space_window(id) else {
            return false;
        };
        if !self.windows.contains(id) || !self.layout.focus_window(id) {
            return false;
        }

        let previous = self.windows.focused();
        if previous != Some(id)
            && let Some(window) = previous.and_then(|previous| self.space_window(previous))
        {
            window.set_activated(false);
            if let Some(toplevel) = window.toplevel() {
                toplevel.send_pending_configure();
            }
        }

        self.space.raise_element(&window, true);
        window.set_activated(true);
        if let Some(toplevel) = window.toplevel() {
            toplevel.send_pending_configure();
        }
        self.windows.set_focused(Some(id));
        if let Some(surface) = self.windows.surface(id)
            && let Some(keyboard) = self.seat.get_keyboard()
        {
            keyboard.set_focus(self, Some(surface), serial);
        }
        self.request_redraw();
        true
    }

    pub(crate) fn close_focused_window(&mut self) -> bool {
        let Some(id) = self.windows.focused() else {
            return false;
        };
        let Some(window) = self.space_window(id) else {
            return false;
        };
        let Some(toplevel) = window.toplevel() else {
            return false;
        };
        toplevel.send_close();
        true
    }

    pub(crate) fn space_window(&self, id: WindowId) -> Option<smithay::desktop::Window> {
        let surface = self.windows.surface(id)?;
        self.space
            .elements()
            .find(|window| {
                window
                    .wl_surface()
                    .is_some_and(|candidate| candidate.id() == surface.id())
            })
            .cloned()
    }
}
