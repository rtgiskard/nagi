use crate::{
    protocol::nagi_shell::nagi_diagnostics_v1::{
        self as wire, Counter, NagiDiagnosticsV1, PlaneSet, Series,
    },
    stats::Samples,
};
#[cfg(test)]
use serde_json::json;
use smithay::utils::{Clock, Monotonic};
use std::time::Duration;

pub(super) fn now() -> Duration {
    Clock::<Monotonic>::new().now().into()
}

#[derive(Clone, Copy)]
pub(super) enum CursorPath {
    Hardware,
    Software,
    Absent,
}

#[derive(Clone, Copy)]
pub(super) struct Planes {
    // Smithay exposes the allocated buffer format only for composed frames.
    pub swapchain: Option<smithay::backend::allocator::Format>,
    pub cursor: CursorPath,
    pub overlays: usize,
}

impl Planes {
    fn modifier(self) -> Option<String> {
        self.swapchain.map(|f| match f.modifier {
            smithay::backend::allocator::Modifier::Invalid => "implicit".to_owned(),
            modifier => format!("{:#x}", u64::from(modifier)),
        })
    }

    pub(super) fn publish(self, resource: &NagiDiagnosticsV1, set: PlaneSet) {
        resource.planes(
            set,
            self.swapchain.map(|f| format!("{:?}", f.code)),
            self.modifier(),
            match self.cursor {
                CursorPath::Hardware => wire::CursorPath::Hardware,
                CursorPath::Software => wire::CursorPath::Software,
                CursorPath::Absent => wire::CursorPath::Absent,
            },
            self.overlays as u32,
        );
    }
}

#[derive(Default)]
pub(super) struct Stats {
    started: Duration,
    draw_started: Duration,
    // Nagi only queues one frame at a time. A new measurement never inherits
    // a submission from warmup or an earlier client.
    pending: Option<Duration>,
    last_flip: Option<Duration>,
    last_sequence: Option<u32>,
    pub draws: u64,
    pub attempts: u64,
    pub no_damage: u64,
    pub captures: usize,
    pub retries_cursor: u64,
    pub retries_vrr: u64,
    resets: u64,
    queued: u64,
    presented: u64,
    abandoned: u64,
    direct: u64,
    hardware: u64,
    software: u64,
    overlays: u64,
    missing_time: u64,
    before_queue_return: u64,
    nonmonotonic: u64,
    sequence_delta: u64,
    pub prepare: Samples,
    pub capture: Samples,
    pub render: Samples,
    pub wait: Samples,
    queue: Samples,
    draw_to_queue: Samples,
    queue_to_flip: Samples,
    queue_to_event: Samples,
    event_lead: Samples,
    dispatch: Samples,
    interval: Samples,
}

impl Stats {
    pub fn new() -> Self {
        Self {
            started: now(),
            ..Self::default()
        }
    }

    pub fn begin_draw(&mut self) {
        self.draws += 1;
        self.draw_started = now();
    }

    pub fn prepared(&mut self) -> Duration {
        let prepared = now();
        self.prepare.record(prepared - self.draw_started);
        prepared
    }

    pub fn queue_returned(&mut self, start: Duration, success: bool) {
        let end = now();
        self.queue.record(end - start);
        if success {
            self.queued(self.draw_started, end);
        }
    }

    fn queued(&mut self, start: Duration, queued: Duration) {
        self.queued += 1;
        self.pending = Some(queued);
        self.draw_to_queue.record(queued - start);
    }

    pub fn reset_scanout(&mut self) {
        self.resets += 1;
        self.abandoned += u64::from(self.pending.take().is_some());
        self.last_flip = None;
        self.last_sequence = None;
    }

    pub fn complete(
        &mut self,
        planes: Planes,
        sequence: Option<u32>,
        flip: Option<Duration>,
        dispatched: Duration,
    ) {
        let Some(queued) = self.pending.take() else {
            return;
        };
        self.presented += 1;
        self.direct += u64::from(planes.swapchain.is_none());
        self.overlays += u64::from(planes.overlays > 0);
        match planes.cursor {
            CursorPath::Hardware => self.hardware += 1,
            CursorPath::Software => self.software += 1,
            CursorPath::Absent => (),
        }
        if let (Some(prev), Some(seq)) = (self.last_sequence, sequence) {
            self.sequence_delta += u64::from(seq.wrapping_sub(prev));
        }
        self.last_sequence = sequence;
        self.queue_to_event.record(dispatched - queued);
        let Some(time) = flip else {
            self.missing_time += 1;
            self.last_flip = None;
            return;
        };
        // Kernel timestamps describe the refresh boundary, not when the
        // driver signalled completion. The event can arrive before it.
        if let Some(delta) = dispatched.checked_sub(time) {
            self.dispatch.record(delta);
        } else {
            self.event_lead.record(time - dispatched);
        }
        if let Some(delta) = time.checked_sub(queued) {
            self.queue_to_flip.record(delta);
        } else {
            self.before_queue_return += 1;
        }
        if let Some(prev) = self.last_flip.replace(time) {
            if time > prev {
                self.interval.record(time - prev);
            } else {
                self.nonmonotonic += 1;
            }
        }
    }

