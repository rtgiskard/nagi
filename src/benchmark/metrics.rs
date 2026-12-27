use std::{collections::HashMap, time::Instant};

use smithay::{
    backend::renderer::element::RenderElementStates,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
};

use crate::window::WindowId;

const MAX_PENDING_SAMPLES: usize = 100_000;
const MAX_LATENCY_SAMPLES: usize = 100_000;

type PendingSurface = (WlSurface, Vec<Instant>);

pub struct BenchmarkMetrics {
    started_at: Option<Instant>,
    commits: u64,
    redraw_events: u64,
    submit_success: u64,
    pending_commits: HashMap<WindowId, PendingSurface>,
    pending_client_resizes: HashMap<WindowId, PendingSurface>,
    pending_output_resizes: Vec<Instant>,
    last_output_size: Option<(i32, i32)>,
    commit_to_submit_us: Vec<u64>,
    client_resize_to_submit_us: Vec<u64>,
    output_resize_to_submit_us: Vec<u64>,
    dropped_samples: u64,
}

impl BenchmarkMetrics {
    pub fn new() -> Self {
        Self {
            started_at: None,
            commits: 0,
            redraw_events: 0,
            submit_success: 0,
            pending_commits: HashMap::new(),
            pending_client_resizes: HashMap::new(),
            pending_output_resizes: Vec::new(),
            last_output_size: None,
            commit_to_submit_us: Vec::new(),
            client_resize_to_submit_us: Vec::new(),
            output_resize_to_submit_us: Vec::new(),
            dropped_samples: 0,
        }
    }

    pub fn begin_measurement(&mut self, at: Instant) {
        self.started_at = Some(at);
        self.commits = 0;
        self.redraw_events = 0;
        self.submit_success = 0;
        self.pending_commits.clear();
        self.pending_client_resizes.clear();
        self.pending_output_resizes.clear();
        self.last_output_size = None;
        self.commit_to_submit_us.clear();
        self.client_resize_to_submit_us.clear();
        self.output_resize_to_submit_us.clear();
        self.dropped_samples = 0;
    }

    fn measuring(&self) -> bool {
        self.started_at.is_some()
    }

    pub fn record_commit(&mut self, window_id: Option<WindowId>, surface: &WlSurface, at: Instant) {
        if !self.measuring() {
            return;
        }
        self.commits += 1;
        if let Some(window_id) = window_id {
            push_pending(
                &mut self.pending_commits,
                window_id,
                surface,
                at,
                &mut self.dropped_samples,
            );
        }
    }

    pub fn record_client_resize(&mut self, window_id: WindowId, surface: &WlSurface, at: Instant) {
        if self.measuring() {
            push_pending(
                &mut self.pending_client_resizes,
                window_id,
                surface,
                at,
                &mut self.dropped_samples,
            );
        }
    }

    pub fn record_output_resize(&mut self, size: (i32, i32), at: Instant) {
        if !self.measuring() {
            return;
        }
        if self.last_output_size.is_some() && self.last_output_size != Some(size) {
            push_pending_timestamp(
                &mut self.pending_output_resizes,
                at,
                &mut self.dropped_samples,
            );
        }
        self.last_output_size = Some(size);
    }

    pub fn record_redraw(&mut self) {
        if self.measuring() {
            self.redraw_events += 1;
        }
    }

    pub fn observe_output_size(&mut self, size: (i32, i32)) {
        if self.measuring() {
            self.last_output_size = Some(size);
        }
    }

    pub fn record_submission(&mut self, at: Instant, render_states: &RenderElementStates) {
        if !self.measuring() {
            return;
        }
        self.submit_success += 1;
        record_surface_latency(
            &mut self.pending_commits,
            &mut self.commit_to_submit_us,
            at,
            render_states,
            &mut self.dropped_samples,
        );
        record_surface_latency(
            &mut self.pending_client_resizes,
            &mut self.client_resize_to_submit_us,
            at,
            render_states,
            &mut self.dropped_samples,
        );
        record_timestamp_latency(
            &mut self.pending_output_resizes,
            &mut self.output_resize_to_submit_us,
            at,
            &mut self.dropped_samples,
        );
    }

