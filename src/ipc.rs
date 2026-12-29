use crate::{Result, action::Action, state::Nagi};
use serde_json::{Value, json};
use smithay::reexports::calloop::{
    Interest, Mode, PostAction,
    generic::Generic,
    timer::{TimeoutAction, Timer},
};
use std::{
    cell::Cell,
    env,
    ffi::OsStr,
    fs,
    io::{self, Read, Write},
    os::unix::{
        fs::{FileTypeExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    rc::Rc,
    time::Duration,
};

const HELP: &str = "Usage: nagi msg action NAME [ARGUMENT] [--json]
       nagi msg query drm|outputs [--json]
       nagi msg stats [--warmup TIME] [--duration TIME] [--json]
Actions:
  close-window | center-column | expand-column
  focus-column | move-column | consume-or-expel    left|right
  focus-window                                    up|down
  move-window                                     up|down
  focus-layer toggle | focus-floating next
  focus-workspace | move-window-to-workspace | move-column-to-workspace  up|down
  set-floating | set-fullscreen | set-maximized | set-column-full-width  on|off|toggle
  set-column-width | set-window-height            SIZE|next|previous|reset
SIZE: logical pixels or percentage; a leading + or - makes a relative change.
DRM only: query and stats. TIME is an integer with ms or s suffix, up to 60s. Default: 0s warmup, 5s measurement.";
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

struct Connection(Rc<Clients>);

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.connected.set(self.0.connected.get() - 1);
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
            if clients.connected.get() < 16 {
                clients.connected.set(clients.connected.get() + 1);
                if let Err(err) = serve(state, stream, Connection(clients.clone())) {
                    eprintln!("nagi: IPC: {err}");
                }
            }
            Ok(PostAction::Continue)
        },
    )?;
    Ok(())
}

// One bounded request and one small reply per connection. Never wait for a
// reader: if it cannot accept the reply, close the connection instead.
fn reply(mut stream: &UnixStream, value: Value) {
    let _ = stream.write_all(value.to_string().as_bytes());
}

// Once the request is complete, keep the read source for disconnects only.
// Either that source or the deadline retires both registrations.
fn serve(state: &Nagi, stream: UnixStream, client: Connection) -> Result<()> {
    stream.set_nonblocking(true)?;
    let stream = Rc::new(stream);
    let mut buf = [0; 256];
    let mut len = 0;
    let mut measuring = false;
    let registrations = Rc::new(Cell::new(None));
    let tokens = registrations.clone();
    let reader = stream.clone();
    let connection = state.events.insert_source(
        Generic::new(stream, Interest::READ, Mode::Level),
        move |_, _, state| {
            let busy = &client.0.busy;
            let mut socket = &*reader;
            let bytes = match socket.read(&mut buf[len..]) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(PostAction::Continue),
                Err(_) => 0,
                Ok(n) => n,
            };
            len += bytes;
            if !measuring && bytes != 0 && len < buf.len() && !buf[..len].contains(&b'\n') {
                return Ok(PostAction::Continue);
            }
            let (timer, connection) = tokens.take().expect("registered connection");
            state.events.remove(timer);
            if measuring {
                state.cancel_stats();
                busy.set(false);
            } else if bytes != 0 {
                match parse(&buf[..len]) {
                    Some(Request::Action(action)) => {
                        if state.popup_grab.as_ref().is_some_and(|g| !g.has_ended()) {
                            reply(socket, json!({"error":"popup owns keyboard focus"}));
                        } else {
                            let applied = state.execute_action(action);
                            reply(socket, json!({"applied":applied}));
                        }
                    }
                    Some(_) if !state.direct_session() => {
                        reply(socket, json!({"error":"DRM session required"}))
                    }
                    Some(Request::Query(outputs)) => reply(socket, state.drm_query(outputs)),
                    Some(Request::Stats(_, _)) if busy.get() => {
                        reply(socket, json!({"error":"stats already pending"}))
                    }
                    Some(Request::Stats(warm, duration)) => {
                        let clients = client.0.clone();
                        let output = reader.clone();
                        let mut warming = !warm.is_zero();
                        let delay = if warming { warm } else { duration };
                        let timer = state.events.insert_source(
                            Timer::from_duration(delay),
                            move |_, _, state| {
                                if warming {
                                    warming = false;
                                    state.start_stats();
                                    return TimeoutAction::ToDuration(duration);
                                }
                                reply(&output, state.finish_stats());
                                clients.busy.set(false);
                                state.events.remove(connection);
                                TimeoutAction::Drop
                            },
                        );
                        if let Ok(timer) = timer {
                            tokens.set(Some((timer, connection)));
                            measuring = true;
                            busy.set(true);
                            if warm.is_zero() {
                                state.start_stats();
                            }
                            return Ok(PostAction::Continue);
                        }
                        reply(socket, json!({"error":"cannot schedule measurement"}));
                    }
                    None => reply(socket, json!({"error":"invalid request"})),
                }
            }
            Ok(PostAction::Remove)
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
    registrations.set(Some((timer, connection)));
    Ok(())
}

enum Request {
    Action(Action),
    Query(bool),
    Stats(Duration, Duration),
}

fn parse(buf: &[u8]) -> Option<Request> {
    let line = std::str::from_utf8(buf).ok()?.strip_suffix('\n')?;
    match line {
        "drm" => Some(Request::Query(false)),
        "outputs" => Some(Request::Query(true)),
        _ if line.starts_with("action ") => {
            let action = line.strip_prefix("action ")?;
            let (name, arg) = action
                .split_once(' ')
                .map_or((action, None), |(name, arg)| (name, Some(arg)));
            Action::parse(name, arg).map(Request::Action)
        }
        _ => {
            let (warm, duration) = line.strip_prefix("stats ")?.split_once(' ')?;
            let warm = warm.parse::<u64>().ok()?;
            let duration = duration.parse::<u64>().ok()?;
            (warm <= LIMIT && (1..=LIMIT).contains(&duration)).then(|| {
                Request::Stats(Duration::from_millis(warm), Duration::from_millis(duration))
            })
        }
    }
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
            Action::parse(name, arg).ok_or(HELP)?;
            match arg {
                Some(arg) => format!("action {name} {arg}"),
                None => format!("action {name}"),
            }
        }
        Some("query") => match args.next().as_deref().and_then(OsStr::to_str) {
            Some(q @ ("drm" | "outputs")) => q.to_owned(),
            _ => return Err(HELP.into()),
        },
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
    stream.set_read_timeout(Some(Duration::from_secs(125)))?;
    writeln!(stream, "{request}")?;
    let mut response = Vec::new();
    stream.take(65536).read_to_end(&mut response)?;
    let value: Value = serde_json::from_slice(&response)?;
    if let Some(error) = value["error"].as_str() {
        return Err(error.into());
    }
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
            } else if let Some(s) = v.as_str() {
                println!("{s}");
            } else {
                println!("{v}");
            }
        }
    } else if let Some(list) = value.as_array() {
        for item in list {
            print_human(item, depth)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
