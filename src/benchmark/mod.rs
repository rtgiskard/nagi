mod client;
mod control;
pub(crate) mod metrics;
mod runner;

use crate::{Result, cli};
use control::Control;
use serde_json::json;
use std::{env, ffi::OsString, process::Command, time::Duration};

pub(crate) const HELP: &str = "Usage: nagi benchmark [client] WORKLOAD [OPTIONS]
       nagi benchmark [OPTIONS] -- COMMAND [ARGS...]

Workloads:
  idle           Observe the nested compositor without a client
  callbacks      Request frame callbacks without damage
  resize         Cycle through window sizes
  windows COUNT  Update one of 1..256 windows, keeping the rest static
  damage         Change a small patch instead of the whole buffer
  map            Create windows and wait for their first presentation
  scroll         Move focus through tiled columns

Options:
  --warmup TIME    Exercise the workload before sampling (default 1s)
  --duration TIME  Measure for this long, completing the last update (default 5s)
  --repeat N       Run N independent trials (default 1)
  --json           Print one JSON object per trial

TIME is an integer in ms or s, up to 60s. Duration must be positive.
Client runs only the workload on the current Wayland display (except idle and scroll).
External commands must stay running through warmup and measurement.";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Builtin {
    Resize,
    Callbacks,
    Windows(u16),
    Damage,
    Map,
    Scroll,
}

impl Builtin {
    fn name(self) -> &'static str {
        match self {
            Self::Resize => "resize",
            Self::Callbacks => "callbacks",
            Self::Windows(_) => "windows",
            Self::Damage => "damage",
            Self::Map => "map",
            Self::Scroll => "scroll",
        }
    }
}

enum Workload {
    Idle,
    Builtin(Builtin),
    External(Vec<OsString>),
}

enum Mode {
    Client(Builtin),
    Nested(Workload),
}

#[derive(Clone, Copy)]
struct Timing {
    warmup: Duration,
    duration: Duration,
}

impl Timing {
    fn timeout(self) -> Duration {
        self.warmup + self.duration + Duration::from_secs(10)
    }
}

pub(crate) struct Settings {
    mode: Mode,
    timing: Timing,
    repeat: u16,
    json: bool,
}

pub(crate) fn parse(
    args: impl Iterator<Item = OsString>,
) -> Result<Option<Settings>, &'static str> {
    let mut args = args.peekable();
    let client = args.next_if(|arg| arg == "client").is_some();
    let mut mode = match args.next_if(|s| !s.as_encoded_bytes().starts_with(b"-")) {
        Some(name) if name == "idle" && !client => Some(Mode::Nested(Workload::Idle)),
        Some(name) => {
            let builtin = match name.to_str() {
                Some("resize") => Builtin::Resize,
                Some("callbacks") => Builtin::Callbacks,
                Some("windows") => Builtin::Windows(
                    args.next()
                        .and_then(|s| s.to_str()?.parse().ok())
                        .filter(|n| (1..=256).contains(n))
                        .ok_or("windows requires a count from 1 to 256")?,
                ),
                Some("damage") => Builtin::Damage,
                Some("map") => Builtin::Map,
                Some("scroll") if !client => Builtin::Scroll,
                Some("idle" | "scroll") => {
                    return Err("this workload requires a nested compositor");
                }
                _ => return Err("unknown workload; try 'nagi benchmark --help'"),
            };
            Some(if client {
                Mode::Client(builtin)
            } else {
                Mode::Nested(Workload::Builtin(builtin))
            })
        }
        None => None,
    };
    let mut warmup = None;
    let mut duration = None;
    let mut repeat = None;
    let mut json = false;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("-h" | "--help") => return Ok(None),
            Some("--warmup") if warmup.is_none() => {
                warmup = Some(
                    args.next()
                        .and_then(|v| cli::millis(v.to_str()?))
                        .ok_or("invalid warmup; use e.g. 100ms, up to 60s")?,
                );
            }
            Some("--duration") if duration.is_none() => {
                duration = Some(
                    args.next()
                        .and_then(|v| cli::millis(v.to_str()?))
                        .filter(|&ms| ms > 0)
                        .ok_or("invalid duration; use 1ms to 60s")?,
                );
            }
            Some("--repeat") if repeat.is_none() => {
                repeat = Some(
                    args.next()
                        .and_then(|v| v.to_str()?.parse::<u16>().ok())
                        .filter(|&n| n > 0)
                        .ok_or("repeat must be between 1 and 65535")?,
                );
            }
            Some("--json") if !json => json = true,
            Some("--") if mode.is_none() && !client => {
                if args.peek().is_none() {
                    return Err("missing benchmark command");
                }
                mode = Some(Mode::Nested(Workload::External(args.collect())));
                break;
            }
            _ => return Err("invalid benchmark arguments; try 'nagi benchmark --help'"),
        }
    }
    Ok(Some(Settings {
        mode: mode.ok_or("expected a workload; try 'nagi benchmark --help'")?,
        timing: Timing {
            warmup: Duration::from_millis(warmup.unwrap_or(1000)),
            duration: Duration::from_millis(duration.unwrap_or(5000)),
        },
        repeat: repeat.unwrap_or(1),
        json,
    }))
}

