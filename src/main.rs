mod backend;
mod handlers;
mod state;

use std::{env, process::ExitCode};

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let arg = args.next();
    match (arg.as_deref().and_then(|s| s.to_str()), args.next()) {
        (Some("-V" | "--version"), None) => println!("nagi {}", env!("CARGO_PKG_VERSION")),
        (Some("-h" | "--help"), None) => println!(
            "{}\n\nUsage: nagi [OPTIONS]\n\nOptions:\n  -h, --help     Show help\n  -V, --version  Show version",
            env!("CARGO_PKG_DESCRIPTION")
        ),
        _ if arg.is_none() => {
            return match run_compositor() {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("nagi: {error}");
                    ExitCode::FAILURE
                }
            };
        }
        _ => {
            eprintln!("nagi: invalid arguments; try 'nagi --help'");
            return ExitCode::from(2);
        }
    }
    ExitCode::SUCCESS
}

fn run_compositor() -> Result<(), Box<dyn std::error::Error>> {
    use smithay::reexports::{calloop::EventLoop, wayland_server::Display};

    let mut event_loop: EventLoop<state::Nagi> = EventLoop::try_new()?;
    let display = Display::new()?;
    let mut state = state::Nagi::new(&mut event_loop, display);
    backend::init(&mut event_loop, &mut state)?;

    unsafe {
        env::set_var("WAYLAND_DISPLAY", &state.socket_name);
    }
    event_loop.run(None, &mut state, |_| {})?;
    Ok(())
}
