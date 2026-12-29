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
    rustix::{
        io::{FdFlags, fcntl_setfd},
        process::{Pid, PidfdFlags, pidfd_open},
    },
    wayland_server::Display,
};
use state::Nagi;
use std::{
    env,
    os::{fd::AsRawFd, unix::process::CommandExt},
    process::{Command, ExitCode, Stdio},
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
    let mut pending = Some((
        config.startup.input_method.take(),
        std::mem::take(&mut config.startup.programs),
        command,
    ));
    state.scene.layout.options = config.layout;
    backend::init(&mut event_loop, &mut state, settings.is_some(), config)?;
    if let Some(settings) = settings {
        return benchmark::measure(&mut event_loop, &mut state, settings);
    }
    if !state.direct_session() {
        ipc::listen(&mut state)?;
    }
    // libseat may activate asynchronously. Consume the whole batch once,
    // after initial scanout and IPC setup, never on a later VT resume.
    let mut launch = |state: &mut Nagi| -> Result<()> {
        if state.failure.is_some()
            || matches!(&state.backend, Some(backend::Backend::Drm(d)) if !d.has_scanout())
        {
            return Ok(());
        }
        let Some((input_method, startup, command)) = pending.take() else {
            return Ok(());
        };
        if let Some(args) = input_method
            && let Err(error) = state.launch_input_method(&args)
        {
            eprintln!("nagi: launching input method {:?}: {error}", args[0]);
        }
        for args in startup {
            if let Err(error) = state.launch(&mut configured_command(&args), true) {
                eprintln!("nagi: launching startup command {:?}: {error}", args[0]);
            }
        }
        if let Some(mut cmd) = command {
            state.launch(&mut cmd, true)?;
        }
        Ok(())
    };
    launch(&mut state)?;
    event_loop.run(None, &mut state, |state| {
        finish_dispatch(state);
        if let Err(error) = launch(state) {
            state.fail(error);
        }
    })?;
    state.failure.take().map_or(Ok(()), Err)
}

fn configured_command(args: &[String]) -> Command {
    let mut command = Command::new(&args[0]);
    command
        .args(&args[1..])
        .stdin(Stdio::null())
        .env_remove("DISPLAY");
    command
}

impl Nagi {
    fn launch_input_method(&mut self, args: &[String]) -> Result<()> {
        let socket = self.input_method_socket()?;
        let mut command = configured_command(args);
        command.env("WAYLAND_SOCKET", socket.as_raw_fd().to_string());
        // Keep CLOEXEC in the compositor. Only the forked child clears it,
        // using async-signal-safe fcntl on the socket owned by the closure.
        unsafe {
            command.pre_exec(move || {
                fcntl_setfd(&socket, FdFlags::empty())?;
                Ok(())
            });
        }
        self.launch_session_child(&mut command, true)
    }

    fn launch(&self, command: &mut Command, startup: bool) -> Result<()> {
        command.env_remove("WAYLAND_SOCKET");
        self.launch_session_child(command, startup)
    }

    fn launch_session_child(&self, command: &mut Command, startup: bool) -> Result<()> {
        command.envs(&self.environment);
        command.env("XCURSOR_SIZE", self.cursor_config.size.to_string());
        if let Some(theme) = &self.cursor_config.theme {
            command.env("XCURSOR_THEME", theme);
        }
        let mut child = SessionChild {
            process: session_env(command, self).spawn()?,
            startup: true,
        };
        let fd = pidfd_open(Pid::from_child(&child.process), PidfdFlags::empty())?;
        // Startup children are tied to compositor shutdown. Applications
        // launched by the user may have unsaved work or outlive the connection.
        child.startup = startup;
        self.events.insert_source(
            Generic::new(fd, Interest::READ, Mode::Level),
            move |_, _, _| {
                child.process.wait()?;
                Ok(PostAction::Remove)
            },
        )?;
        Ok(())
    }
}

struct SessionChild {
    process: std::process::Child,
    startup: bool,
}

impl Drop for SessionChild {
    fn drop(&mut self) {
        if self.startup
            && let Err(error) = stop(&mut self.process)
        {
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
    state.publish_desktop();
}

fn spawn(command: &mut Command, state: &Nagi) -> std::io::Result<std::process::Child> {
    session_env(command, state)
        .env_remove("WAYLAND_SOCKET")
        .spawn()
}

fn session_env<'a>(command: &'a mut Command, state: &Nagi) -> &'a mut Command {
    command
        .env_remove("NAGI_SOCKET")
        .env("WAYLAND_DISPLAY", &state.socket_name)
}

fn stop(child: &mut std::process::Child) -> std::io::Result<()> {
    if child.try_wait()?.is_none() {
        child.kill()?;
        child.wait()?;
    }
    Ok(())
}
