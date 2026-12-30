use super::{Timing, Workload, control, metrics::BenchmarkMetrics};
use crate::{Result, state::Nagi};
use serde_json::{Value, json};
use smithay::reexports::{
    calloop::{
        EventLoop, Interest, Mode, PostAction,
        generic::Generic,
        timer::{TimeoutAction, Timer},
    },
    rustix::process::{Pid, PidfdFlags, pidfd_open},
};
use std::{
    cell::{Cell, RefCell},
    ffi::OsString,
    process::{Child, Command},
    rc::Rc,
    time::Instant,
};

// Detach the counters at the phase boundary. Stopping calloop still allows
// other ready sources and finish_dispatch to run before returning.
#[derive(Default)]
pub(super) struct Measurement {
    finished: Cell<Option<Finished>>,
}

struct Finished {
    metrics: BenchmarkMetrics,
    at: Instant,
}

impl Measurement {
    pub(super) fn begin(&self, state: &mut Nagi) {
        state.benchmark = Some(BenchmarkMetrics::new());
    }

    pub(super) fn finish(&self, state: &mut Nagi) {
        let at = Instant::now();
        let metrics = state.benchmark.take().expect("active measurement");
        self.finished.set(Some(Finished { metrics, at }));
    }

    fn report(&self) -> Result<Value> {
        let mut finished = self.finished.take().ok_or("benchmark interrupted")?;
        Ok(finished.metrics.report(finished.at))
    }
}

pub(super) fn measure(workload: Workload, timing: Timing, result: &mut Value) -> Result<()> {
    let (mut events, mut state, config) = crate::init()?;
    crate::backend::init(&mut events, &mut state, true, config.backend)?;
    if let Some(error) = state.failure.take() {
        return Err(error);
    }
    let measurement = Rc::new(Measurement::default());
    match workload {
        Workload::Builtin(builtin) => {
            result["client"] = control::run(
                &mut events,
                &mut state,
                builtin,
                timing,
                measurement.clone(),
            )?;
        }
        Workload::Idle => timed(&mut events, &mut state, timing, measurement.clone(), None)?,
        Workload::External(command) => {
            let child = Rc::new(RefCell::new(launch(&state, &command)?));
            let outcome = timed(
                &mut events,
                &mut state,
                timing,
                measurement.clone(),
                Some(child.clone()),
            );
            let stopped = crate::stop(&mut child.borrow_mut());
            outcome?;
            stopped?;
        }
    }
    result["server"] = measurement.report()?;
    if let Some(size) = state.scene.physical_size() {
        result["output_px"] = json!([size.w, size.h]);
    }
    Ok(())
}

fn launch(state: &Nagi, command: &[OsString]) -> Result<Child> {
    let mut process = Command::new(&command[0]);
    // Only benchmark reports belong on stdout, even when the program logs.
    process.args(&command[1..]).stdout(std::io::stderr());
    Ok(crate::session_env(&mut process, state).spawn()?)
}

pub(super) fn dispatch(events: &mut EventLoop<Nagi>, state: &mut Nagi) -> Result<()> {
    events.run(None, state, |state| {
        if let Some(metrics) = &mut state.benchmark {
            metrics.record_dispatch();
        }
        crate::finish_dispatch(state);
    })?;
    if let Some(error) = state.failure.take() {
        return Err(error);
    }
    Ok(())
}

fn ensure_running(child: &mut Child) -> Result<()> {
    if let Some(status) = child.try_wait()? {
        return Err(format!("external benchmark command exited early with {status}").into());
    }
    Ok(())
}

fn timed(
    events: &mut EventLoop<Nagi>,
    state: &mut Nagi,
    timing: Timing,
    measurement: Rc<Measurement>,
    child: Option<Rc<RefCell<Child>>>,
) -> Result<()> {
    if let Some(process) = child.clone() {
        let fd = pidfd_open(Pid::from_child(&process.borrow()), PidfdFlags::empty())?;
        events.handle().insert_source(
            Generic::new(fd, Interest::READ, Mode::Level),
            move |_, _, state| {
                if let Err(error) = ensure_running(&mut process.borrow_mut()) {
                    state.fail(error);
                }
                Ok(PostAction::Remove)
            },
        )?;
    }
    let mut warming = !timing.warmup.is_zero();
    let delay = if warming {
        timing.warmup
    } else {
        measurement.begin(state);
        timing.duration
    };
    events
        .handle()
        .insert_source(Timer::from_duration(delay), move |_, _, state| {
            // A pidfd can be ready in this same poll, before or after the timer.
            if let Some(child) = &child
                && let Err(error) = ensure_running(&mut child.borrow_mut())
            {
                state.fail(error);
                return TimeoutAction::Drop;
            }
            if warming {
                warming = false;
                measurement.begin(state);
                TimeoutAction::ToDuration(timing.duration)
            } else {
                measurement.finish(state);
                state.loop_signal.stop();
                TimeoutAction::Drop
            }
        })?;
    dispatch(events, state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use smithay::reexports::wayland_server::Display;

    #[test]
    fn only_measured_dispatches_and_commits_reach_the_report() {
        let display = Display::<Nagi>::new().unwrap();
        let events = EventLoop::try_new().unwrap();
        let mut state = Nagi::with_display(
            &events,
            display.handle(),
            Default::default(),
            &mut Config::default(),
        )
        .unwrap();
        let sample = Measurement::default();
        let event = |state: &mut Nagi| {
            if let Some(metrics) = &mut state.benchmark {
                metrics.record_dispatch();
                metrics.record_commit();
                metrics.record_callback_only_commit();
            }
        };
        event(&mut state);
        sample.begin(&mut state);
        event(&mut state);
        sample.finish(&mut state);
        event(&mut state);
        let report = sample.report().unwrap();
        assert_eq!(report["dispatches"], 1);
        assert_eq!(report["commits"], 1);
        assert_eq!(report["callback_only_commits"], 1);
    }

    #[test]
    fn deadline_rejects_an_already_exited_command_even_if_successful() {
        for program in ["true", "false"] {
            let mut child = Command::new(program).spawn().unwrap();
            let status = child.wait().unwrap();
            let error = ensure_running(&mut child).unwrap_err();
            assert!(error.to_string().contains(&status.to_string()));
        }
    }
}
