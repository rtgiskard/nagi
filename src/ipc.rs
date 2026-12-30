mod control;
mod diagnostics;
mod inspect;
mod wayland;

use crate::{Result, action::Action, cli::millis};
use serde_json::json;
use std::{env, ffi::OsStr};

const HELP: &str = "Usage: nagi msg action NAME [ARGUMENTS...] [--wrap] [--json]
       nagi msg query windows|workspaces|focused-window|drm|outputs [--json]
       nagi msg event-stream [--json]
       nagi msg stats [--warmup TIME] [--duration TIME] [--json]

Actions:
  close-window | center-column | expand-column
  tag add|remove|toggle NAME | tag clear
  focus-column | move-column | consume-or-expel    left|right
  focus-window                                    up|down [--wrap] or ID|previous|urgent
  move-window | move-workspace                    up|down
  focus-layer toggle | focus-floating next
  focus-workspace | move-window-to-workspace | move-column-to-workspace  up|down|INDEX
  set-floating | set-fullscreen | set-maximized | set-column-full-width  on|off|toggle
  set-overview                                     on|off|toggle
  set-column-display                              normal|tabbed|toggle
  set-column-width | set-window-height            SIZE|next|previous|reset
SIZE: logical pixels or percentage; a leading + or - makes a relative change.
ID: positive decimal window ID from query windows.
INDEX: one-based workspace number from query workspaces or the next empty workspace.
DRM only: query drm, query outputs and stats.
TIME is an integer with ms or s suffix, up to 60s. Default: 0s warmup, 5s measurement.";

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

fn wayland_display() -> Result<std::ffi::OsString> {
    env::var_os("WAYLAND_DISPLAY").ok_or_else(|| "set WAYLAND_DISPLAY".into())
}

pub(crate) fn client(mut args: env::ArgsOs) -> Result<()> {
    let command = args.next().ok_or(HELP)?;
    let mut json_out = false;
    match command.to_str() {
        Some("-h" | "--help") => {
            println!("{HELP}");
            Ok(())
        }
        Some("action") => {
            let name = args.next().ok_or(HELP)?;
            let name = name.to_str().ok_or(HELP)?;
            let arg_value = args.next();
            let arg = match arg_value.as_deref() {
                Some(v) if v == "--json" => {
                    json_out = true;
                    None
                }
                Some(v) => Some(v.to_str().ok_or(HELP)?),
                None => None,
            };
            let mut second = None;
            let mut wrap = None;
            while let Some(option) = args.next() {
                match option.to_str().ok_or(HELP)? {
                    "--wrap" if wrap.is_none() => wrap = Some(true),
                    "--json" if !json_out => json_out = true,
                    "--" if name == "tag" && second.is_none() => {
                        second = Some(args.next().ok_or(HELP)?);
                        if args.next().is_some() {
                            return Err(HELP.into());
                        }
                    }
                    value if !value.starts_with("--") && second.is_none() => second = Some(option),
                    _ => return Err(HELP.into()),
                }
            }
            let second = second
                .as_deref()
                .map(|s| s.to_str().ok_or(HELP))
                .transpose()?;
            let action = Action::parse(name, arg, second, wrap).ok_or(HELP)?;
            let request = control::request(action).ok_or("action is not supported by Wayland")?;
            let applied = control::send(&wayland_display()?, request)?;
            print_response(&json!({"applied": applied}), json_out)
        }
        Some("event-stream") => {
            for arg in args {
                if arg != "--json" {
                    return Err(HELP.into());
                }
                json_out = true;
            }
            inspect::run(&wayland_display()?, None, json_out)
        }
        Some("query") => {
            let name = args.next().and_then(|v| v.into_string().ok()).ok_or(HELP)?;
            for arg in args {
                if arg != "--json" {
                    return Err(HELP.into());
                }
                json_out = true;
            }
            match name.as_str() {
                "drm" => diagnostics::run(&wayland_display()?, diagnostics::Query::Drm, json_out),
                "outputs" => {
                    diagnostics::run(&wayland_display()?, diagnostics::Query::Outputs, json_out)
                }
                _ => inspect::run(
                    &wayland_display()?,
                    Some(parse_query(&name).ok_or(HELP)?),
                    json_out,
                ),
            }
        }
        Some("stats") => {
            let mut warm = 0;
            let mut duration = 5000;
            while let Some(arg) = args.next() {
                let field = match arg.to_str() {
                    Some("--json") => {
                        json_out = true;
                        continue;
                    }
                    Some("--warmup") => &mut warm,
                    Some("--duration") => &mut duration,
                    _ => return Err(HELP.into()),
                };
                *field = args
                    .next()
                    .as_deref()
                    .and_then(OsStr::to_str)
                    .and_then(millis)
                    .ok_or(HELP)?;
            }
            if duration == 0 {
                return Err("duration must be positive".into());
            }
            diagnostics::run(
                &wayland_display()?,
                diagnostics::Query::Stats {
                    warmup_ms: warm as u32,
                    duration_ms: duration as u32,
                },
                json_out,
            )
        }
        _ => Err(HELP.into()),
    }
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
        assert_eq!(millis("60s"), Some(crate::cli::MAX_MILLIS));
        assert_eq!(millis("60001ms"), None);
    }
}
