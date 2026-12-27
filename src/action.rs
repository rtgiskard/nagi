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
                let Some(id) = self.layout.focused_window() else {
                    return false;
                };
                let Some(toplevel) = self.windows.get(id).toplevel() else {
                    return false;
                };
                toplevel.send_close();
                true
            }
            Action::Focus(direction) => {
                let previous = self.layout.focused_window();
                if self.layout.focus_direction(direction).is_none() {
                    return false;
                }
                self.relayout(previous, SERIAL_COUNTER.next_serial());
                self.request_redraw();
                true
            }
        }
    }
}
