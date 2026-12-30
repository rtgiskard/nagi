mod action;
mod backend;
mod benchmark;
mod config;
mod input;
mod ipc;
mod layout;
mod output;
mod protocol;
mod render;
mod scene;
mod session;
mod state;
mod stats;
mod window;

use smithay::reexports::{calloop::EventLoop, wayland_server::Display};
use state::Nagi;
use std::{
    env,
    process::{Command, ExitCode},
};

type Result<T, E = Box<dyn std::error::Error>> = std::result::Result<T, E>;

fn main() -> ExitCode {
    let mut args = env::args_os();
    args.next();
    let first = args.next();
    let result = match first.as_deref().and_then(|s| s.to_str()) {
        None if first.is_none() => run(None, None),
        Some("-V" | "--version") if args.next().is_none() => {
            println!("nagi {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Some("-h" | "--help") if args.next().is_none() => {
            println!(
                "{}\n\nUsage: nagi [-c|--command COMMAND ...]\n       nagi validate [PATH]\n       nagi msg --help\n       nagi benchmark --help\n\n  -h, --help     Show help\n  -V, --version  Show version",
                env!("CARGO_PKG_DESCRIPTION")
            );
            return ExitCode::SUCCESS;
        }
        Some("-c" | "--command") => {
            let Some(program) = args.next() else {
                return invalid("--command requires a command");
            };
            let mut command = Command::new(program);
            command.args(args);
            run(Some(command), None)
        }
        Some("validate") => {
            let path = args.next();
            if args.next().is_some() {
                return invalid("usage: nagi validate [PATH]");
            }
            if matches!(
                path.as_deref().and_then(|p| p.to_str()),
                Some("-h" | "--help")
            ) {
                println!(
                    "Usage: nagi validate [PATH]\nCheck configuration and compile the keyboard layout without starting a session."
                );
                return ExitCode::SUCCESS;
            }
            config::Config::validate(path.as_deref().map(std::path::Path::new))
                .map(|()| println!("configuration valid"))
        }
        Some("msg") => ipc::client(args),
        Some("benchmark") => match benchmark::parse(args) {
            Ok(benchmark::Mode::Client(workload)) => benchmark::client::run(workload),
            Ok(benchmark::Mode::Help) => {
                println!("{}", benchmark::HELP);
                return ExitCode::SUCCESS;
            }
            Ok(benchmark::Mode::Measure(settings)) => run(None, Some(settings)),
            Err(message) => return invalid(message),
        },
        _ => return invalid("invalid arguments; try 'nagi --help'"),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("nagi: {error}");
            ExitCode::FAILURE
        }
    }
}

fn invalid(message: &str) -> ExitCode {
    eprintln!("nagi: {message}");
    ExitCode::from(2)
}

fn run(command: Option<Command>, settings: Option<benchmark::Settings>) -> Result<()> {
    let mut config = config::Config::load()?;
    let mut event_loop = EventLoop::try_new()?;
    let mut state = Nagi::new(&mut event_loop, Display::new()?, &mut config)?;
    state.scene.layout.options = std::mem::take(&mut config.layout);
    state.scene.layout.empty_above_first = config.workspaces.empty_above_first;
    state.scene.windows.rules = std::mem::take(&mut config.windows);
    if let Some(settings) = settings {
        backend::init(&mut event_loop, &mut state, true, config)?;
        benchmark::measure(&mut event_loop, &mut state, settings)
    } else {
        session::run(&mut event_loop, &mut state, config, command)
    }
}

fn finish_dispatch(state: &mut Nagi) {
    state.session_lock_prune_dead();
    // Changing focus may change the cursor even on a commit with no damage.
    // Resolve that before testing scanout readiness: an empty frame has no flip.
    state.sample_direct_animation();
    state.refresh_input_targets();
    if let Err(error) = state.draw_direct() {
        state.fail(error);
    }
    state.scene.sync_outputs();
    if let Err(error) = state.display_handle.flush_clients() {
        state.fail(error.into());
    }
    state.publish_desktop();
}

fn session_env<'a>(command: &'a mut Command, state: &Nagi) -> &'a mut Command {
    command
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .env_remove("NAGI_SOCKET")
        .env_remove("XDG_ACTIVATION_TOKEN")
        .env_remove("DESKTOP_STARTUP_ID")
        .env("WAYLAND_DISPLAY", &state.socket_name)
}

fn stop(child: &mut std::process::Child) -> std::io::Result<()> {
    if child.try_wait()?.is_none() {
        child.kill()?;
        child.wait()?;
    }
    Ok(())
}
