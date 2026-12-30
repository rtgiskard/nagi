use std::time::Duration;

use serde::Serialize;

pub(crate) fn percentile(samples: &[u64], percent: usize) -> u64 {
    let rank = samples.len().saturating_mul(percent).div_ceil(100).max(1);
    samples[rank - 1]
}

// Over a minute at 240 Hz, with room for retries. Never grow on the draw path.
const LIMIT: usize = 16_384;

pub(crate) struct Samples {
    micros: Vec<u64>,
    dropped: u64,
}

impl Default for Samples {
    fn default() -> Self {
        Self {
            micros: Vec::with_capacity(LIMIT),
            dropped: 0,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Summary {
    pub count: usize,
    pub dropped: u64,
    #[serde(flatten)]
    pub distribution: Option<Distribution>,
}

#[derive(Default, Serialize)]
pub(crate) struct Distribution {
    pub min: u64,
    pub p50: u64,
    pub p95: u64,
    pub p99: u64,
    pub max: u64,
}

impl Samples {
    pub(crate) fn count(&self) -> u64 {
        self.micros.len() as u64 + self.dropped
    }
    pub(crate) fn record(&mut self, elapsed: Duration) {
        if self.micros.len() == LIMIT {
            self.dropped += 1;
        } else {
            self.micros.push(elapsed.as_micros() as u64);
        }
    }

    pub(crate) fn report(&mut self) -> Summary {
        let samples = &mut self.micros;
        samples.sort_unstable();
        Summary {
            count: samples.len(),
            dropped: self.dropped,
            distribution: (!samples.is_empty()).then(|| Distribution {
                min: samples[0],
                p50: percentile(samples, 50),
                p95: percentile(samples, 95),
                p99: percentile(samples, 99),
                max: samples[samples.len() - 1],
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saturated_series_reports_omissions_without_replacing_older_samples() {
        let mut samples = Samples::default();
        for n in (1..=LIMIT).rev() {
            samples.record(Duration::from_micros(n as u64));
        }
        samples.record(Duration::ZERO);
        let report = serde_json::json!(samples.report());
        assert_eq!(report["min"], 1);
        assert_eq!(report["p50"], LIMIT / 2);
        assert_eq!(report["dropped"], 1);
    }
}
