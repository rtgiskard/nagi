use super::nagi_diagnostics_v1::{Failure, NagiDiagnosticsV1, Request};
use crate::{cli::MAX_MILLIS, state::Nagi};
use smithay::reexports::calloop::RegistrationToken;
use std::time::Duration;
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, backend::ClientId};

pub(super) struct Measurement {
    owner: NagiDiagnosticsV1,
    cookie: u32,
    timer: RegistrationToken,
}

impl Measurement {
    fn stop(&self, state: &mut Nagi) {
        state.events.remove(self.timer);
        state.cancel_stats();
    }
}

pub(super) fn cancel(state: &mut Nagi, resource: Option<&NagiDiagnosticsV1>) {
    let pending = &mut state.nagi_shell.measurement;
    if let Some(measurement) = pending.take_if(|m| Some(&m.owner) == resource) {
        measurement.stop(state);
    }
}

pub(super) fn cancel_pending(state: &mut Nagi) {
    if let Some(measurement) = state.nagi_shell.measurement.take() {
        measurement.stop(state);
        measurement
            .owner
            .failed(measurement.cookie, Failure::Unavailable);
    }
}

fn interval(warmup_ms: u32, duration_ms: u32) -> Result<(Duration, Duration), Failure> {
    let warmup = u64::from(warmup_ms);
    let duration = u64::from(duration_ms);
    if warmup > MAX_MILLIS || !(1..=MAX_MILLIS).contains(&duration) {
        return Err(Failure::InvalidInterval);
    }
    Ok((
        Duration::from_millis(warmup),
        Duration::from_millis(duration),
    ))
}

impl Dispatch<NagiDiagnosticsV1, ()> for Nagi {
    fn request(
        state: &mut Self,
        _: &Client,
        resource: &NagiDiagnosticsV1,
        request: Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        match request {
            Request::Destroy => {
                cancel(state, Some(resource));
                for sub in &mut state.nagi_shell.subscriptions {
                    if sub.diagnostics.as_ref() == Some(resource) {
                        sub.diagnostics = None;
                        break;
                    }
                }
            }
            Request::QueryDrm { cookie } => state.publish_drm(resource, cookie, false),
            Request::QueryOutputs { cookie } => state.publish_drm(resource, cookie, true),
            Request::Stats {
                cookie,
                warmup_ms,
                duration_ms,
            } => {
                let (warmup, duration) = match interval(warmup_ms, duration_ms) {
                    Ok(interval) => interval,
                    Err(reason) => return resource.failed(cookie, reason),
                };
                if state.stats_pending() {
                    return resource.failed(cookie, Failure::Busy);
                }
                let timer = state.schedule_stats(warmup, duration, move |state| {
                    let measurement = state.nagi_shell.measurement.take().unwrap();
                    state.publish_stats(&measurement.owner, measurement.cookie);
                });
                match timer {
                    Ok(timer) => {
                        state.nagi_shell.measurement = Some(Measurement {
                            owner: resource.clone(),
                            cookie,
                            timer,
                        });
                    }
                    Err(_) => resource.failed(cookie, Failure::Scheduling),
                }
            }
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, resource: &NagiDiagnosticsV1, _: &()) {
        cancel(state, Some(resource));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_measurement_bounds_are_independent() {
        assert_eq!(
            interval(0, 1),
            Ok((Duration::ZERO, Duration::from_millis(1)))
        );
        assert_eq!(
            interval(60000, 60000),
            Ok((Duration::from_secs(60), Duration::from_secs(60)))
        );
        for (warm, duration) in [(0, 0), (60001, 1), (0, 60001), (u32::MAX, u32::MAX)] {
            assert_eq!(interval(warm, duration), Err(Failure::InvalidInterval));
        }
    }
}
