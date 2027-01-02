mod control;
mod diagnostics;
mod inspect;
mod wayland;

use crate::{
    Result, cli,
    layout::WorkspaceId,
    operation::{FocusTarget, Operation, WindowTarget, parse_positive_id},
    window::WindowId,
};
use serde_json::json;
use std::{
    env,
    ffi::OsStr,
    io::{self, Write},
};

const HELP: &str = "Usage: nagi msg action NAME [ARG] [ARG] [OPTIONS]
       nagi msg query windows|workspaces|focused-window|drm|outputs [--json]
       nagi msg event-stream [focused-window|workspaces] [--json]
       nagi msg stats [--warmup TIME] [--duration TIME] [--json]
       nagi msg reload [--json]
       nagi msg quit [--json]

Actions:
  focus-window                                    prev|next [--wrap] or ID|last|urgent
  focus-column                                    prev|next [--wrap]
  focus-layer toggle | focus-floating next
  close-window [ID]
  move-window | move-column | consume-or-expel     prev|next
  move-floating                                   left|right|up|down
  center-column | expand-column
  set-column-display                              normal|tabbed|toggle
  set-floating | set-fullscreen | set-maximized | set-column-full-width  on|off|toggle
  set-column-width | set-window-height            SIZE|next|previous|reset
  tag add|remove|toggle NAME | tag clear
  move-workspace                                  prev|next
  focus-workspace                                 prev|next [--wrap] or INDEX|id:WORKSPACE_ID
  move-window-to-workspace | move-column-to-workspace  prev|next|INDEX
  focus-output                                    NAME|left|right|up|down|next|previous
  move-window-to-output | move-column-to-output | move-workspace-to-output
                                                  NAME|left|right|up|down|next|previous
  set-overview                                    on|off|toggle

Examples:
  nagi msg action focus-window next --wrap
  nagi msg action set-floating toggle
  nagi msg action tag add work
  nagi msg query windows --json

Options:
  --json       Print machine-readable JSON
  --wrap       Cycle window, column or workspace focus at the edge
  --           Treat the final argument as a literal, even if it starts with --

SIZE: logical pixels or percentage; a leading + or - makes a relative change.
ID: positive decimal window ID from query windows.
WORKSPACE_ID: positive decimal session ID from query workspaces.
INDEX: one-based 32-bit workspace number from query workspaces or the next empty workspace.
DRM only: query drm, query outputs and stats.
TIME is an integer with ms or s suffix, up to 60s. Default: 0s warmup, 5s measurement.";

const INVALID: &str = "invalid arguments; try 'nagi msg --help'";

fn invalid() -> Box<dyn std::error::Error> {
    cli::usage(INVALID)
}