impl Settings {
    fn trial(&self) -> Result<Command> {
        let mut command = Command::new(env::current_exe()?);
        command.arg("benchmark");
        match &self.mode {
            Mode::Nested(Workload::Idle) => {
                command.arg("idle");
            }
            Mode::Nested(Workload::External(_)) => {}
            Mode::Nested(Workload::Builtin(workload)) | Mode::Client(workload) => {
                if matches!(self.mode, Mode::Client(_)) {
                    command.arg("client");
                }
                command.arg(workload.name());
                if let Builtin::Windows(count) = workload {
                    command.arg(count.to_string());
                }
            }
        }
        command
            .arg("--warmup")
            .arg(format!("{}ms", self.timing.warmup.as_millis()))
            .arg("--duration")
            .arg(format!("{}ms", self.timing.duration.as_millis()));
        if self.json {
            command.arg("--json");
        }
        if let Mode::Nested(Workload::External(args)) = &self.mode {
            command.arg("--").args(args);
        }
        Ok(command)
    }

    pub(crate) fn run(self) -> Result<()> {
        // Winit only permits one event loop per process. Use a fresh process
        // for each trial so the first and last have identical setup costs.
        if self.repeat > 1 {
            let mut trial = self.trial()?;
            for index in 1..=self.repeat {
                if !self.json {
                    println!("Trial {index}/{}", self.repeat);
                }
                let status = trial.status()?;
                if !status.success() {
                    return Err(format!("benchmark trial {index} exited with {status}").into());
                }
            }
            return Ok(());
        }
        let timing = self.timing;
        let mut result = json!({
            "warmup_ms": timing.warmup.as_millis(),
            "duration_ms": timing.duration.as_millis(),
        });
        let name = match &self.mode {
            Mode::Nested(Workload::Idle) => "idle",
            Mode::Nested(Workload::External(command)) => {
                result["command"] = json!(command[0].to_string_lossy());
                "external"
            }
            Mode::Nested(Workload::Builtin(workload)) | Mode::Client(workload) => {
                if let Builtin::Windows(count) = workload {
                    result["windows"] = json!(count);
                }
                workload.name()
            }
        };
        result["workload"] = json!(name);
        match self.mode {
            Mode::Client(workload) => {
                result["client"] = control::standalone(workload, timing)?;
            }
            Mode::Nested(workload) => runner::measure(workload, timing, &mut result)?,
        }
        if self.json {
            println!("{result}");
        } else {
            cli::print_human(&mut std::io::stdout().lock(), &result)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(args: &str) -> Result<Settings, &'static str> {
        parse(args.split_whitespace().map(OsString::from))?.ok_or("help")
    }

    #[test]
    fn external_options_belong_to_the_command() {
        let settings = options("--repeat 3 --duration 10ms -- app --repeat 8 --json").unwrap();
        let trial = settings.trial().unwrap();
        let once = parse(trial.get_args().skip(1).map(OsString::from))
            .unwrap()
            .unwrap();
        assert_eq!(once.repeat, 1);
        let Mode::Nested(Workload::External(child)) = once.mode else {
            panic!()
        };
        let Mode::Nested(Workload::External(command)) = settings.mode else {
            panic!()
        };
        assert_eq!(command, ["app", "--repeat", "8", "--json"]);
        assert_eq!(child, command);
        assert_eq!(settings.repeat, 3);
        assert_eq!(settings.timing.duration, Duration::from_millis(10));
        assert!(!settings.json);
    }

    #[test]
    fn reject_ambiguous_or_empty_measurements() {
        for args in [
            "",
            "--",
            "client idle",
            "client scroll",
            "client -- app",
            "idle -- app",
            "windows 0",
            "windows 257",
            "resize --duration 0s",
            "damage --repeat 0",
            "map --duration 2s --duration 1s",
        ] {
            assert!(options(args).is_err(), "{args}");
        }
        for count in [1, 256] {
            let settings = options(&format!(
                "client windows {count} --warmup 0s --duration 1ms"
            ))
            .unwrap();
            assert!(matches!(settings.mode, Mode::Client(Builtin::Windows(n)) if n == count));
        }
    }
}
