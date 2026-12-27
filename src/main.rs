mod action;
mod backend;
mod benchmark;
mod handlers;
mod input;
mod layout;
mod state;
mod window;

use std::{env, process::ExitCode};

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let first = args.next();
    let benchmark_ms = if first.as_deref().and_then(|arg| arg.to_str()) == Some("--benchmark-ms") {
        let Some(value) = args.next() else {
            eprintln!("nagi: --benchmark-ms requires milliseconds");
            return ExitCode::from(2);
        };
        match value.to_string_lossy().parse::<u64>() {
            Ok(value) => Some(value),
            Err(_) => {
                eprintln!("nagi: invalid benchmark duration");
                return ExitCode::from(2);
            }
        }
    } else {
        None
    };
    let arg = if benchmark_ms.is_some() {
        args.next()
    } else {
        first
    };
    let result = match (arg.as_deref().and_then(|s| s.to_str()), args.next()) {
        (Some("-V" | "--version"), None) => {
            println!("nagi {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        (Some("-h" | "--help"), None) => {
            println!(
                "{}\n\nUsage: nagi [OPTIONS]\n\nOptions:\n  -h, --help                 Show help\n  -V, --version              Show version\n  --benchmark-ms MS          Stop and report benchmark metrics after MS\n  -c, --command COMMAND ...  Start COMMAND inside Nagi",
                env!("CARGO_PKG_DESCRIPTION")
            );
            return ExitCode::SUCCESS;
        }
        (Some("-c" | "--command"), Some(command)) => run_compositor(
            Some(CommandSpec {
                program: command,
                args: args.collect(),
            }),
            benchmark_ms,
        ),
        (None, None) => run_compositor(None, benchmark_ms),
        _ => {
            eprintln!("nagi: invalid arguments; try 'nagi --help'");
            return ExitCode::from(2);
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("nagi: {error}");
            ExitCode::FAILURE
        }
    }
}

struct CommandSpec {
    program: std::ffi::OsString,
    args: Vec<std::ffi::OsString>,
}

fn run_compositor(
    command: Option<CommandSpec>,
    benchmark_ms: Option<u64>,
) -> Result<(), Box<dyn std::error::Error>> {
    use smithay::reexports::{
        calloop::{
            EventLoop,
            timer::{TimeoutAction, Timer},
        },
        wayland_server::Display,
    };

    let mut event_loop: EventLoop<state::Nagi> = EventLoop::try_new()?;
    let display = Display::new()?;
    let mut state = state::Nagi::new(&mut event_loop, display);
    state.benchmark = benchmark_ms.map(|_| benchmark::BenchmarkMetrics::new());
    backend::init(&mut event_loop, &mut state)?;

    unsafe {
        env::set_var("WAYLAND_DISPLAY", &state.socket_name);
    }
    if let Some(command) = command {
        std::process::Command::new(command.program)
            .args(command.args)
            .spawn()?;
    }
    if let Some(benchmark_ms) = benchmark_ms {
        event_loop.handle().insert_source(
            Timer::from_duration(std::time::Duration::from_millis(benchmark_ms)),
            |_, _, state| {
                state.loop_signal.stop();
                TimeoutAction::Drop
            },
        )?;
    }
    event_loop.run(None, &mut state, |_| {})?;
    if let Some(metrics) = &mut state.benchmark {
        eprintln!("{}", metrics.report(std::time::Instant::now()));
    }
    Ok(())
}
