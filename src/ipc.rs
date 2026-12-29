mod response;
mod subscriptions;
pub(crate) use subscriptions::Subscriptions;

use crate::{Result, action::Action, state::Nagi};
use response::Response;
use serde_json::{Value, json};
use smithay::reexports::calloop::{
    Interest, Mode, PostAction, RegistrationToken,
    generic::Generic,
    timer::{TimeoutAction, Timer},
};
use std::{
    cell::Cell,
    env,
    ffi::OsStr,
    fs,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::{
            fs::{FileTypeExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::PathBuf,
    rc::Rc,
    time::Duration,
};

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
  set-column-display                              normal|tabbed|toggle
  set-column-width | set-window-height            SIZE|next|previous|reset
SIZE: logical pixels or percentage; a leading + or - makes a relative change.
ID: positive decimal window ID from query windows.
INDEX: one-based workspace number from query workspaces or the next empty workspace.
DRM only: query drm, query outputs and stats.
TIME is an integer with ms or s suffix, up to 60s. Default: 0s warmup, 5s measurement.";
const LIMIT: u64 = 60_000;

struct SocketPath(PathBuf);
impl Drop for SocketPath {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn socket_path(display: &OsStr) -> Result<PathBuf> {
    let dir = env::var_os("XDG_RUNTIME_DIR").ok_or("XDG_RUNTIME_DIR is not set")?;
    Ok(PathBuf::from(dir).join(format!("nagi-{}.sock", display.to_string_lossy())))
}

#[derive(Default)]
struct Clients {
    connected: Cell<usize>,
    busy: Cell<bool>,
}

struct Connection {
    clients: Rc<Clients>,
    stream: UnixStream,
    registrations: Cell<Option<(RegistrationToken, RegistrationToken)>>,
}

impl AsFd for Connection {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let count = &self.clients.connected;
        count.set(count.get() - 1);
    }
}

pub(crate) fn listen(state: &mut Nagi) -> Result<()> {
    // The Wayland listener already owns the corresponding display lock.
    let path = socket_path(&state.socket_name)?;
    if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_socket()) {
        fs::remove_file(&path)?;
    }
    let listener = UnixListener::bind(&path)?;
    let guard = SocketPath(path);
    fs::set_permissions(&guard.0, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    eprintln!("nagi: IPC {}", guard.0.display());
    let clients = Rc::new(Clients::default());
    state.events.insert_source(
        Generic::new(listener, Interest::READ, Mode::Level),
        move |_, listener, state| {
            let _guard = &guard;
            let stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                            | io::ErrorKind::ConnectionAborted
                    ) =>
                {
                    return Ok(PostAction::Continue);
                }
                Err(e) => {
                    eprintln!("nagi: disabling IPC listener: {e}");
                    return Ok(PostAction::Remove);
                }
            };
            if clients.connected.get() < 16
                && let Err(err) = serve(state, stream, clients.clone())
            {
                eprintln!("nagi: IPC: {err}");
            }
            Ok(PostAction::Continue)
        },
    )?;
    Ok(())
}

impl Connection {
    // Reading and draining a reply each get a fixed deadline, not a fresh
    // timeout on every byte. Stats replaces the read deadline while sampling.
    fn watch(
        self: &Rc<Self>,
        state: &Nagi,
        interest: Interest,
        mut process: impl FnMut(&Rc<Self>, &mut Nagi) -> PostAction + 'static,
    ) -> Result<()> {
        let connection = state.events.insert_source(
            Generic::new(self.clone(), interest, Mode::Level),
            move |_, client, state| {
                let action = process(client, state);
                if action == PostAction::Remove {
                    let (timer, _) = client.registrations.take().expect("registered connection");
                    state.events.remove(timer);
                }
                Ok(action)
            },
        )?;
        let timer = state
            .events
            .insert_source(
                Timer::from_duration(Duration::from_secs(2)),
                move |_, _, state| {
                    state.events.remove(connection);
                    TimeoutAction::Drop
                },
            )
            .inspect_err(|_| state.events.remove(connection))?;
        self.registrations.set(Some((timer, connection)));
        Ok(())
    }

