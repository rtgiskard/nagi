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

pub const HELP: &str = "Usage: nagi benchmark {resize|callbacks} [--warmup TIME] [--duration TIME]
       nagi benchmark [--warmup TIME] [--duration TIME] [-- COMMAND ...]
       nagi benchmark client [resize|callbacks]

TIME is an integer with ms or s suffix. Default: 0s warmup, 5s measurement.
For resize and callbacks, duration is a timeout. Client connects to the current Wayland display.";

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
}

impl Builtin {
    fn parse(name: &std::ffi::OsStr) -> Option<Self> {
        [Self::Resize, Self::Callbacks]
            .into_iter()
            .find(|kind| name == kind.name())
    }

    fn name(self) -> &'static str {
        match self {
            Self::Resize => "resize",
            Self::Callbacks => "callbacks",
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
                    Some(name) => {
                        Builtin::parse(&name).ok_or("unknown benchmark client workload")?
                    }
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
            _ if first => {
                settings.workload =
                    Workload::Builtin(Builtin::parse(&arg).ok_or("unknown benchmark workload")?)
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
    events.run(None, state, crate::finish_dispatch)?;
    Ok(reason.get())
}

pub fn measure(events: &mut EventLoop<Nagi>, state: &mut Nagi, settings: Settings) -> Result<()> {
    let (mut child, builtin) = match settings.workload {
        Workload::External(program, args) => (
            Some(crate::spawn(Command::new(program).args(args), state)?),
            None,
        ),
        Workload::Builtin(workload) => (None, Some(workload)),
        Workload::Idle => (None, None),
    };
    let result = run_workload(
        events,
        state,
        &mut child,
        settings.warmup,
        settings.duration,
        builtin,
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
    builtin: Option<Builtin>,
) -> Result<()> {
    if !warmup.is_zero() && !matches!(timed_run(events, state, warmup, None)?, End::Timeout) {
        return Err("benchmark interrupted during warmup".into());
    }
    state.scene.windows.begin_measurement();
    state.benchmark = Some(metrics::BenchmarkMetrics::new(Instant::now()));
    let output = if let Some(workload) = builtin {
        let process = crate::spawn(
            Command::new(env::current_exe()?)
                .args(["benchmark", "client", workload.name()])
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
    if let Some(mut metrics) = state.benchmark.take() {
        eprintln!("{}", metrics.report(Instant::now()));
    }
    match end {
        End::Interrupted => return Err("benchmark interrupted".into()),
        End::Timeout => {
            if let Some(workload) = builtin {
                return Err(format!("{} benchmark timed out", workload.name()).into());
            }
        }
        End::ClientExited => {
            let status = child.as_mut().expect("built-in client").wait()?;
            if !status.success() {
                return Err(format!("benchmark client exited with {status}").into());
            }
        }
    }
    Ok(())
}
