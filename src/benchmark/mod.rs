pub mod client;
pub mod metrics;

use crate::{Result, state::Nagi};
use smithay::reexports::calloop::{
    EventLoop, Interest, Mode as Trigger, PostAction,
    generic::Generic,
    timer::{TimeoutAction, Timer},
};
use std::{
    cell::Cell,
    env,
    ffi::OsString,
    fs::File,
    io::{Read, Write},
    os::fd::OwnedFd,
    process::{Command, Stdio},
    rc::Rc,
    time::{Duration, Instant},
};

pub const HELP: &str = "Usage: nagi benchmark resize [--warmup TIME] [--duration TIME]
       nagi benchmark [--warmup TIME] [--duration TIME] [-- COMMAND ...]
       nagi benchmark client

TIME is an integer with ms or s suffix. Default: 0s warmup, 5s measurement.
For resize, duration is a timeout. Client connects to the current Wayland display.";

pub enum Mode {
    Help,
    Client,
    Measure(Settings),
}
pub struct Settings {
    warmup: Duration,
    duration: Duration,
    workload: Workload,
}

enum Workload {
    Idle,
    Resize,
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
            Some("client") if first && args.next().is_none() => return Ok(Mode::Client),
            Some("resize") if first => settings.workload = Workload::Resize,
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
            _ => return Err("invalid benchmark arguments; try 'nagi benchmark --help'"),
        }
        first = false;
    }
    Ok(Mode::Measure(settings))
}

#[derive(Clone, Copy)]
enum End {
    Interrupted,
    Timeout,
    ClientExited,
}

fn timed_run(
    events: &mut EventLoop<Nagi>,
    state: &mut Nagi,
    duration: Duration,
    output: Option<File>,
) -> Result<End> {
    let reason = Rc::new(Cell::new(End::Interrupted));
    if let Some(output) = output {
        // Only the built-in client writes this pipe. EOF wakes the loop without polling.
        let ended = reason.clone();
        events.handle().insert_source(
            Generic::new(output, Interest::READ, Trigger::Level),
            move |_, pipe, state| {
                let mut bytes = [0; 1024];
                let n = (&**pipe).read(&mut bytes)?;
                if n == 0 {
                    ended.set(End::ClientExited);
                    state.loop_signal.stop();
                    return Ok(PostAction::Remove);
                }
                std::io::stdout().write_all(&bytes[..n])?;
                Ok(PostAction::Continue)
            },
        )?;
    }
    let expired = reason.clone();
    events
        .handle()
        .insert_source(Timer::from_duration(duration), move |_, _, state| {
            expired.set(End::Timeout);
            state.loop_signal.stop();
            TimeoutAction::Drop
        })?;
    events.run(None, state, |_| {})?;
    Ok(reason.get())
}

pub fn measure(events: &mut EventLoop<Nagi>, state: &mut Nagi, settings: Settings) -> Result<()> {
    let resize = matches!(settings.workload, Workload::Resize);
    let mut child = match settings.workload {
        Workload::External(program, args) => {
            Some(crate::spawn(Command::new(program).args(args), state)?)
        }
        _ => None,
    };
    let result = run_workload(
        events,
        state,
        &mut child,
        settings.warmup,
        settings.duration,
        resize,
    );
    if let Some(child) = child.as_mut() {
        crate::stop(child)?;
    }
    result
}

fn run_workload(
    events: &mut EventLoop<Nagi>,
    state: &mut Nagi,
    child: &mut Option<std::process::Child>,
    warmup: Duration,
    duration: Duration,
    resize: bool,
) -> Result<()> {
    if !warmup.is_zero() && !matches!(timed_run(events, state, warmup, None)?, End::Timeout) {
        return Err("benchmark interrupted during warmup".into());
    }
    let mut metrics = metrics::BenchmarkMetrics::new();
    metrics.begin_measurement(Instant::now());
    state.benchmark = Some(metrics);
    let output = if resize {
        let process = crate::spawn(
            Command::new(env::current_exe()?)
                .args(["benchmark", "client"])
                .stdout(Stdio::piped()),
            state,
        )?;
        let pipe = child
            .insert(process)
            .stdout
            .take()
            .expect("piped client output");
        Some(File::from(OwnedFd::from(pipe)))
    } else {
        None
    };
    let end = timed_run(events, state, duration, output)?;
    if let Some(metrics) = state.benchmark.as_mut() {
        eprintln!("{}", metrics.report(Instant::now()));
    }
    match end {
        End::Interrupted => return Err("benchmark interrupted".into()),
        End::Timeout if resize => return Err("resize benchmark timed out".into()),
        End::Timeout => {}
        End::ClientExited => {
            let status = child.as_mut().expect("resize client").wait()?;
            if !status.success() {
                return Err(format!("resize client exited with {status}").into());
            }
        }
    }
    Ok(())
}