    fn reply(self: &Rc<Self>, state: &Nagi, mut response: Response) {
        if response.send(&self.stream) == PostAction::Continue {
            // The read source must be unregistered before watching the same
            // fd for writes. Keep the connection slot through the handoff.
            let client = self.clone();
            state.events.insert_idle(move |state| {
                if let Err(err) = client.watch(state, Interest::WRITE, move |client, _| {
                    response.send(&client.stream)
                }) {
                    eprintln!("nagi: IPC: {err}");
                }
            });
        }
    }
}

fn serve(state: &Nagi, stream: UnixStream, clients: Rc<Clients>) -> Result<()> {
    stream.set_nonblocking(true)?;
    clients.connected.set(clients.connected.get() + 1);
    let client = Rc::new(Connection {
        clients,
        stream,
        registrations: Cell::new(None),
    });
    let mut buf = [0; 256];
    let mut len = 0;
    let mut measuring = false;
    client.watch(state, Interest::READ, move |client, state| {
        let busy = &client.clients.busy;
        let bytes = match (&client.stream).read(&mut buf[len..]) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return PostAction::Continue,
            Err(_) => 0,
            Ok(n) => n,
        };
        if measuring {
            state.cancel_stats();
            busy.set(false);
            return PostAction::Remove;
        }
        if bytes == 0 {
            return PostAction::Remove;
        }
        len += bytes;
        if len < buf.len() && !buf[..len].contains(&b'\n') {
            return PostAction::Continue;
        }
        let value = match parse(&buf[..len]) {
            Some(Request::Action(action)) => {
                if state.popup_grab.as_ref().is_some_and(|g| !g.has_ended()) {
                    json!({"error":"popup owns keyboard focus"})
                } else {
                    json!({"applied":state.execute_action(action)})
                }
            }
            Some(Request::Desktop(query)) => {
                client.reply(state, Response::new(state.desktop_query(query)));
                return PostAction::Remove;
            }
            Some(Request::Subscribe) => {
                if !state.subscriptions.subscribe(client) {
                    client.reply(
                        state,
                        Response::line(json!({"error":"too many event streams"})),
                    );
                }
                return PostAction::Remove;
            }
            Some(_) if !state.direct_session() => json!({"error":"DRM session required"}),
            Some(Request::Drm(outputs)) => state.drm_query(outputs),
            Some(Request::Stats(_, _)) if busy.get() => json!({"error":"stats already pending"}),
            Some(Request::Stats(warm, duration)) => {
                let (deadline, connection) = client.registrations.get().expect("registered reader");
                let output = client.clone();
                let mut warming = !warm.is_zero();
                let delay = if warming { warm } else { duration };
                let timer =
                    state
                        .events
                        .insert_source(Timer::from_duration(delay), move |_, _, state| {
                            if warming {
                                warming = false;
                                state.start_stats();
                                return TimeoutAction::ToDuration(duration);
                            }
                            let report = state.finish_stats();
                            output.clients.busy.set(false);
                            state.events.remove(connection);
                            output.reply(state, Response::new(report));
                            TimeoutAction::Drop
                        });
                if let Ok(timer) = timer {
                    state.events.remove(deadline);
                    client.registrations.set(Some((timer, connection)));
                    measuring = true;
                    busy.set(true);
                    if warm.is_zero() {
                        state.start_stats();
                    }
                    return PostAction::Continue;
                }
                json!({"error":"cannot schedule measurement"})
            }
            None => json!({"error":"invalid request"}),
        };
        client.reply(state, Response::new(value));
        PostAction::Remove
    })
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum DesktopQuery {
    Windows,
    Workspaces,
    FocusedWindow,
}

enum Request {
    Action(Action),
    Desktop(DesktopQuery),
    Subscribe,
    Drm(bool),
    Stats(Duration, Duration),
}

fn parse_query(name: &str) -> Option<Request> {
    match name {
        "windows" => Some(Request::Desktop(DesktopQuery::Windows)),
        "workspaces" => Some(Request::Desktop(DesktopQuery::Workspaces)),
        "focused-window" => Some(Request::Desktop(DesktopQuery::FocusedWindow)),
        "drm" => Some(Request::Drm(false)),
        "outputs" => Some(Request::Drm(true)),
        _ => None,
    }
}

