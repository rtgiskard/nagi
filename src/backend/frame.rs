#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameState {
    Idle,
    Queued,
    Requested,
    Rendering,
    NeedsRedraw,
    Submitted,
    QueuedAfterSubmit,
}

use crate::state::Nagi;
impl Nagi {
    pub fn set_redraw_sender(&mut self, sender: smithay::reexports::calloop::channel::Sender<()>) {
        self.redraw_sender = Some(sender);
    }

    pub fn request_redraw(&self) {
        match self.frame_state.get() {
            FrameState::Idle => {
                self.frame_state.set(FrameState::Queued);
                if let Some(sender) = &self.redraw_sender {
                    let _ = sender.send(());
                }
            }
            FrameState::Rendering => self.frame_state.set(FrameState::NeedsRedraw),
            FrameState::Submitted => self.frame_state.set(FrameState::QueuedAfterSubmit),
            FrameState::Queued
            | FrameState::Requested
            | FrameState::NeedsRedraw
            | FrameState::QueuedAfterSubmit => {}
        }
    }
}
