mod animation;
mod backend;
#[cfg(feature = "benchmark")]
mod benchmark;
mod cli;
mod config;
mod input;
mod ipc;
mod layout;
mod operation;
mod output;
mod overview;
mod protocol;
mod reload;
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
        None if first.is_none() => run(None, false),
        Some("--session") if args.next().is_none() => run(None, true),
        Some("-V" | "--version") if args.next().is_none() => {
            let version = env!("CARGO_PKG_VERSION");
            let build = option_env!("NAGI_GIT_VERSION")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(version);
            println!("nagi {version} ({build})");
            return ExitCode::SUCCESS;
        }
        Some("-h" | "--help") if args.next().is_none() => {
            let benchmark_usage = if cfg!(feature = "benchmark") {
                "\n  nagi benchmark ..."
            } else {
                ""
            };
            let benchmark_command = if cfg!(feature = "benchmark") {
                "\n  benchmark      Measure compositor behavior"
            } else {
                ""
            };
            println!(
                "{}\n\nUsage:\n  nagi\n  nagi --session\n  nagi --command COMMAND [ARGS...]\n  nagi validate [PATH]\n  nagi msg COMMAND ...{}\n\nCommands:\n  validate       Validate a configuration without starting Nagi\n  msg            Send actions or inspect a running Nagi session{}\n\nOptions:\n  -c, --command COMMAND [ARGS...]\n                 Start Nagi and launch COMMAND on its Wayland display\n      --session  Start a display-manager desktop session\n  -h, --help     Show help\n  -V, --version  Show version",
                env!("CARGO_PKG_DESCRIPTION"),
                benchmark_usage,
                benchmark_command,
            );
            return ExitCode::SUCCESS;
        }
        Some("-c" | "--command") => {
            let Some(program) = args.next() else {
                return invalid("--command requires a command");
            };
            let mut command = Command::new(program);
            command.args(args);
            run(Some(command), false)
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
        #[cfg(feature = "benchmark")]
        Some("benchmark") => match benchmark::parse(args) {
            Ok(Some(settings)) => settings.run(),
            Ok(None) => {
                println!("{}", benchmark::HELP);
                return ExitCode::SUCCESS;
            }
            Err(message) => return invalid(message),
        },
        _ => return invalid("invalid arguments; try 'nagi --help'"),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("nagi: {error}");
            if error.downcast_ref::<cli::UsageError>().is_some() {
                ExitCode::from(2)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

fn invalid(message: &str) -> ExitCode {
    eprintln!("nagi: {message}");
    ExitCode::from(2)
}

fn run(command: Option<Command>, desktop_session: bool) -> Result<()> {
    let (mut events, mut state, config) = if desktop_session {
        init_session()?
    } else {
        init()?
    };
    session::run(&mut events, &mut state, config, command, desktop_session)
}

fn init() -> Result<(EventLoop<'static, Nagi>, Nagi, config::RuntimeConfig)> {
    init_with_config(config::Config::load()?)
}

fn init_session() -> Result<(EventLoop<'static, Nagi>, Nagi, config::RuntimeConfig)> {
    use smithay::input::keyboard::Error as KeyboardError;

    // Keyboard creation already compiles the keymap. Only retry a rejected
    // map, with a fresh event loop so the first display listener is gone.
    let error = match config::Config::load() {
        Ok(config) => match init_with_config(config) {
            Err(e) if matches!(e.downcast_ref(), Some(KeyboardError::BadKeymap)) => e,
            result => return result,
        },
        Err(error) => error,
    };
    eprintln!("nagi: configuration rejected; using defaults: {error}");
    // Show diagnostics in the terminal, not in argv (which may be public
    // and has a size limit). Never execute a partially decoded startup list.
    let mut config = config::Config::default();
    config.startup.programs.push(vec![
        "foot".into(),
        "--title".into(),
        "Nagi configuration error".into(),
        "sh".into(),
        "-c".into(),
        r#"echo 'Nagi started with built-in defaults.'
nagi validate
echo 'Fix the configuration, run nagi validate, then log in again.'
exec "${SHELL:-sh}" -i"#
            .into(),
    ]);
    init_with_config(config)
}

fn init_with_config(
    mut config: config::Config,
) -> Result<(EventLoop<'static, Nagi>, Nagi, config::RuntimeConfig)> {
    let mut event_loop = EventLoop::try_new()?;
    let mut state = Nagi::new(&mut event_loop, Display::new()?, &mut config)?;
    state.scene.layout.options = std::mem::take(&mut config.layout);
    state.scene.layout.empty_above_first = config.workspaces.empty_above_first;
    state.scene.windows.rules = std::mem::take(&mut config.windows);
    let runtime = config.take_runtime();
    Ok((event_loop, state, runtime))
}

fn finish_dispatch(state: &mut Nagi) {
    state.refresh_session_lock();
    // Changing focus may change the cursor even on a commit with no damage.
    // Resolve that before testing scanout readiness: an empty frame has no flip.
    state.sample_direct_animation();
    state.refresh_input_targets();
    if let Err(error) = state.draw_direct() {
        state.fail(error);
    }
    state.scene.sync_outputs();
    state.refresh_idle_inhibition();
    state.publish_shell();
    if let Err(error) = state.display_handle.flush_clients() {
        state.fail(error.into());
    }
}

fn session_env<'a>(command: &'a mut Command, state: &Nagi) -> &'a mut Command {
    command
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_SOCKET")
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