fn parse(buf: &[u8]) -> Option<Request> {
    let line = std::str::from_utf8(buf).ok()?.strip_suffix('\n')?;
    if line == "event-stream" {
        return Some(Request::Subscribe);
    }
    if let Some(action) = line.strip_prefix("action ") {
        // The final field of a tag request is a literal name, including spaces.
        let mut words = action.splitn(3, ' ');
        let name = words.next()?;
        let arg = words.next();
        let (second, wrap) = match (name, words.next()) {
            ("tag", label) => (label, None),
            (_, Some("--wrap")) => (None, Some(true)),
            (_, None) => (None, None),
            _ => return None,
        };
        return Action::parse(name, arg, second, wrap).map(Request::Action);
    }
    if let Some(times) = line.strip_prefix("stats ") {
        let (warm, duration) = times.split_once(' ')?;
        let warm = warm.parse::<u64>().ok()?;
        let duration = duration.parse::<u64>().ok()?;
        return (warm <= LIMIT && (1..=LIMIT).contains(&duration))
            .then(|| Request::Stats(Duration::from_millis(warm), Duration::from_millis(duration)));
    }
    parse_query(line)
}

fn millis(s: &str) -> Option<u64> {
    let (value, factor) = s
        .strip_suffix("ms")
        .map(|x| (x, 1))
        .or_else(|| s.strip_suffix('s').map(|x| (x, 1000)))?;
    value
        .parse::<u64>()
        .ok()?
        .checked_mul(factor)
        .filter(|v| *v <= LIMIT)
}

pub(crate) fn client(mut args: env::ArgsOs) -> Result<()> {
    let command = args.next().ok_or(HELP)?;
    let mut json_out = false;
    let request = match command.to_str() {
        Some("-h" | "--help") => {
            println!("{HELP}");
            return Ok(());
        }
        Some("action") => {
            let name = args.next().ok_or(HELP)?;
            let name = name.to_str().ok_or(HELP)?;
            let arg = args.next();
            let arg = match arg.as_deref() {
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
            Action::parse(name, arg, second, wrap).ok_or(HELP)?;
            match (arg, second) {
                (Some(arg), Some(label)) => format!("action {name} {arg} {label}"),
                (Some(arg), None) if wrap.is_some() => format!("action {name} {arg} --wrap"),
                (Some(arg), None) => format!("action {name} {arg}"),
                (None, _) => format!("action {name}"),
            }
        }
        Some("event-stream") => "event-stream".to_owned(),
        Some("query") => {
            let name = args.next().and_then(|v| v.into_string().ok()).ok_or(HELP)?;
            parse_query(&name).ok_or(HELP)?;
            name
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
            format!("stats {warm} {duration}")
        }
        _ => return Err(HELP.into()),
    };
    for arg in args {
        if arg != "--json" {
            return Err(HELP.into());
        }
        json_out = true;
    }
    let path = match env::var_os("NAGI_SOCKET") {
        Some(p) => PathBuf::from(p),
        None => socket_path(
            &env::var_os("WAYLAND_DISPLAY").ok_or("set NAGI_SOCKET or WAYLAND_DISPLAY")?,
        )?,
    };
    let mut stream = UnixStream::connect(path)?;
    writeln!(stream, "{request}")?;
    if request == "event-stream" {
        return subscriptions::follow(stream, json_out);
    }
    stream.set_read_timeout(Some(Duration::from_secs(125)))?;
    let value = response::read(stream)?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&value)?)
    } else {
        print_human(&value, 0)
    }
    Ok(())
}

