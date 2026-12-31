use std::time::Instant;

use serde_json::{Value, json};
use smithay::utils::{Physical, Rectangle};

use crate::stats::Samples;

#[derive(Default)]
struct Timings {
    prepare: Samples,
    render: Samples,
    submit: Samples,
    submit_interval: Samples,
}

pub struct BenchmarkMetrics {
    started_at: Instant,
    last_submit: Option<Instant>,
    dispatches: u64,
    commits: u64,
    callback_only_commits: u64,
    frame_elements: u64,
    damage_rectangles: u64,
    damage_area_px: u64,
    timings: Timings,
}

impl BenchmarkMetrics {
    pub fn new() -> Self {
        let timings = Timings::default();
        Self {
            started_at: Instant::now(),
            last_submit: None,
            dispatches: 0,
            commits: 0,
            callback_only_commits: 0,
            frame_elements: 0,
            damage_rectangles: 0,
            damage_area_px: 0,
            timings,
        }
    }

    pub(super) fn record_dispatch(&mut self) {
        self.dispatches += 1;
    }

    pub fn record_commit(&mut self) {
        self.commits += 1;
    }

    pub fn record_callback_only_commit(&mut self) {
        self.callback_only_commits += 1;
    }

    pub fn record_render(
        &mut self,
        started: Instant,
        prepared: Instant,
        rendered: Instant,
        elements: usize,
    ) {
        self.timings.prepare.record(prepared - started);
        self.timings.render.record(rendered - prepared);
        self.frame_elements += elements as u64;
    }

    pub fn record_submission(
        &mut self,
        started: Instant,
        at: Instant,
        damage: &[Rectangle<i32, Physical>],
    ) {
        self.timings.submit.record(at - started);
        if let Some(previous) = self.last_submit.replace(at) {
            self.timings.submit_interval.record(at - previous);
        }
        self.damage_rectangles += damage.len() as u64;
        for rect in damage {
            self.damage_area_px += rect.size.w as u64 * rect.size.h as u64;
        }
    }

    pub fn report(&mut self, finished_at: Instant) -> Value {
        let timings = &mut self.timings;
        let draws = timings.render.count();
        let submitted = timings.submit.count();
        json!({
            "duration_ms": (finished_at - self.started_at).as_micros() as f64 / 1000.,
            "dispatches": self.dispatches,
            "commits": self.commits,
            "callback_only_commits": self.callback_only_commits,
            "redraw_events": draws,
            "no_damage": draws - submitted,
            "submit_success": submitted,
            "frame_elements": self.frame_elements,
            "damage_rectangles": self.damage_rectangles,
            "damage_area_px": self.damage_area_px,
            "prepare_us": timings.prepare.report(),
            "render_us": timings.render.report(),
            "submit_us": timings.submit.report(),
            "submit_interval_us": timings.submit_interval.report(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn percentile_uses_nearest_rank() {
        let mut timings = Samples::default();
        for micros in [10, 20, 30, 40] {
            timings.record(Duration::from_micros(micros));
        }
        let report = timings.report();
        let distribution = report.distribution.as_ref().unwrap();
        assert_eq!(distribution.p50, 20);
        assert_eq!(distribution.p95, 40);
        assert_eq!(distribution.p99, 40);
    }

    #[test]
    fn submission_intervals_span_skipped_draws() {
        let mut metrics = BenchmarkMetrics::new();
        let at = metrics.started_at;
        let end = at + Duration::from_micros(50);
        metrics.record_render(at, at, at, 1);
        metrics.record_submission(at, at, &[]);
        let skipped = at + Duration::from_micros(30);
        metrics.record_render(skipped, skipped, skipped, 1);
        metrics.record_render(end, end, end, 1);
        metrics.record_submission(end, end, &[]);
        let report = metrics.report(end);
        assert_eq!(report["submit_interval_us"]["count"], 1);
        assert_eq!(report["submit_interval_us"]["min"], 50);
    }

    #[test]
    fn empty_draw_counts_rendering_but_not_submission_or_damage() {
        let mut metrics = BenchmarkMetrics::new();
        let at = metrics.started_at;
        let t = |us| at + Duration::from_micros(us);
        let damage = [
            Rectangle::from_size((2, 3).into()),
            Rectangle::from_size((4, 5).into()),
        ];
        metrics.record_render(at, t(1), t(3), 4);
        metrics.record_render(t(6), t(10), t(15), 2);
        metrics.record_submission(t(15), t(21), &damage);
        let report = metrics.report(t(21));
        assert_eq!(report["prepare_us"]["max"], 4);
        assert_eq!(report["render_us"]["max"], 5);
        assert_eq!(report["submit_us"]["min"], 6);
        assert_eq!(report["submit_interval_us"]["count"], 0);
        assert_eq!(report["no_damage"], 1);
        assert_eq!(report["submit_success"], 1);
        assert_eq!(report["frame_elements"], 6);
        assert_eq!(report["damage_rectangles"], 2);
        assert_eq!(report["damage_area_px"], 26);
    }
}
