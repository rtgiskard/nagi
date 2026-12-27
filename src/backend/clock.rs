use crate::state::Nagi;
use smithay::{
    output::Output,
    reexports::calloop::{
        RegistrationToken,
        timer::{TimeoutAction, Timer},
    },
};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct FrameClock {
    timer: Option<(Instant, RegistrationToken)>,
    // A grant limits the next opportunity, even when nothing is waiting yet.
    next_callback: Option<Instant>,
    callback_due: Option<Instant>,
}

impl FrameClock {
    fn wait_for_callback(&mut self, now: Instant, period: Duration) {
        self.callback_due.get_or_insert_with(|| {
            self.next_callback
                .filter(|due| *due > now)
                .unwrap_or_else(|| now + period)
        });
    }
}

pub(crate) struct FrameOutcome {
    pub submitted: bool,
    pub callbacks_pending: bool,
}

impl Nagi {
    pub(crate) fn cancel_frame_timer(&mut self) {
        if let Some((_, token)) = self.frame_clock.timer.take() {
            self.events.remove(token);
        }
        self.frame_clock = FrameClock::default();
    }

    fn grant_callbacks(&mut self, output: &Output, now: Instant) {
        self.send_callbacks(output);
        self.frame_clock.callback_due = None;
        self.frame_clock.next_callback = Some(now + self.scene.period());
    }

    pub(crate) fn finish_tick(
        &mut self,
        output: &Output,
        frame: FrameOutcome,
    ) -> crate::Result<()> {
        let now = Instant::now();
        if !frame.callbacks_pending {
            self.frame_clock.callback_due = None;
        } else if frame.submitted && self.frame_clock.next_callback.is_none_or(|due| now >= due) {
            self.grant_callbacks(output, now);
        } else {
            self.frame_clock.wait_for_callback(now, self.scene.period());
        }
        self.schedule_tick(output)
    }

    fn schedule_tick(&mut self, output: &Output) -> crate::Result<()> {
        let deadline = self.frame_clock.callback_due;
        if self.frame_clock.timer.as_ref().map(|(due, _)| *due) == deadline {
            return Ok(());
        }
        if let Some((_, token)) = self.frame_clock.timer.take() {
            self.events.remove(token);
        }
        let Some(deadline) = deadline else {
            return Ok(());
        };
        let output = output.clone();
        let token =
            self.events
                .insert_source(Timer::from_deadline(deadline), move |_, _, state| {
                    state.frame_clock.timer = None;
                    state.grant_callbacks(&output, Instant::now());
                    TimeoutAction::Drop
                })?;
        self.frame_clock.timer = Some((deadline, token));
        Ok(())
    }
}
