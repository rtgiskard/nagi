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
    fn uses_output_clocks(&self) -> bool {
        // Only Winit guarantees a single output for the backend's lifetime.
        !matches!(self.backend, Some(Backend::Winit(_)))
    }

    fn output_clock_mut(&mut self, output: &Output) -> &mut FrameClock {
        if self.uses_output_clocks() {
            self.output_frame_clocks.entry(output.clone()).or_default()
        } else {
            &mut self.frame_clock
        }
    }

    pub(crate) fn cancel_output_frame_timer(&mut self, output: &Output) {
        if !self.uses_output_clocks() {
            self.cancel_frame_timer();
            return;
        }
        if let Some(mut clock) = self.output_frame_clocks.remove(output)
            && let Some((_, token)) = clock.timer.take()
        {
            self.events.remove(token);
        }
    }

    pub(crate) fn cancel_frame_timer(&mut self) {
        if let Some((_, token)) = self.frame_clock.timer.take() {
            self.events.remove(token);
        }
        self.frame_clock = FrameClock::default();
        for clock in self.output_frame_clocks.values_mut() {
            if let Some((_, token)) = clock.timer.take() {
                self.events.remove(token);
            }
        }
        self.output_frame_clocks.clear();
    }

    fn grant_callbacks(&mut self, output: &Output, now: Instant) {
        self.send_callbacks(output);
        let period = self.scene.period_for(output);
        let clock = self.output_clock_mut(output);
        clock.callback_due = None;
        clock.next_callback = Some(now + period);
    }

    pub(crate) fn schedule_callbacks(&mut self, output: &Output) -> crate::Result<()> {
        if self.output_dark(output) {
            return Ok(());
        }
        let period = self.scene.period_for(output);
        let clock = self.output_clock_mut(output);
        if clock.callback_due.is_some() {
            return Ok(());
        }
        clock.wait_for_callback(Instant::now(), period);
        self.schedule_tick(output)
    }

    pub(crate) fn scanout_settled(&self, output: &Output) -> bool {
        if self.uses_output_clocks() {
            // Pausing the seat drops clocks, not the last primary-output hints.
            self.output_frame_clocks
                .get(output)
                .is_some_and(|clock| clock.settled)
        } else {
            self.frame_clock.settled
        }
    }

    pub(crate) fn finish_tick(
        &mut self,
        output: &Output,
        started: Instant,
        frame: FrameOutcome,
    ) -> crate::Result<()> {
        // Sample geometry that changed during an interactive drag at the
        // redraw boundary; unrelated redraws are not desktop changes.
        self.nagi_shell.flush_drag();
        let now = Instant::now();
        let period = self.scene.period_for(output);
        let grant = {
            let clock = self.output_clock_mut(output);
            if !frame.callbacks_pending {
                clock.callback_due = None;
                false
            } else if frame.submitted && clock.next_callback.is_none_or(|due| now >= due) {
                true
            } else {
                clock.wait_for_callback(now, period);
                false
            }
        };
        if grant {
            self.grant_callbacks(output, now);
        }
        let scrolling = self.scene.scrolling() && self.scene.is_active_output(output);
        let flip = frame.submitted && matches!(self.backend, Some(Backend::Drm(_)));
        self.output_clock_mut(output)
            .sample_animation(started, period, scrolling, flip);
        if scrolling && flip {
            self.request_output_redraw(output);
        }
        self.schedule_tick(output)
    }

    fn schedule_tick(&mut self, output: &Output) -> crate::Result<()> {
        let use_output_clock = self.uses_output_clocks();
        let (deadline, old_token) = {
            let clock = self.output_clock_mut(output);
            let deadline = clock.deadline();
            if clock.timer.as_ref().map(|(due, _)| *due) == deadline {
                return Ok(());
            }
            (deadline, clock.timer.take().map(|(_, token)| token))
        };
        if let Some(token) = old_token {
            self.events.remove(token);
        }
        let Some(deadline) = deadline else {
            return Ok(());
        };
        let timer_output = output.clone();
        let token =
            self.events
                .insert_source(Timer::from_deadline(deadline), move |_, _, state| {
                    let now = Instant::now();
                    let (callback_due, redraw_due) = {
                        let clock = if use_output_clock {
                            state.output_frame_clocks.get(&timer_output)
                        } else {
                            Some(&state.frame_clock)
                        };
                        (
                            clock.is_some_and(|clock| {
                                clock.callback_due.is_some_and(|due| now >= due)
                            }),
                            clock.is_some_and(|clock| {
                                clock.redraw_due.is_some_and(|due| now >= due)
                            }),
                        )
                    };
                    if callback_due {
                        state.grant_callbacks(&timer_output, now);
                    }
                    if redraw_due {
                        let clock = if use_output_clock {
                            state.output_frame_clocks.get_mut(&timer_output)
                        } else {
                            Some(&mut state.frame_clock)
                        };
                        if let Some(clock) = clock {
                            clock.redraw_due = None;
                        }
                        if state.scene.scrolling() && state.scene.is_active_output(&timer_output) {
                            state.request_output_redraw(&timer_output);
                        }
                    }
                    let clock = if use_output_clock {
                        state.output_frame_clocks.get_mut(&timer_output)
                    } else {
                        Some(&mut state.frame_clock)
                    };
                    if let Some(clock) = clock {
                        if let Some(due) = clock.deadline() {
                            clock.timer.as_mut().unwrap().0 = due;
                            TimeoutAction::ToInstant(due)
                        } else {
                            clock.timer = None;
                            TimeoutAction::Drop
                        }
                    } else {
                        TimeoutAction::Drop
                    }
                })?;
        self.output_clock_mut(output).timer = Some((deadline, token));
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