fn print_human(value: &Value, depth: usize) {
    if let Some(map) = value.as_object() {
        for (key, v) in map {
            print!("{:depth$}{key}: ", "");
            if v.get("count").is_some() {
                for field in ["count", "min", "p50", "p95", "p99", "max", "dropped"] {
                    if let Some(x) = v.get(field) {
                        print!(" {field}={x}");
                    }
                }
                println!();
            } else if v.is_object() || v.get(0).is_some_and(Value::is_object) {
                println!();
                print_human(v, depth + 2);
            } else if let Some(s) = v.as_str().filter(|s| !s.chars().any(char::is_control)) {
                println!("{s}");
            } else {
                println!("{v}");
            }
        }
    } else if let Some(list) = value.as_array() {
        for (index, item) in list.iter().enumerate() {
            if index != 0 {
                println!();
            }
            print_human(item, depth)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_require_one_complete_name() {
        for (line, expected) in [
            ("windows\n", DesktopQuery::Windows),
            ("workspaces\n", DesktopQuery::Workspaces),
            ("focused-window\n", DesktopQuery::FocusedWindow),
        ] {
            assert!(matches!(parse(line.as_bytes()), Some(Request::Desktop(q)) if q == expected));
        }
        assert!(matches!(parse(b"drm\n"), Some(Request::Drm(false))));
        assert!(matches!(parse(b"outputs\n"), Some(Request::Drm(true))));
        for line in [
            "windows",
            "focused_window\n",
            "windows --json\n",
            "windows\ndrm\n",
        ] {
            assert!(parse(line.as_bytes()).is_none());
        }
    }

    #[test]
    fn workspace_numbers_are_unsigned_and_one_based() {
        use crate::layout::{Transfer, WorkspaceTarget};
        for (name, expected) in [
            ("focus-workspace", Transfer::Focus),
            ("move-window-to-workspace", Transfer::Window),
            ("move-column-to-workspace", Transfer::Column),
        ] {
            assert!(matches!(
                parse(format!("action {name} 12\n").as_bytes()),
                Some(Request::Action(Action::Workspace { target: WorkspaceTarget::Index(n), transfer })) if n.get() == 12 && transfer == expected
            ));
            for arg in ["", "0", "+1", "-1", "1%", "1 2", "18446744073709551616"] {
                assert!(parse(format!("action {name} {arg}\n").as_bytes()).is_none());
            }
        }
    }

    #[test]
    fn focus_window_requires_a_single_positive_decimal_id() {
        use crate::{action::WindowTarget, window::WindowId};
        assert!(matches!(
            parse(b"action focus-window 18446744073709551615\n"),
            Some(Request::Action(Action::FocusWindow(WindowTarget::Id(id)))) if id == WindowId::from_raw(u64::MAX)
        ));
        for arg in ["", "0", "+1", "-1", "2%", "1 2", "18446744073709551616"] {
            assert!(parse(format!("action focus-window {arg}\n").as_bytes()).is_none());
        }
    }

    #[test]
    fn tag_names_are_literal_and_cannot_inject_another_request() {
        use crate::window::TagAction;
        assert!(matches!(parse(b"action tag add two  words\n"),
            Some(Request::Action(Action::Tag(TagAction::Add(name)))) if name == "two  words".parse().unwrap()));
        for line in [
            "add",
            "add ",
            "clear now",
            "remove  padded",
            "toggle padded ",
            "toggle x\naction close-window",
            "toggle x\r",
            "add a\tb",
        ] {
            assert!(parse(format!("action tag {line}\n").as_bytes()).is_none());
        }
    }

    #[test]
    fn action_sizes_distinguish_absolute_values_from_deltas() {
        use crate::layout::Resize;
        for (arg, change) in [
            ("37%", Resize::WidthPercent(37)),
            ("+37%", Resize::WidthDelta(37)),
            ("-37%", Resize::WidthDelta(-37)),
            ("37", Resize::SetWidth(37)),
            ("+37", Resize::WidthPixels(37)),
            ("-37", Resize::WidthPixels(-37)),
        ] {
            assert!(
                matches!(parse(format!("action set-column-width {arg}\n").as_bytes()), Some(Request::Action(Action::Resize(value))) if value == change)
            );
        }
        for arg in [
            "-100001",
            "+0",
            "0%",
            "+0%",
            "101%",
            "100001",
            "800\naction close-window",
        ] {
            assert!(parse(format!("action set-window-height {arg}\n").as_bytes()).is_none());
        }
    }

    #[test]
    fn reject_excessive_times_instead_of_silently_shortening() {
        assert_eq!(millis("60s"), Some(60000));
        assert_eq!(millis("60001ms"), None);
        assert_eq!(millis("18446744073709551615s"), None);
    }
}
