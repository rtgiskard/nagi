pub mod client;
pub mod metrics;

use crate::{Result, state::Nagi};
use smithay::reexports::{
    calloop::{
        EventLoop, Interest, Mode as Trigger, PostAction,
        generic::Generic,
        timer::{TimeoutAction, Timer},
    },
    rustix::process::{Pid, PidfdFlags, pidfd_open},
};
use std::{
    cell::RefCell,
    env,
    ffi::OsString,
    fs::File,
    io::{Read, Write},
    os::fd::OwnedFd,
    process::{Child, Command, Stdio},
    rc::Rc,
    time::{Duration, Instant},
};

pub const HELP: &str =
    "Usage: nagi benchmark {resize|callbacks|windows COUNT} [--warmup TIME] [--duration TIME]
       nagi benchmark [--warmup TIME] [--duration TIME] [-- COMMAND ...]
       nagi benchmark client [resize|callbacks|windows COUNT]

TIME is an integer with ms or s suffix. Default: 0s warmup, 5s measurement.
For built-in workloads, duration is a timeout. COUNT is 1 to 256, including the active window.
External commands must stay running through warmup and measurement.
Client connects to the current Wayland display.";

pub enum Mode {
    Help,
    Client(Builtin),
    Measure(Settings),
}
pub struct Settings {
    warmup: Duration,
    duration: Duration,
    workload: Workload,
}

#[derive(Clone, Copy)]
pub enum Builtin {
    Resize,
    Callbacks,
    Windows(u16),
}

impl Builtin {
    fn parse(name: &std::ffi::OsStr, args: &mut env::ArgsOs) -> Result<Self, &'static str> {
        match name.to_str() {
            Some("resize") => Ok(Self::Resize),
            Some("callbacks") => Ok(Self::Callbacks),
            Some("windows") => args
                .next()
                .and_then(|arg| arg.to_str()?.parse().ok())
                .filter(|count| (1..=256).contains(count))
                .map(Self::Windows)
                .ok_or("windows requires a count from 1 to 256"),
            _ => Err("unknown benchmark workload"),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Resize => "resize",
            Self::Callbacks => "callbacks",
            Self::Windows(_) => "windows",
        }
    }
}

enum Workload {
    Idle,
    Builtin(Builtin),
    External(OsString, env::ArgsOs),
}
fn time(value: Option<OsString>) -> Option<Duration> {
    let value = value?;
    let s = value.to_str()?;
    let duration = if let Some(ms) = s.strip_suffix("ms") {
        Duration::from_millis(ms.parse().ok()?)
    } else {
        Duration::from_secs(s.strip_suffix('s')?.parse().ok()?)
    };
    Instant::now().checked_add(duration).map(|_| duration)
}

pub fn parse(mut args: env::ArgsOs) -> Result<Mode, &'static str> {
    let mut settings = Settings {
        warmup: Duration::ZERO,
        duration: Duration::from_secs(5),
        workload: Workload::Idle,
    };
    let mut first = true;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("-h" | "--help") => return Ok(Mode::Help),
            Some("client") if first => {
                let client = match args.next() {
                    None => Builtin::Resize,
                    Some(name) => Builtin::parse(&name, &mut args)?,
                };
                if args.next().is_some() {
                    return Err("unexpected benchmark client arguments");
                }
                return Ok(Mode::Client(client));
            }
            Some("--warmup") => {
                settings.warmup = time(args.next()).ok_or("invalid warmup; use e.g. 100ms")?
            }
            Some("--duration") => {
                settings.duration = time(args.next())
                    .filter(|t| !t.is_zero())
                    .ok_or("invalid duration; use e.g. 5s")?
            }
            Some("--") if matches!(settings.workload, Workload::Idle) => {
                settings.workload =
                    Workload::External(args.next().ok_or("missing benchmark command")?, args);
                break;
            }
            _ if first => settings.workload = Workload::Builtin(Builtin::parse(&arg, &mut args)?),
            _ => return Err("invalid benchmark arguments; try 'nagi benchmark --help'"),
        }
        first = false;
    }
    Ok(Mode::Measure(settings))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum End {
    Timeout,
    ClientExited,
}

struct Finished {
    reason: End,
    at: Instant,
    metrics: Option<metrics::BenchmarkMetrics>,
}

#[derive(Default)]
struct Run {
    child: Option<Child>,
    finished: Option<Finished>,
}

impl Run {
    // stop() only takes effect after the dispatch, including finish_dispatch.
    // Detach the counters at the first terminal event, not when run() returns.
    fn finish(&mut self, reason: End, metrics: &mut Option<metrics::BenchmarkMetrics>) {
        self.finished.get_or_insert_with(|| Finished {
            reason,
            at: Instant::now(),
            metrics: metrics.take(),
        });
    }

    fn timeout(
        &mut self,
        external: bool,
        metrics: &mut Option<metrics::BenchmarkMetrics>,
    ) -> std::io::Result<()> {
        if self.finished.is_none() {
            // The pidfd and timer may be ready in the same poll, in either order.
            let reason = if external && self.child.as_mut().unwrap().try_wait()?.is_some() {
                End::ClientExited
            } else {
                End::Timeout
            };
            self.finish(reason, metrics);
        }
        Ok(())
    }

    fn outcome(&mut self, external: bool, warmup: bool) -> Result<Finished> {
        let finished = self.finished.take().ok_or(if warmup {
            "benchmark interrupted during warmup"
        } else {
            "benchmark interrupted"
        })?;
        if finished.reason == End::ClientExited {
            let status = self.child.as_mut().expect("exited client").wait()?;
            if external {
                return Err(
                    format!("external benchmark command exited early with {status}").into(),
                );
            }
            if !status.success() {
                return Err(format!("benchmark client exited with {status}").into());
            }
        }
        Ok(finished)
    }
}

