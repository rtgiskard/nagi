use std::time::Instant;

pub struct BenchmarkMetrics {
    started_at: Instant,
    commits: u64,
    redraw_events: u64,
    gpu_submissions: u64,
    pending_commits: Vec<Instant>,
    pending_client_resizes: Vec<Instant>,
    pending_output_resizes: Vec<Instant>,
    last_output_size: Option<(i32, i32)>,
    commit_to_render_us: Vec<u128>,
    client_resize_to_render_us: Vec<u128>,
    output_resize_to_render_us: Vec<u128>,
}

impl BenchmarkMetrics {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            commits: 0,
            redraw_events: 0,
            gpu_submissions: 0,
            pending_commits: Vec::new(),
            pending_client_resizes: Vec::new(),
            pending_output_resizes: Vec::new(),
            last_output_size: None,
            commit_to_render_us: Vec::new(),
            client_resize_to_render_us: Vec::new(),
            output_resize_to_render_us: Vec::new(),
        }
    }

    pub fn record_commit(&mut self, at: Instant) {
        self.commits += 1;
        self.pending_commits.push(at);
    }

    pub fn record_client_resize(&mut self, at: Instant) {
        self.pending_client_resizes.push(at);
    }

    pub fn record_output_resize(&mut self, size: (i32, i32), at: Instant) {
        if self.gpu_submissions >= 2 && self.last_output_size != Some(size) {
            self.pending_output_resizes.push(at);
        }
        self.last_output_size = Some(size);
    }

    pub fn record_redraw(&mut self) {
        self.redraw_events += 1;
    }

    pub fn observe_output_size(&mut self, size: (i32, i32)) {
        self.last_output_size = Some(size);
    }

    pub fn record_submission(&mut self, at: Instant) {
        self.gpu_submissions += 1;
        record_latency(&mut self.pending_commits, &mut self.commit_to_render_us, at);
        record_latency(
            &mut self.pending_client_resizes,
            &mut self.client_resize_to_render_us,
            at,
        );
        record_latency(
            &mut self.pending_output_resizes,
            &mut self.output_resize_to_render_us,
            at,
        );
    }

    pub fn report(&mut self, finished_at: Instant) -> String {
        let elapsed_ms = finished_at
            .saturating_duration_since(self.started_at)
            .as_millis();
        format!(
            "NAGI_BENCHMARK duration_ms={elapsed_ms} commits={} redraw_events={} gpu_submissions={} pending_commits={} pending_client_resizes={} pending_output_resizes={}\n{}\n{}\n{}",
            self.commits,
            self.redraw_events,
            self.gpu_submissions,
            self.pending_commits.len(),
            self.pending_client_resizes.len(),
            self.pending_output_resizes.len(),
            latency_report("commit_to_render_us", &mut self.commit_to_render_us),
            latency_report(
                "client_resize_to_render_us",
                &mut self.client_resize_to_render_us,
            ),
            latency_report(
                "output_resize_to_render_us",
                &mut self.output_resize_to_render_us,
            ),
        )
    }
}

fn record_latency(pending: &mut Vec<Instant>, samples: &mut Vec<u128>, at: Instant) {
    samples.extend(
        pending
            .drain(..)
            .map(|started_at| at.saturating_duration_since(started_at).as_micros()),
    );
}

fn latency_report(name: &str, samples: &mut [u128]) -> String {
    if samples.is_empty() {
        return format!("NAGI_BENCHMARK {name} count=0");
    }
    samples.sort_unstable();
    let percentile = |percent: usize| {
        let index = ((samples.len() - 1) * percent).div_ceil(100);
        samples[index]
    };
    format!(
        "NAGI_BENCHMARK {name} count={} min={} p50={} p95={} p99={} max={}",
        samples.len(),
        samples[0],
        percentile(50),
        percentile(95),
        percentile(99),
        samples[samples.len() - 1],
    )
}
