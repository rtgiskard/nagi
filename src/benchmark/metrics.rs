use std::{
    collections::{HashMap, hash_map::Entry},
    time::Instant,
};

use smithay::{
    backend::renderer::element::RenderElementStates,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
};

use crate::window::WindowId;

const MAX_PENDING_SAMPLES: usize = 100_000;
const MAX_LATENCY_SAMPLES: usize = 100_000;

struct PendingWindow {
    surface: WlSurface,
    commits: Vec<Instant>,
    resizes: Vec<Instant>,
}

impl PendingWindow {
    fn len(&self) -> usize {
        self.commits.len() + self.resizes.len()
    }
}

pub struct BenchmarkMetrics {
    started_at: Instant,
    commits: u64,
    redraw_events: u64,
    submit_success: u64,
    pending_windows: HashMap<WindowId, PendingWindow>,
    pending_count: usize,
    pending_output_resizes: Vec<Instant>,
    commit_to_submit_us: Vec<u64>,
    client_resize_to_submit_us: Vec<u64>,
    output_resize_to_submit_us: Vec<u64>,
    dropped_samples: u64,
}

impl BenchmarkMetrics {
    pub fn new(started_at: Instant) -> Self {
        Self {
            started_at,
            commits: 0,
            redraw_events: 0,
            submit_success: 0,
            pending_windows: HashMap::new(),
            pending_count: 0,
            pending_output_resizes: Vec::new(),
            commit_to_submit_us: Vec::new(),
            client_resize_to_submit_us: Vec::new(),
            output_resize_to_submit_us: Vec::new(),
            dropped_samples: 0,
        }
    }

    fn reserve_sample(&mut self) -> bool {
        if self.pending_count >= MAX_PENDING_SAMPLES {
            self.dropped_samples += 1;
            return false;
        }
        self.pending_count += 1;
        true
    }

    fn pending_window(&mut self, id: WindowId, surface: &WlSurface) -> Option<&mut PendingWindow> {
        if !self.reserve_sample() {
            return None;
        }
        Some(
            self.pending_windows
                .entry(id)
                .or_insert_with(|| PendingWindow {
                    surface: surface.clone(),
                    commits: Vec::new(),
                    resizes: Vec::new(),
                }),
        )
    }

    pub fn remove_window(&mut self, id: WindowId) {
        if let Some(window) = self.pending_windows.remove(&id) {
            self.pending_count -= window.len();
            self.dropped_samples += window.len() as u64;
        }
    }

    pub fn record_commit(&mut self, window_id: Option<WindowId>, surface: &WlSurface, at: Instant) {
        self.commits += 1;
        if let Some(id) = window_id
            && let Some(window) = self.pending_window(id, surface)
        {
            window.commits.push(at);
        }
    }

    pub fn record_client_resize(&mut self, window_id: WindowId, surface: &WlSurface, at: Instant) {
        if let Some(window) = self.pending_window(window_id, surface) {
            window.resizes.push(at);
        }
    }

    pub fn record_output_resize(&mut self, at: Instant) {
        if self.reserve_sample() {
            self.pending_output_resizes.push(at);
        }
    }

    pub fn record_redraw(&mut self) {
        self.redraw_events += 1;
    }

    pub fn record_submission(
        &mut self,
        at: Instant,
        render_states: &RenderElementStates,
        visible: impl IntoIterator<Item = WindowId>,
    ) {
        self.submit_success += 1;
        for id in visible {
            if self.pending_windows.is_empty() {
                break;
            }
            let Entry::Occupied(entry) = self.pending_windows.entry(id) else {
                continue;
            };
            if !render_states.element_was_presented(&entry.get().surface) {
                continue;
            }
            let mut window = entry.remove();
            self.pending_count -= window.len();
            record_timestamps(
                &mut window.commits,
                &mut self.commit_to_submit_us,
                at,
                &mut self.dropped_samples,
            );
            record_timestamps(
                &mut window.resizes,
                &mut self.client_resize_to_submit_us,
                at,
                &mut self.dropped_samples,
            );
        }
        self.pending_count -= self.pending_output_resizes.len();
        record_timestamps(
            &mut self.pending_output_resizes,
            &mut self.output_resize_to_submit_us,
            at,
            &mut self.dropped_samples,
        );
    }

