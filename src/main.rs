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
            eprintln!("nagi: this build cannot start a Wayland session yet");
            return ExitCode::FAILURE;
        }
        _ => {
            eprintln!("nagi: invalid arguments; try 'nagi --help'");
            return ExitCode::from(2);
        }
    }
    ExitCode::SUCCESS
}