    pub(super) fn publish(mut self, resource: &NagiDiagnosticsV1) {
        for (kind, value) in [
            (
                Counter::DurationUs,
                (now() - self.started).as_micros() as u64,
            ),
            (Counter::Draws, self.draws),
            (Counter::RenderAttempts, self.attempts),
            (Counter::NoDamage, self.no_damage),
            (Counter::Queued, self.queued),
            (Counter::Presented, self.presented),
            (Counter::Abandoned, self.abandoned),
            (Counter::InFlight, self.pending.is_some().into()),
            (Counter::ScanoutResets, self.resets),
            (Counter::Captures, self.captures as u64),
            (Counter::SyncWaits, self.wait.count()),
            (Counter::CursorFallbacks, self.retries_cursor),
            (Counter::VrrFallbacks, self.retries_vrr),
            (Counter::MissingTimestamps, self.missing_time),
            (Counter::NonmonotonicTimestamps, self.nonmonotonic),
            (Counter::FlipBeforeQueueReturn, self.before_queue_return),
            (Counter::SequenceDelta, self.sequence_delta),
            (Counter::PrimaryDirect, self.direct),
            (Counter::PrimaryComposited, self.presented - self.direct),
            (Counter::CursorHardware, self.hardware),
            (Counter::CursorSoftware, self.software),
            (
                Counter::CursorAbsent,
                self.presented - self.hardware - self.software,
            ),
            (Counter::OverlayFrames, self.overlays),
        ] {
            resource.metric(kind, (value >> 32) as u32, value as u32);
        }
        for (kind, samples) in [
            (Series::Prepare, &mut self.prepare),
            (Series::Capture, &mut self.capture),
            (Series::Render, &mut self.render),
            (Series::SyncWait, &mut self.wait),
            (Series::Queue, &mut self.queue),
            (Series::DrawToQueue, &mut self.draw_to_queue),
            (Series::QueueToFlip, &mut self.queue_to_flip),
            (Series::QueueToEvent, &mut self.queue_to_event),
            (Series::FlipDispatch, &mut self.dispatch),
            (Series::EventLead, &mut self.event_lead),
            (Series::PresentationInterval, &mut self.interval),
        ] {
            let summary = samples.report();
            let d = summary.distribution.unwrap_or_default();
            resource.timing(
                kind,
                summary.count as u32,
                (summary.dropped >> 32) as u32,
                summary.dropped as u32,
                (d.min >> 32) as u32,
                d.min as u32,
                (d.p50 >> 32) as u32,
                d.p50 as u32,
                (d.p95 >> 32) as u32,
                d.p95 as u32,
                (d.p99 >> 32) as u32,
                d.p99 as u32,
                (d.max >> 32) as u32,
                d.max as u32,
            );
        }
    }

    #[cfg(test)]
    pub fn report(mut self) -> serde_json::Value {
        let elapsed = now() - self.started;
        json!({
            "duration_ms": elapsed.as_micros() as f64 / 1000.,
            "draws": self.draws, "render_attempts": self.attempts,
            "no_damage": self.no_damage, "queued": self.queued, "presented": self.presented,
            "abandoned": self.abandoned, "in_flight": u64::from(self.pending.is_some()),
            "scanout_resets": self.resets, "captures": self.captures, "sync_waits": self.wait.count(),
            "cursor_fallbacks": self.retries_cursor, "vrr_fallbacks": self.retries_vrr,
            "missing_timestamps": self.missing_time, "nonmonotonic_timestamps": self.nonmonotonic,
            "flip_before_queue_return": self.before_queue_return, "sequence_delta": self.sequence_delta,
            "planes": {
                "primary_direct": self.direct, "primary_composited": self.presented-self.direct,
                "cursor_hardware": self.hardware, "cursor_software": self.software,
                "cursor_absent": self.presented-self.hardware-self.software, "overlay_frames": self.overlays
            },
            "timing_us": {
                "prepare": self.prepare.report(), "capture": self.capture.report(),
                "render": self.render.report(), "sync_wait": self.wait.report(), "queue": self.queue.report(),
                "draw_to_queue": self.draw_to_queue.report(), "queue_to_flip": self.queue_to_flip.report(),
                "queue_to_event": self.queue_to_event.report(), "flip_dispatch": self.dispatch.report(),
                "event_lead": self.event_lead.report(), "presentation_interval": self.interval.report()
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const PLANES: Planes = Planes {
        swapchain: None,
        cursor: CursorPath::Hardware,
        overlays: 0,
    };
    #[test]
    fn early_event_keeps_refresh_timing_without_inventing_dispatch_delay() {
        let mut s = Stats::new();
        let t = Duration::from_micros;
        s.queued(t(1), t(2));
        s.complete(PLANES, Some(1), Some(t(20)), t(17));
        s.queued(t(21), t(42));
        s.complete(PLANES, Some(2), Some(t(40)), t(45));
        let r = s.report();
        let times = &r["timing_us"];
        assert_eq!(times["event_lead"]["p50"], 3);
        assert_eq!(times["flip_dispatch"]["min"], 5);
        assert_eq!(times["queue_to_flip"]["min"], 18);
        assert_eq!(times["presentation_interval"]["p50"], 20);
        assert_eq!(r["flip_before_queue_return"], 1);
    }
    #[test]
    fn boundaries_do_not_inherit_flips_or_join_intervals() {
        let mut s = Stats::new();
        let t = Duration::from_micros;
        s.complete(PLANES, Some(42), Some(t(1)), t(2));
        s.queued(t(3), t(4));
        s.complete(PLANES, Some(u32::MAX), Some(t(5)), t(6));
        s.queued(t(7), t(8));
        s.complete(PLANES, Some(1), Some(t(10)), t(11));
        s.queued(t(12), t(13));
        s.reset_scanout();
        s.queued(t(14), t(15));
        s.complete(PLANES, None, None, t(20));
        s.queued(t(21), t(22));
        let r = s.report();
        assert_eq!(r["presented"], 3);
        assert_eq!(r["sequence_delta"], 2);
        assert_eq!(r["timing_us"]["presentation_interval"]["max"], 5);
        assert_eq!(r["timing_us"]["queue_to_flip"]["count"], 2);
        assert_eq!(r["in_flight"], 1);
        assert_eq!(r["abandoned"], 1);
    }
}
