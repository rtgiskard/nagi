use super::Backend;
use crate::state::Nagi;
use smithay::{
    output::Output,
    reexports::calloop::{
        LoopHandle, RegistrationToken,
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
    // Capture can request a frame without invalidating the last visibility result.
    settled: bool,
}

impl FrameClock {
    // Keep timer lateness from shifting the callback cadence after every grant.
    fn next_callback_deadline(&self, now: Instant, period: Duration) -> Instant {
        let Some(due) = self.next_callback else {
            return now + period;
        };
        if due > now {
            return due;
        }
        // After a missed cycle or idle, don't follow a late grant with
        // another callback almost immediately just to recover the old phase.
        if now.duration_since(due) >= period {
            return now + period;
        }
        due + period
    }

    fn wait_for_callback(&mut self, now: Instant, period: Duration) {
        if self.callback_due.is_none() {
            self.callback_due = Some(self.next_callback_deadline(now, period));
        }
    }

    fn finish_callbacks(&mut self, frame: FrameOutcome, now: Instant, period: Duration) -> bool {
        if !frame.callbacks_pending {
            self.callback_due = None;
            return false;
        }
        if frame.submitted && self.next_callback.is_none_or(|due| now >= due) {
            self.grant(now, period);
            return true;
        }
        self.wait_for_callback(now, period);
        false
    }

    fn sample_animation(
        &mut self,
        started: Instant,
        period: Duration,
        animating: bool,
        moving: bool,
        flip: bool,
    ) {
        // Paint-only fades do not invalidate surface membership or hit geometry.
        self.settled = !moving;
        // A DRM flip supplies the next opportunity without an animation timer.
        self.redraw_due = (animating && !flip).then(|| started + period);
    }

    fn deadline(&self) -> Option<Instant> {
        self.redraw_due.into_iter().chain(self.callback_due).min()
    }

    fn grant(&mut self, now: Instant, period: Duration) {
        self.callback_due = None;
        self.next_callback = Some(self.next_callback_deadline(now, period));
    }

    fn schedule(
        &mut self,
        events: &LoopHandle<'static, Nagi>,
        output: &Output,
    ) -> crate::Result<()> {
        let deadline = self.deadline();
        if self.timer.as_ref().map(|(due, _)| *due) == deadline {
            return Ok(());
        }
        if let Some((_, token)) = self.timer.take() {
            events.remove(token);
        }
        if let Some(deadline) = deadline {
            let output = output.clone();
            let token = events
                .insert_source(Timer::from_deadline(deadline), move |_, _, state| {
                    state.frame_timeout(&output)
                })?;
            self.timer = Some((deadline, token));
        }
        Ok(())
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

    fn output_clock_mut(
        &mut self,
        output: &Output,
    ) -> (&mut FrameClock, &LoopHandle<'static, Self>) {
        let clock = if self.uses_output_clocks() {
            self.output_frame_clocks.entry(output.clone()).or_default()
        } else {
            &mut self.frame_clock
        };
        (clock, &self.events)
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

    pub(crate) fn schedule_callbacks(&mut self, output: &Output) -> crate::Result<()> {
        if self.output_dark(output) {
            return Ok(());
        }
        let period = self.scene.period_for(output);
        let (clock, events) = self.output_clock_mut(output);
        if clock.callback_due.is_some() {
            return Ok(());
        }
        clock.wait_for_callback(Instant::now(), period);
        clock.schedule(events, output)
    }

    // Don't allocate clocks for outputs that haven't drawn or were suspended.
    pub(super) fn invalidate_scanout(&mut self, output: Option<&Output>) {
        if !self.uses_output_clocks() {
            self.frame_clock.settled = false;
        } else if let Some(output) = output {
            if let Some(clock) = self.output_frame_clocks.get_mut(output) {
                clock.settled = false;
            }
        } else {
            for clock in self.output_frame_clocks.values_mut() {
                clock.settled = false;
            }
        }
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
        let active = self.scene.is_active_output(output);
        let moving = active && self.scene.moving();
        let animating = active && self.scene.animating();
        let flip = frame.submitted && self.direct_session();
        let mut frame = frame;
        if !frame.callbacks_pending {
            frame.callbacks_pending = self.capture.callbacks_pending(&self.scene, output);
        }
        let (clock, events) = self.output_clock_mut(output);
        let grant = clock.finish_callbacks(frame, now, period);
        clock.sample_animation(started, period, animating, moving, flip);
        let scheduled = clock.schedule(events, output);
        if grant {
            self.send_callbacks(output);
        }
        if animating && flip {
            self.request_output_frame(output);
        }
        scheduled
    }

    fn frame_timeout(&mut self, output: &Output) -> TimeoutAction {
        // A timer must never recreate a clock after unplug or suspension.
        let clock = if self.uses_output_clocks() {
            let Some(clock) = self.output_frame_clocks.get_mut(output) else {
                return TimeoutAction::Drop;
            };
            clock
        } else {
            &mut self.frame_clock
        };
        let now = Instant::now();
        let grant = clock.callback_due.is_some_and(|due| now >= due);
        let redraw = clock.redraw_due.is_some_and(|due| now >= due);
        if grant {
            clock.grant(now, self.scene.period_for(output));
        }
        if redraw {
            clock.redraw_due = None;
        }
        let action = if let Some(due) = clock.deadline() {
            clock.timer.as_mut().unwrap().0 = due;
            TimeoutAction::ToInstant(due)
        } else {
            clock.timer = None;
            TimeoutAction::Drop
        };
        if grant {
            self.send_callbacks(output);
        }
        if redraw && self.scene.animating() && self.scene.is_active_output(output) {
            self.request_output_frame(output);
        }
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_submission_supersedes_a_timer_without_granting_twice() {
        let now = Instant::now();
        let period = Duration::from_millis(10);
        let frame = |submitted| FrameOutcome {
            submitted,
            callbacks_pending: true,
        };
        let mut clock = FrameClock::default();
        assert!(!clock.finish_callbacks(frame(false), now, period));
        let submitted = now + period / 2;
        assert!(clock.finish_callbacks(frame(true), submitted, period));
        assert_eq!(clock.deadline(), None);
        assert!(!clock.finish_callbacks(frame(true), now + period, period));
        assert_eq!(clock.deadline(), Some(submitted + period));
        assert!(clock.finish_callbacks(frame(true), submitted + period, period));
        assert_eq!(clock.deadline(), None);
    }

    #[test]
    fn late_grants_keep_the_original_refresh_phase() {
        let now = Instant::now();
        let period = Duration::from_millis(10);
        let frame = |submitted| FrameOutcome {
            submitted,
            callbacks_pending: true,
        };
        let mut clock = FrameClock::default();
        assert!(clock.finish_callbacks(frame(true), now, period));

        let late = now + period + Duration::from_millis(2);
        assert!(clock.finish_callbacks(frame(true), late, period));
        assert!(!clock.finish_callbacks(frame(true), late, period));
        assert_eq!(clock.deadline(), Some(now + period * 2));
    }

    #[test]
    fn high_refresh_timers_absorb_dispatch_latency_without_catch_up_grants() {
        for hz in [144, 240] {
            let start = Instant::now();
            let period = Duration::from_secs_f64(1. / f64::from(hz));
            let mut clock = FrameClock::default();
            let late = Duration::from_micros(250);
            clock.grant(start, period);
            for tick in 1..=hz {
                clock.wait_for_callback(start + period * (tick - 1) + late, period);
                let due = start + period * tick;
                assert_eq!(clock.deadline(), Some(due));
                clock.grant(due + late, period);
            }
            let stalled = start + period * (hz + 4) - late;
            clock.grant(stalled, period);
            assert!(!clock.finish_callbacks(
                FrameOutcome {
                    submitted: true,
                    callbacks_pending: true,
                },
                stalled,
                period
            ));
            assert_eq!(clock.deadline(), Some(stalled + period));
        }
    }

    #[test]
    fn a_restarted_clock_starts_a_fresh_callback_phase() {
        let now = Instant::now();
        let period = Duration::from_millis(10);
        let frame = || FrameOutcome {
            submitted: true,
            callbacks_pending: true,
        };
        let mut clock = FrameClock::default();
        assert!(clock.finish_callbacks(frame(), now, period));

        let restarted = now + Duration::from_secs(1);
        clock = FrameClock::default();
        assert!(clock.finish_callbacks(frame(), restarted, period));
        assert_eq!(clock.next_callback, Some(restarted + period));
    }

    #[test]
    fn paint_only_flip_keeps_the_static_callback_deadline() {
        let now = Instant::now();
        let period = Duration::from_millis(16);
        let mut clock = FrameClock::default();
        clock.wait_for_callback(now, period);
        clock.sample_animation(now, period, true, false, true);
        assert!(clock.settled);
        assert_eq!(clock.deadline(), Some(now + period));
        assert_eq!(clock.redraw_due, None);
    }

    #[test]
    fn a_new_sample_moves_only_the_animation_deadline() {
        let start = Instant::now();
        let period = Duration::from_micros(16_667);
        let next_draw = start + Duration::from_millis(15);
        let mut clock = FrameClock::default();
        clock.sample_animation(start, period, true, false, false);
        assert!(clock.settled);
        assert_eq!(clock.deadline(), Some(start + period));
        clock.wait_for_callback(start, period);
        clock.sample_animation(next_draw, period, true, true, false);
        clock.wait_for_callback(next_draw, period);
        assert_eq!(clock.deadline(), Some(start + period));
        clock.callback_due = None;
        assert_eq!(clock.deadline(), Some(next_draw + period));
        clock.sample_animation(next_draw, period, true, true, true);
        assert_eq!(clock.deadline(), None);
        assert!(!clock.settled);
        clock.sample_animation(next_draw, period, true, true, false);
        clock.sample_animation(next_draw, period, false, false, false);
        assert_eq!(clock.deadline(), None);
        assert!(clock.settled);
    }
}