    pub fn report(&mut self, finished_at: Instant) -> String {
        let elapsed_ms = self
            .started_at
            .map(|started_at| {
                finished_at
                    .saturating_duration_since(started_at)
                    .as_millis()
            })
            .unwrap_or_default();
        format!(
            "NAGI_BENCHMARK duration_ms={elapsed_ms} commits={} redraw_events={} submit_success={} pending_commits={} pending_client_resizes={} pending_output_resizes={} dropped_samples={}\n{}\n{}\n{}",
            self.commits,
            self.redraw_events,
            self.submit_success,
            pending_count(&self.pending_commits),
            pending_count(&self.pending_client_resizes),
            self.pending_output_resizes.len(),
            self.dropped_samples,
            latency_report(
                "mapped_surface_commit_to_next_submit_us",
                &mut self.commit_to_submit_us
            ),
            latency_report(
                "client_resize_to_submit_us",
                &mut self.client_resize_to_submit_us,
            ),
            latency_report(
                "output_resize_to_submit_us",
                &mut self.output_resize_to_submit_us,
            ),
        )
    }
}

fn push_pending(
    pending: &mut HashMap<WindowId, PendingSurface>,
    window_id: WindowId,
    surface: &WlSurface,
    at: Instant,
    dropped_samples: &mut u64,
) {
    let entry = pending
        .entry(window_id)
        .or_insert_with(|| (surface.clone(), Vec::new()));
    push_pending_timestamp(&mut entry.1, at, dropped_samples);
}

fn push_pending_timestamp(pending: &mut Vec<Instant>, at: Instant, dropped_samples: &mut u64) {
    if pending.len() >= MAX_PENDING_SAMPLES {
        *dropped_samples += 1;
    } else {
        pending.push(at);
    }
}

fn record_surface_latency(
    pending: &mut HashMap<WindowId, PendingSurface>,
    samples: &mut Vec<u64>,
    at: Instant,
    render_states: &RenderElementStates,
    dropped_samples: &mut u64,
) {
    pending.retain(|_, (surface, timestamps)| {
        if render_states.element_was_presented(&*surface) {
            record_timestamps(timestamps, samples, at, dropped_samples);
        }
        !timestamps.is_empty()
    });
}

fn record_timestamp_latency(
    pending: &mut Vec<Instant>,
    samples: &mut Vec<u64>,
    at: Instant,
    dropped_samples: &mut u64,
) {
    record_timestamps(pending, samples, at, dropped_samples);
}

fn record_timestamps(
    pending: &mut Vec<Instant>,
    samples: &mut Vec<u64>,
    at: Instant,
    dropped_samples: &mut u64,
) {
    for started_at in pending.drain(..) {
        if samples.len() >= MAX_LATENCY_SAMPLES {
            *dropped_samples += 1;
        } else {
            let micros = at.saturating_duration_since(started_at).as_micros();
            samples.push(micros.min(u128::from(u64::MAX)) as u64);
        }
    }
}

fn pending_count(pending: &HashMap<WindowId, PendingSurface>) -> usize {
    pending
        .values()
        .map(|(_, timestamps)| timestamps.len())
        .sum()
}

fn latency_report(name: &str, samples: &mut [u64]) -> String {
    if samples.is_empty() {
        return format!("NAGI_BENCHMARK {name} count=0");
    }
    samples.sort_unstable();
    format!(
        "NAGI_BENCHMARK {name} count={} min={} p50={} p95={} p99={} max={}",
        samples.len(),
        samples[0],
        percentile(samples, 50),
        percentile(samples, 95),
        percentile(samples, 99),
        samples[samples.len() - 1],
    )
}

fn percentile(samples: &[u64], percent: usize) -> u64 {
    let rank = samples.len().saturating_mul(percent).div_ceil(100).max(1);
    samples[rank - 1]
}

#[cfg(test)]
mod tests {
    use super::{BenchmarkMetrics, percentile};
    use std::time::{Duration, Instant};

    #[test]
    fn percentile_uses_nearest_rank() {
        let samples = [10, 20, 30, 40];
        assert_eq!(percentile(&samples, 50), 20);
        assert_eq!(percentile(&samples, 95), 40);
        assert_eq!(percentile(&samples, 99), 40);
    }

    #[test]
    fn warmup_events_are_not_recorded() {
        let mut metrics = BenchmarkMetrics::new();
        metrics.record_redraw();
        metrics.begin_measurement(Instant::now());
        metrics.record_redraw();
        let report = metrics.report(Instant::now() + Duration::from_millis(1));
        assert!(report.contains("redraw_events=1"));
    }
}
