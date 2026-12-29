use super::Backend;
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
    redraw_due: Option<Instant>,
    // A pause, output removal or pending redraw invalidates scanout evidence.
    pub(super) settled: bool,
}

impl FrameClock {
    fn wait_for_callback(&mut self, now: Instant, period: Duration) {
        self.callback_due.get_or_insert_with(|| {
            self.next_callback
                .filter(|due| *due > now)
                .unwrap_or_else(|| now + period)
        });
    }

    fn sample_animation(
        &mut self,
        started: Instant,
        period: Duration,
        scrolling: bool,
        flip: bool,
    ) {
        self.settled = !scrolling;
        // A DRM flip supplies the next opportunity without an animation timer.
        self.redraw_due = (scrolling && !flip).then(|| started + period);
    }

    fn deadline(&self) -> Option<Instant> {
        self.redraw_due.into_iter().chain(self.callback_due).min()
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

    pub(crate) fn schedule_callbacks(&mut self, output: &Output) -> crate::Result<()> {
        if self.frame_clock.callback_due.is_some() {
            return Ok(());
        }
        self.frame_clock
            .wait_for_callback(Instant::now(), self.scene.period());
        self.schedule_tick(output)
    }

    pub(crate) fn scanout_settled(&self) -> bool {
        self.frame_clock.settled
    }

    pub(crate) fn finish_tick(
        &mut self,
        output: &Output,
        started: Instant,
        frame: FrameOutcome,
    ) -> crate::Result<()> {
        // A redraw without damage is still a sample of the latest layout.
        self.subscriptions.flush_drag();
        let now = Instant::now();
        if !frame.callbacks_pending {
            self.frame_clock.callback_due = None;
        } else if frame.submitted && self.frame_clock.next_callback.is_none_or(|due| now >= due) {
            self.grant_callbacks(output, now);
        } else {
            self.frame_clock.wait_for_callback(now, self.scene.period());
        }
        let scrolling = self.scene.scrolling();
        let flip = frame.submitted && matches!(self.backend, Some(Backend::Drm(_)));
        self.frame_clock
            .sample_animation(started, self.scene.period(), scrolling, flip);
        if scrolling && flip {
            self.request_redraw();
        }
        self.schedule_tick(output)
    }

    fn schedule_tick(&mut self, output: &Output) -> crate::Result<()> {
        let deadline = self.frame_clock.deadline();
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
                    let now = Instant::now();
                    if state.frame_clock.callback_due.is_some_and(|due| now >= due) {
                        state.grant_callbacks(&output, now);
                    }
                    if state.frame_clock.redraw_due.is_some_and(|due| now >= due) {
                        state.frame_clock.redraw_due = None;
                        if state.scene.scrolling() {
                            state.request_redraw();
                        }
                    }
                    if let Some(due) = state.frame_clock.deadline() {
                        state.frame_clock.timer.as_mut().unwrap().0 = due;
                        TimeoutAction::ToInstant(due)
                    } else {
                        state.frame_clock.timer = None;
                        TimeoutAction::Drop
                    }
                })?;
        self.frame_clock.timer = Some((deadline, token));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_sample_moves_only_the_animation_deadline() {
        let start = Instant::now();
        let period = Duration::from_micros(16_667);
        let next_draw = start + Duration::from_millis(15);
        let mut clock = FrameClock::default();
        clock.sample_animation(start, period, true, false);
        assert_eq!(clock.deadline(), Some(start + period));
        clock.wait_for_callback(start, period);
        clock.sample_animation(next_draw, period, true, false);
        clock.wait_for_callback(next_draw, period);
        assert_eq!(clock.deadline(), Some(start + period));
        clock.callback_due = None;
        assert_eq!(clock.deadline(), Some(next_draw + period));
        clock.sample_animation(next_draw, period, true, true);
        assert_eq!(clock.deadline(), None);
        assert!(!clock.settled);
        clock.sample_animation(next_draw, period, true, false);
        clock.sample_animation(next_draw, period, false, false);
        assert_eq!(clock.deadline(), None);
        assert!(clock.settled);
    }
}
