use smithay::utils::SERIAL_COUNTER;

use crate::{layout::FocusDirection, state::Nagi};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    CloseFocused,
    Focus(FocusDirection),
}

impl Nagi {
    pub fn execute_action(&mut self, action: Action) -> bool {
        match action {
            Action::CloseFocused => {
                let Some(id) = self.scene.layout.focused_window() else {
                    return false;
                };
                let Some(toplevel) = self.scene.windows.get(id).toplevel() else {
                    return false;
                };
                toplevel.send_close();
                true
            }
            Action::Focus(direction) => {
                let previous = self.scene.layout.focused_window();
                let view = self.scene.view_x();
                if self.scene.layout.focus_direction(direction).is_none() {
                    return false;
                }
                self.scene.scroll_from(view);
                self.apply_focus(previous, SERIAL_COUNTER.next_serial());
                self.request_redraw();
                true
            }
        }
    }
}
