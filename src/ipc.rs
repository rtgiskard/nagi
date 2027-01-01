mod control;
mod diagnostics;
mod inspect;
mod wayland;

use crate::{Result, cli, operation::Operation};
use serde_json::json;
use std::{env, ffi::OsStr};

const HELP: &str = "Usage: nagi msg action NAME [ARG] [ARG] [OPTIONS]
       nagi msg query windows|workspaces|focused-window|drm|outputs [--json]
       nagi msg event-stream [--json]
       nagi msg stats [--warmup TIME] [--duration TIME] [--json]
       nagi msg reload [--json]
       nagi msg quit [--json]

Actions:
  focus-window                                    up|down [--wrap] or ID|previous|urgent
  focus-column                                    left|right
  focus-layer toggle | focus-floating next
  close-window
  move-window                                     up|down
  move-column | consume-or-expel                   left|right
  center-column | expand-column
  set-column-display                              normal|tabbed|toggle
  set-floating | set-fullscreen | set-maximized | set-column-full-width  on|off|toggle
  set-column-width | set-window-height            SIZE|next|previous|reset
  tag add|remove|toggle NAME | tag clear
  move-workspace                                  up|down
  focus-workspace | move-window-to-workspace | move-column-to-workspace  up|down|INDEX
  focus-output                                    NAME|left|right|up|down|next|previous
  move-window-to-output | move-column-to-output | move-workspace-to-output
                                                  NAME|left|right|up|down|next|previous
  set-overview                                    on|off|toggle

Examples:
  nagi msg action focus-window down --wrap
  nagi msg action set-floating toggle
  nagi msg action tag add work
  nagi msg query windows --json

Options:
  --json       Print machine-readable JSON
  --wrap       Wrap focus-window up/down at the edge

SIZE: logical pixels or percentage; a leading + or - makes a relative change.
ID: positive decimal window ID from query windows.
INDEX: one-based workspace number from query workspaces or the next empty workspace.
DRM only: query drm, query outputs and stats.
TIME is an integer with ms or s suffix, up to 60s. Default: 0s warmup, 5s measurement.";

const INVALID: &str = "invalid arguments; try 'nagi msg --help'";

fn invalid() -> Box<dyn std::error::Error> {
    cli::usage(INVALID)
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum DesktopQuery {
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

pub(crate) fn client(mut args: env::ArgsOs) -> Result<()> {
    let command = args.next().ok_or_else(invalid)?;
    let mut json_out = false;
    match command.to_str() {
        Some("-h" | "--help") => {
            println!("{HELP}");
            Ok(())
        }
        Some("action") => {
            let name = args.next().ok_or_else(invalid)?;
            let name = name.to_str().ok_or_else(invalid)?;
            if name == "quit" {
                return Err(invalid());
            }
            let arg_value = args.next();
            let arg = match arg_value.as_deref() {
                Some(v) if v == "--json" => {
                    json_out = true;
                    None
                }
                Some(v) => Some(v.to_str().ok_or_else(invalid)?),
                None => None,
            };
            let mut second = None;
            let mut wrap = None;
            while let Some(option) = args.next() {
                match option.to_str().ok_or_else(invalid)? {
                    "--wrap" if wrap.is_none() => wrap = Some(true),
                    "--json" if !json_out => json_out = true,
                    "--" if name == "tag" && second.is_none() => {
                        second = Some(args.next().ok_or_else(invalid)?);
                        if args.next().is_some() {
                            return Err(invalid());
                        }
                    }
                    value if !value.starts_with("--") && second.is_none() => second = Some(option),
                    _ => return Err(invalid()),
                }
            }
            let second = second
                .as_deref()
                .map(|s| s.to_str().ok_or_else(invalid))
                .transpose()?;
            let action = Operation::parse(name, arg, second, wrap).ok_or_else(invalid)?;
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
            for arg in args {
                if arg != "--json" {
                    return Err(invalid());
                }
                json_out = true;
            }
            inspect::run(None, json_out)
        }
        Some("query") => {
            let name = args
                .next()
                .and_then(|v| v.into_string().ok())
                .ok_or_else(invalid)?;
            for arg in args {
                if arg != "--json" {
                    return Err(invalid());
                }
                json_out = true;
            }
            match name.as_str() {
                "drm" => diagnostics::run(diagnostics::Query::Drm, json_out),
                "outputs" => diagnostics::run(diagnostics::Query::Outputs, json_out),
                _ => inspect::run(Some(parse_query(&name).ok_or_else(invalid)?), json_out),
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
    let mut value = json!({"applied":status==Status::Applied});
    if json_out {
        value["status"] = match status {
            Status::Applied => "applied",
            Status::NotApplied => "not_applied",
            Status::Rejected => "rejected",
            Status::NotFound => "not_found",
        }
        .into();
    }
    print_response(&value, json_out)
}

pub(super) fn print_response(value: &serde_json::Value, json_out: bool) -> Result<()> {
    if json_out {
        println!("{}", serde_json::to_string_pretty(value)?)
    } else {
        crate::cli::print_human(value)
    }
    Ok(())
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
}
