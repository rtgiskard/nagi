mod action;
mod backend;
mod benchmark;
mod config;
mod input;
mod ipc;
mod layout;
mod protocol;
mod render;
mod scene;
mod state;
mod stats;
mod window;

use smithay::reexports::{
    calloop::{EventLoop, Interest, Mode, PostAction, generic::Generic},
    rustix::process::{Pid, PidfdFlags, pidfd_open},
    wayland_server::Display,
};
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
                "{}\n\nUsage: nagi [-c|--command COMMAND ...]\n       nagi msg --help\n       nagi benchmark --help\n\n  -h, --help     Show help\n  -V, --version  Show version",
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

fn run(mut command: Option<Command>, settings: Option<benchmark::Settings>) -> Result<()> {
    let config = config::Config::load()?;
    if let Some(cmd) = &mut command {
        cmd.env("XCURSOR_SIZE", config.cursor.size.to_string());
        if let Some(theme) = &config.cursor.theme {
            cmd.env("XCURSOR_THEME", theme);
        }
    }
    let mut event_loop = EventLoop::try_new()?;
    let mut state = Nagi::new(&mut event_loop, Display::new()?, &config.input.keyboard)?;
    state.scene.layout.options = config.layout;
    backend::init(&mut event_loop, &mut state, settings.is_some(), config)?;
    if let Some(settings) = settings {
        return benchmark::measure(&mut event_loop, &mut state, settings);
    }
    if !state.direct_session() {
        ipc::listen(&mut state)?;
    }
    // libseat may activate asynchronously. Only launch after successful
    // initialization and the initial DRM draw, never again on VT resume.
    let handle = event_loop.handle();
    let mut launch = |state: &Nagi| -> Result<()> {
        if let Some(cmd) = &mut command
            && state.failure.is_none()
            && !matches!(&state.backend, Some(backend::Backend::Drm(d)) if !d.has_scanout())
        {
            let mut child = StartupChild(spawn(cmd, state)?);
            let pid = Pid::from_child(&child.0);
            let fd = pidfd_open(pid, PidfdFlags::empty())?;
            handle.insert_source(
                Generic::new(fd, Interest::READ, Mode::Level),
                move |_, _, _| {
                    child.0.wait()?;
                    Ok(PostAction::Remove)
                },
            )?;
            command = None;
        }
        Ok(())
    };
    launch(&state)?;
    event_loop.run(None, &mut state, |state| {
        finish_dispatch(state);
        if let Err(error) = launch(state) {
            state.fail(error);
        }
    })?;
    state.failure.take().map_or(Ok(()), Err)
}

// The event source owns the child, including during registration and shutdown.
struct StartupChild(std::process::Child);

impl Drop for StartupChild {
    fn drop(&mut self) {
        if let Err(error) = stop(&mut self.0) {
            eprintln!("nagi: stopping startup command: {error}");
        }
    }
}

fn finish_dispatch(state: &mut Nagi) {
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
}

fn spawn(command: &mut Command, state: &Nagi) -> std::io::Result<std::process::Child> {
    command
        .env_remove("WAYLAND_SOCKET")
        .env_remove("NAGI_SOCKET")
        .env("WAYLAND_DISPLAY", &state.socket_name)
        .spawn()
}

fn stop(child: &mut std::process::Child) -> std::io::Result<()> {
    if child.try_wait()?.is_none() {
        child.kill()?;
        child.wait()?;
    }
    Ok(())
}