fn json_only(args: impl Iterator<Item = std::ffi::OsString>) -> Result<bool> {
    let mut seen = false;
    for arg in args {
        if arg == "--json" && !seen {
            seen = true;
        } else {
            return Err(invalid());
        }
    }
    Ok(seen)
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum DesktopQuery {
    Stream,
    StreamWorkspaces,
    StreamFocusedWindow,
    Windows,
    Workspaces,
    FocusedWindow,
}

fn parse_query(name: &str) -> Option<DesktopQuery> {
    match name {
        "windows" => Some(DesktopQuery::Windows),
        "workspaces" => Some(DesktopQuery::Workspaces),
        "focused-window" => Some(DesktopQuery::FocusedWindow),
        _ => None,
    }
}

// Session identities are meaningful to running clients, not persistent bindings.
fn parse_action(
    name: &str,
    arg: Option<&str>,
    second: Option<&str>,
    wrap: Option<bool>,
) -> Option<Operation> {
    let id = parse_positive_id;
    if let (Some(arg), None, None) = (arg, second, wrap) {
        match name {
            "close-window" => {
                return Some(Operation::Close(WindowTarget::Id(WindowId::from_raw(id(
                    arg,
                )?))));
            }
            "focus-window" => {
                if let Some(window) = id(arg).map(WindowId::from_raw) {
                    return Some(Operation::Focus(FocusTarget::Window(window)));
                }
            }
            "focus-workspace" => {
                if let Some(raw) = arg.strip_prefix("id:") {
                    return Some(Operation::Focus(FocusTarget::WorkspaceId(WorkspaceId(id(
                        raw,
                    )?))));
                }
            }
            _ => {}
        }
    }
    if name == "quit" {
        return None;
    }
    Operation::parse(name, arg, second, wrap)
}

pub(crate) fn client(mut args: env::ArgsOs) -> Result<()> {
    let command = args.next().ok_or_else(invalid)?;
    let mut json_out = false;
    match command.to_str() {
        Some("-h" | "--help") => output(|out| writeln!(out, "{HELP}")).map(drop),
        Some("action") => {
            let name = args.next().ok_or_else(invalid)?;
            let name = name.to_str().ok_or_else(invalid)?;
            let mut values = [None, None];
            let mut count = 0;
            let mut wrap = None;
            while let Some(option) = args.next() {
                let option = match option.to_str().ok_or_else(invalid)? {
                    "--wrap" if wrap.is_none() => {
                        wrap = Some(true);
                        continue;
                    }
                    "--json" if !json_out => {
                        json_out = true;
                        continue;
                    }
                    "--" => {
                        let literal = args.next().ok_or_else(invalid)?;
                        if args.next().is_some() {
                            return Err(invalid());
                        }
                        literal
                    }
                    value if !value.starts_with("--") => option,
                    _ => return Err(invalid()),
                };
                *values.get_mut(count).ok_or_else(invalid)? =
                    Some(option.into_string().map_err(|_| invalid())?);
                count += 1;
            }
            let action = parse_action(name, values[0].as_deref(), values[1].as_deref(), wrap)
                .ok_or_else(invalid)?;
            print_control(action, json_out)
        }
        Some(name @ ("reload" | "quit")) => {
            let json_out = match args.next() {
                None => false,
                Some(flag) if flag == "--json" && args.next().is_none() => true,
                _ => return Err(invalid()),
            };
            let action = if name == "reload" {
                Operation::ReloadConfig
            } else {
                Operation::Quit
            };
            print_control(action, json_out)
        }
        Some("event-stream") => {
            let mut stream = DesktopQuery::Stream;
            for arg in args {
                match arg.to_str() {
                    Some("--json") if !json_out => json_out = true,
                    Some("focused-window") if stream == DesktopQuery::Stream => {
                        stream = DesktopQuery::StreamFocusedWindow;
                    }
                    Some("workspaces") if stream == DesktopQuery::Stream => {
                        stream = DesktopQuery::StreamWorkspaces;
                    }
                    _ => return Err(invalid()),
                }
            }
            inspect::run(stream, json_out)
        }
        Some("query") => {
            let name = args
                .next()
                .and_then(|v| v.into_string().ok())
                .ok_or_else(invalid)?;
            json_out = json_only(args)?;
            match name.as_str() {
                "drm" => diagnostics::run(diagnostics::Query::Drm, json_out),
                "outputs" => diagnostics::run(diagnostics::Query::Outputs, json_out),
                _ => inspect::run(parse_query(&name).ok_or_else(invalid)?, json_out),
            }
        }
        Some("stats") => {
            let mut warm = 0;
            let mut duration = 5000;
            let mut warm_seen = false;
            let mut duration_seen = false;
            while let Some(arg) = args.next() {
                let field = match arg.to_str() {
                    Some("--json") if !json_out => {
                        json_out = true;
                        continue;
                    }
                    Some("--warmup") if !warm_seen => {
                        warm_seen = true;
                        &mut warm
                    }
                    Some("--duration") if !duration_seen => {
                        duration_seen = true;
                        &mut duration
                    }
                    _ => return Err(invalid()),
                };
                *field = args
                    .next()
                    .as_deref()
                    .and_then(OsStr::to_str)
                    .and_then(cli::millis)
                    .ok_or_else(invalid)?;
            }
            if duration == 0 {
                return Err(cli::usage("duration must be positive"));
            }
            diagnostics::run(
                diagnostics::Query::Stats {
                    warmup_ms: warm as u32,
                    duration_ms: duration as u32,
                },
                json_out,
            )
        }
        _ => Err(invalid()),
    }
}

fn print_control(action: Operation, json_out: bool) -> Result<()> {
    use crate::protocol::nagi_shell::client::nagi_control_v1::Status;
    let status = control::send(action)?;
    let label = match status {
        Status::Applied => "applied",
        Status::NotApplied => "not_applied",
        Status::Rejected => "rejected",
        Status::NotFound => "not_found",
    };
    let value = json!({"applied":status==Status::Applied,"status":label});
    print_response(&value, json_out)
}

// Only a closed stdout is normal termination; never swallow transport errors.
fn output(write: impl FnOnce(&mut io::StdoutLock<'_>) -> io::Result<()>) -> Result<bool> {
    let mut out = io::stdout().lock();
    match write(&mut out).and_then(|()| out.flush()) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn print_response(value: &serde_json::Value, json_out: bool) -> Result<()> {
    output(|out| {
        if json_out {
            serde_json::to_writer_pretty(&mut *out, value)?;
            writeln!(out)
        } else {
            cli::print_human(out, value)
        }
    })
    .map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_names_are_typed_without_legacy_transport_names() {
        assert_eq!(parse_query("windows"), Some(DesktopQuery::Windows));
        assert_eq!(parse_query("workspaces"), Some(DesktopQuery::Workspaces));
        assert_eq!(
            parse_query("focused-window"),
            Some(DesktopQuery::FocusedWindow)
        );
        assert_eq!(parse_query("drm"), None);
        assert_eq!(parse_query("outputs"), None);
    }

    #[test]
    fn millisecond_bounds_remain_shared_with_diagnostics() {
        assert_eq!(crate::cli::millis("60s"), Some(crate::cli::MAX_MILLIS));
        assert_eq!(crate::cli::millis("60001ms"), None);
    }

    #[test]
    fn json_option_accepts_once_and_rejects_duplicates_or_unknowns() {
        use std::ffi::OsString;
        assert!(!json_only(Vec::<OsString>::new().into_iter()).unwrap());
        assert!(json_only([OsString::from("--json")].into_iter()).unwrap());
        assert!(
            json_only([OsString::from("--json"), OsString::from("--json")].into_iter()).is_err()
        );
        assert!(json_only([OsString::from("--unknown")].into_iter()).is_err());
    }
}