fn timed_run(
    events: &mut EventLoop<Nagi>,
    state: &mut Nagi,
    run: &Rc<RefCell<Run>>,
    duration: Duration,
    external: bool,
) -> Result<Finished> {
    let warmup = state.benchmark.is_none();
    let timer = run.clone();
    events
        .handle()
        .insert_source(Timer::from_duration(duration), move |_, _, state| {
            if let Err(error) = timer.borrow_mut().timeout(external, &mut state.benchmark) {
                state.fail(error.into());
            }
            state.loop_signal.stop();
            TimeoutAction::Drop
        })?;
    let result = events.run(None, state, crate::finish_dispatch);
    if let Some(error) = state.failure.take() {
        return Err(error);
    }
    result?;
    run.borrow_mut().outcome(external, warmup)
}

pub fn measure(events: &mut EventLoop<Nagi>, state: &mut Nagi, settings: Settings) -> Result<()> {
    if let Some(error) = state.failure.take() {
        return Err(error);
    }
    let run = Rc::new(RefCell::new(Run::default()));
    let result = run_workload(events, state, &run, settings);
    if let Some(child) = run.borrow_mut().child.as_mut() {
        let stopped = crate::stop(child);
        if result.is_ok() {
            stopped?;
        }
    }
    let finished = result?;
    if let Some(mut metrics) = finished.metrics {
        eprintln!("{}", metrics.report(finished.at));
    }
    Ok(())
}

fn run_workload(
    events: &mut EventLoop<Nagi>,
    state: &mut Nagi,
    run: &Rc<RefCell<Run>>,
    settings: Settings,
) -> Result<Finished> {
    let external = matches!(settings.workload, Workload::External(..));
    let builtin = match settings.workload {
        Workload::External(program, args) => {
            let child = crate::session_env(Command::new(program).args(args), state).spawn()?;
            let pid = Pid::from_child(&child);
            run.borrow_mut().child = Some(child);
            let fd = pidfd_open(pid, PidfdFlags::empty())?;
            let run = run.clone();
            events.handle().insert_source(
                Generic::new(fd, Interest::READ, Trigger::Level),
                move |_, _, state| {
                    run.borrow_mut()
                        .finish(End::ClientExited, &mut state.benchmark);
                    state.loop_signal.stop();
                    // A warmup timer may already have won this dispatch. Keep
                    // level readiness so the measurement still sees the exit.
                    Ok(PostAction::Continue)
                },
            )?;
            None
        }
        Workload::Builtin(workload) => Some(workload),
        Workload::Idle => None,
    };
    if !settings.warmup.is_zero() {
        timed_run(events, state, run, settings.warmup, external)?;
    }
    state.scene.windows.begin_measurement();
    state.benchmark = Some(metrics::BenchmarkMetrics::new(Instant::now()));
    if let Some(workload) = builtin {
        let mut command = Command::new(env::current_exe()?);
        command.args(["benchmark", "client", workload.name()]);
        if let Builtin::Windows(count) = workload {
            command.arg(count.to_string());
        }
        let mut process = crate::session_env(&mut command, state)
            .stdout(Stdio::piped())
            .spawn()?;
        let pipe = process.stdout.take().expect("piped client output");
        run.borrow_mut().child = Some(process);
        let output = File::from(OwnedFd::from(pipe));
        let run = run.clone();
        events.handle().insert_source(
            Generic::new(output, Interest::READ, Trigger::Level),
            move |_, pipe, state| {
                let mut bytes = [0; 1024];
                let n = (&**pipe).read(&mut bytes)?;
                if n == 0 {
                    run.borrow_mut()
                        .finish(End::ClientExited, &mut state.benchmark);
                    state.loop_signal.stop();
                    return Ok(PostAction::Remove);
                }
                std::io::stdout().write_all(&bytes[..n])?;
                Ok(PostAction::Continue)
            },
        )?;
    }
    let finished = timed_run(events, state, run, settings.duration, external)?;
    if finished.reason == End::Timeout
        && let Some(workload) = builtin
    {
        return Err(format!("{} benchmark timed out", workload.name()).into());
    }
    Ok(finished)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_terminal_event_freezes_reason_and_counters() {
        for first in [End::ClientExited, End::Timeout] {
            let mut run = Run::default();
            let mut metrics = Some(metrics::BenchmarkMetrics::new(Instant::now()));
            metrics.as_mut().unwrap().record_redraw();
            run.finish(first, &mut metrics);
            if let Some(metrics) = &mut metrics {
                metrics.record_redraw();
            }
            run.timeout(false, &mut metrics).unwrap();
            run.finish(End::ClientExited, &mut metrics);
            let finished = run.finished.unwrap();
            assert_eq!(finished.reason, first);
            assert!(
                finished
                    .metrics
                    .unwrap()
                    .report(finished.at)
                    .contains("redraw_events=1 ")
            );
        }
    }

    #[test]
    fn timeout_does_not_hide_external_exit_even_during_warmup() {
        for command in ["true", "false"] {
            let mut child = Command::new(command).spawn().unwrap();
            let status = child.wait().unwrap();
            let mut run = Run {
                child: Some(child),
                ..Run::default()
            };
            run.timeout(true, &mut None).unwrap();
            let Err(error) = run.outcome(true, true) else {
                panic!("early exit must fail");
            };
            assert!(error.to_string().contains(&status.to_string()));
        }
    }
}
