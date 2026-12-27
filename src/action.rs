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
                let Some(id) = self.layout.focused_in_direction(direction) else {
                    return false;
                };
                self.focus_window_with_serial(id, SERIAL_COUNTER.next_serial())
            }
        }
    }
}