    pub fn report(&mut self, finished_at: Instant) -> String {
        let elapsed_ms = finished_at
            .saturating_duration_since(self.started_at)
            .as_millis();
        let commits: usize = self.pending_windows.values().map(|w| w.commits.len()).sum();
        let resizes = self.pending_count - commits - self.pending_output_resizes.len();
        format!(
            "NAGI_BENCHMARK duration_ms={elapsed_ms} commits={} redraw_events={} submit_success={} pending_commits={} pending_client_resizes={} pending_output_resizes={} dropped_samples={}\n{}\n{}\n{}",
            self.commits,
            self.redraw_events,
            self.submit_success,
            commits,
            resizes,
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
    use super::*;
    use smithay::{
        backend::renderer::element::{RenderElementPresentationState, RenderElementState},
        reexports::wayland_server::{Display, Resource, backend::ObjectId},
    };
    use std::time::{Duration, Instant};

    #[test]
    fn percentile_uses_nearest_rank() {
        let samples = [10, 20, 30, 40];
        assert_eq!(percentile(&samples, 50), 20);
        assert_eq!(percentile(&samples, 95), 40);
        assert_eq!(percentile(&samples, 99), 40);
    }

    #[test]
    fn first_output_resize_before_any_measured_submission_is_counted_once() {
        let at = Instant::now();
        let mut metrics = BenchmarkMetrics::new(at);
        metrics.record_output_resize(at);
        metrics.record_output_resize(at + Duration::from_micros(10));
        metrics.record_submission(at + Duration::from_micros(30), &Default::default(), []);
        metrics.record_submission(at + Duration::from_micros(50), &Default::default(), []);
        assert_eq!(metrics.output_resize_to_submit_us, [30, 20]);
        assert_eq!(metrics.pending_count, 0);
    }

    #[test]
    fn offscreen_and_skipped_commits_wait_for_actual_presentation() {
        let display = Display::<()>::new().unwrap();
        let surface = WlSurface::from_id(&display.handle(), ObjectId::null()).unwrap();
        let id = WindowId::from_raw(1);
        let at = Instant::now();
        let mut metrics = BenchmarkMetrics::new(at);
        metrics.record_commit(Some(id), &surface, at);
        metrics.record_client_resize(id, &surface, at);
        metrics.record_submission(at, &Default::default(), []);
        let mut states = RenderElementStates::default();
        states.states.insert(
            (&surface).into(),
            RenderElementState {
                needs_capture: false,
                visible_area: 0,
                presentation_state: RenderElementPresentationState::Skipped,
            },
        );
        metrics.record_submission(at, &states, [id]);
        metrics.record_commit(Some(id), &surface, at + Duration::from_micros(5));
        states.states.insert(
            (&surface).into(),
            RenderElementState {
                needs_capture: false,
                visible_area: 1,
                presentation_state: RenderElementPresentationState::Rendering { reason: None },
            },
        );
        metrics.record_submission(at + Duration::from_micros(20), &states, [id]);
        assert_eq!(metrics.commit_to_submit_us, [20, 15]);
        assert_eq!(metrics.client_resize_to_submit_us, [20]);
        assert_eq!(metrics.pending_count, 0);
    }

    #[test]
    fn pending_limit_is_shared_and_window_removal_releases_only_its_samples() {
        let display = Display::<()>::new().unwrap();
        let surface = WlSurface::from_id(&display.handle(), ObjectId::null()).unwrap();
        let first = WindowId::from_raw(1);
        let second = WindowId::from_raw(2);
        let at = Instant::now();
        let mut metrics = BenchmarkMetrics::new(at);
        metrics.record_commit(Some(first), &surface, at);
        metrics.record_client_resize(first, &surface, at);
        metrics.record_commit(Some(second), &surface, at);
        for _ in 0..MAX_PENDING_SAMPLES - 3 {
            metrics.record_output_resize(at);
        }
        metrics.record_client_resize(second, &surface, at);
        metrics.record_output_resize(at);
        assert_eq!(metrics.dropped_samples, 2);
        metrics.remove_window(first);
        metrics.remove_window(first);
        metrics.record_client_resize(second, &surface, at);
        metrics.record_output_resize(at);
        assert_eq!(metrics.pending_count, MAX_PENDING_SAMPLES);
        metrics.record_submission(at, &Default::default(), [second]);
        let report = metrics.report(at);
        assert!(report.contains(
            "pending_commits=1 pending_client_resizes=1 pending_output_resizes=0 dropped_samples=4"
        ));
        assert_eq!(metrics.pending_count, 2);
        metrics.remove_window(second);
        assert_eq!(metrics.pending_count, 0);
    }
}
