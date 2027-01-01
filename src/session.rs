mod input_method;
pub(crate) use input_method::InputMethod;
#[cfg(feature = "xwayland")]
pub(crate) mod xwayland;

use crate::{Nagi, Result, backend, config, finish_dispatch, session_env, stop};
use signal_hook::{
    consts::{SIGHUP, SIGINT, SIGTERM},
    low_level::{pipe, unregister},
};
use smithay::reexports::{
    calloop::{EventLoop, Interest, LoopHandle, Mode, PostAction, generic::Generic},
    rustix::{
        event::{PollFd, PollFlags, poll},
        io::Errno,
        process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal},
    },
};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    io::Read,
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::net::UnixStream,
    },
    process::{Child, Command, Stdio},
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

pub(crate) fn configured_command(args: &[String]) -> Command {
    let mut command = Command::new(&args[0]);
    command.args(&args[1..]).stdin(Stdio::null());
    command
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DesktopSession {
    AdHoc,
    Starting,
    Importing,
    Imported,
    StartingTarget,
    TargetRequested,
    WithoutTarget,
}

fn target_command(action: &str) -> Command {
    let mut command = Command::new("systemctl");
    command.stdin(Stdio::null()).arg("--user");
    if action == "start" {
        command.arg("--no-block");
    }
    command.args([action, "nagi-session.target"]);
    command
}

fn display_env<'a>(command: &'a mut Command, state: &Nagi) -> &'a mut Command {
    session_env(command, state);
    if state.desktop_session != DesktopSession::AdHoc {
        command
            .env("XDG_CURRENT_DESKTOP", "nagi")
            .env("XDG_SESSION_DESKTOP", "nagi")
            .env("XDG_SESSION_TYPE", "wayland");
    }
    #[cfg(feature = "xwayland")]
    if let Some(satellite) = &state.xwayland {
        command.env("DISPLAY", &satellite.display);
    }
    command
}

// Startup and its trusted input method keep the same environment even if
// SIGHUP replaces the one used for subsequent shortcut launches.
pub(crate) type Environment = Rc<BTreeMap<String, String>>;

fn application_env<'a>(
    command: &'a mut Command,
    state: &Nagi,
    environment: &BTreeMap<String, String>,
) -> &'a mut Command {
    display_env(command.envs(environment), state);
    command.env("XCURSOR_SIZE", state.cursor_config.size.to_string());
    if let Some(theme) = &state.cursor_config.theme {
        command.env("XCURSOR_THEME", theme);
    }
    command
}

fn activation_command(state: &Nagi) -> Command {
    // Import only display identity, never user-configured application secrets.
    // --systemd also updates a user manager when present on this bus.
    let mut command = Command::new("dbus-update-activation-environment");
    display_env(&mut command, state).stdin(Stdio::null()).args([
        "--systemd",
        "WAYLAND_DISPLAY",
        "XDG_CURRENT_DESKTOP",
        "XDG_SESSION_DESKTOP",
        "XDG_SESSION_TYPE",
    ]);
    #[cfg(feature = "xwayland")]
    if state.xwayland.is_some() {
        command.arg("DISPLAY");
    }
    command
}

pub(crate) fn run(
    events: &mut EventLoop<'static, Nagi>,
    state: &mut Nagi,
    config: config::RuntimeConfig,
    command: Option<Command>,
    desktop_session: bool,
) -> Result<()> {
    let startup = config.startup;
    #[cfg(feature = "xwayland")]
    let xwayland = xwayland::available(state, config.xwayland);
    if desktop_session {
        state.desktop_session = DesktopSession::Starting;
    }
    backend::init(events, state, false, config.backend)?;
    let mut session = Session::new(state, startup, command)?;
    #[cfg(feature = "xwayland")]
    if xwayland {
        xwayland::setup(state);
    }
    let result = session.dispatch(events, state);
    session.shutdown(state);
    result
}

struct PendingStartup {
    startup: config::Startup,
    command: Option<Command>,
    environment: Environment,
}

// Event sources own the pidfds. Exited programs leave no open fd behind.
struct Session {
    children: Vec<Weak<OwnedFd>>,
    pending: Option<PendingStartup>,
    signals: [signal_hook::SigId; 3],
}

impl Session {
    fn new(state: &Nagi, startup: config::Startup, command: Option<Command>) -> Result<Self> {
        // Wake calloop without blocking signals in threads or exec'd children.
        let (read, write) = UnixStream::pair()?;
        state.events.insert_source(
            Generic::new(read, Interest::READ, Mode::Level),
            |_, _, state| {
                state.request_exit();
                Ok(PostAction::Disable)
            },
        )?;
        let (reload_read, reload_write) = UnixStream::pair()?;
        let term = pipe::register(SIGTERM, write.try_clone()?)?;
        let interrupt = pipe::register(SIGINT, write).inspect_err(|_| {
            unregister(term);
        })?;
        state
            .events
            .insert_source(
                Generic::new(reload_read, Interest::READ, Mode::Level),
                |_, stream, state| {
                    let mut signal = [0; 64];
                    if (&**stream).read(&mut signal)? == 0 {
                        return Ok(PostAction::Remove);
                    }
                    if let Err(error) = crate::reload::apply(state) {
                        eprintln!("nagi: configuration reload rejected: {error}");
                    }
                    Ok(PostAction::Continue)
                },
            )
            .inspect_err(|_| {
                unregister(term);
                unregister(interrupt);
            })?;
        let reload = pipe::register(SIGHUP, reload_write).inspect_err(|_| {
            unregister(term);
            unregister(interrupt);
        })?;
        Ok(Self {
            children: Vec::new(),
            pending: Some(PendingStartup {
                startup,
                command,
                environment: state.environment.clone(),
            }),
            signals: [term, interrupt, reload],
        })
    }

    fn dispatch(&mut self, events: &mut EventLoop<Nagi>, state: &mut Nagi) -> Result<()> {
        self.start_when_ready(state)?;
        events.run(None, state, |state| {
            finish_dispatch(state);
            if let Err(error) = self.start_when_ready(state) {
                state.fail(error);
            }
        })?;
        state.failure.take().map_or(Ok(()), Err)
    }

    fn start_when_ready(&mut self, state: &mut Nagi) -> Result<()> {
        // libseat may activate asynchronously. Consume the whole batch once,
        // after initial scanout and IPC setup, never on a later VT resume.
        if self.pending.is_none()
            || state.stopping
            || matches!(&state.backend, Some(crate::backend::Backend::Drm(d)) if !d.has_scanout())
        {
            return Ok(());
        }
        // Wait for the manager to accept the start request, not for services
        // (which can themselves need a running Wayland client) to become ready.
        use DesktopSession::*;
        let step = match state.desktop_session {
            Importing | StartingTarget => return Ok(()),
            Starting => Some((activation_command(state), Importing)),
            Imported => Some((target_command("start"), StartingTarget)),
            AdHoc | TargetRequested | WithoutTarget => None,
        };
        if let Some((mut command, pending)) = step {
            match SessionChild::managed(state, &mut command, |state, status| {
                let status = status?;
                state.desktop_session = match state.desktop_session {
                    Importing if status.success() => Imported,
                    StartingTarget if status.success() => TargetRequested,
                    Importing => {
                        eprintln!("nagi: importing desktop environment failed ({status})");
                        WithoutTarget
                    }
                    StartingTarget => {
                        eprintln!("nagi: starting nagi-session.target failed ({status})");
                        WithoutTarget
                    }
                    _ => unreachable!(),
                };
                Ok(())
            }) {
                Ok(fd) => {
                    self.children.push(fd);
                    state.desktop_session = pending;
                    return Ok(());
                }
                Err(error) => {
                    let program = command.get_program().to_string_lossy();
                    eprintln!("nagi: cannot run {program}: {error}");
                    state.desktop_session = WithoutTarget;
                }
            }
        }
        let PendingStartup {
            startup,
            command,
            environment,
        } = self.pending.take().unwrap();
        if let Some(args) = startup.input_method {
            InputMethod::start(state, args, environment.clone());
        }
        self.children
            .reserve(startup.programs.len() + usize::from(command.is_some()));
        let mut launch = |mut command: Command| -> Result<()> {
            application_env(&mut command, state, &environment);
            let fd = SessionChild::managed(state, &mut command, |_, status| status.map(drop))?;
            self.children.push(fd);
            Ok(())
        };
        for args in startup.programs {
            if let Err(error) = launch(configured_command(&args)) {
                eprintln!("nagi: launching startup command {:?}: {error}", args[0]);
            }
        }
        if let Some(command) = command {
            launch(command)?;
        }
        Ok(())
    }

    fn shutdown(self, state: &Nagi) {
        // Notify everyone before waiting. Event source teardown reaps survivors.
        let live = || {
            let children = self
                .children
                .iter()
                .filter_map(Weak::upgrade)
                .chain(state.input_method.as_ref().and_then(|ime| ime.pidfd()));
            #[cfg(feature = "xwayland")]
            let children = children.chain(state.xwayland.as_ref().and_then(|s| s.pidfd()));
            children
        };
        for fd in live() {
            if let Err(error) = pidfd_send_signal(&fd, Signal::TERM)
                && error != Errno::SRCH
            {
                eprintln!("nagi: terminating session child: {error}");
            }
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        for fd in live() {
            wait_until(&fd, deadline);
        }
        // A start interrupted before its pidfd callback may already be queued.
        if matches!(
            state.desktop_session,
            DesktopSession::StartingTarget | DesktopSession::TargetRequested
        ) && let Err(error) = stop_target()
        {
            eprintln!("nagi: stopping nagi-session.target failed: {error}");
        }
        for id in self.signals {
            unregister(id);
        }
    }
}

fn wait_until(fd: &OwnedFd, deadline: Instant) {
    let mut wait = [PollFd::new(fd, PollFlags::IN)];
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let timeout = remaining.try_into().unwrap();
        if poll(&mut wait, Some(&timeout)) != Err(Errno::INTR) {
            break;
        }
    }
}

fn stop_target() -> Result<()> {
    let mut child = SessionChild::<OwnedFd>::spawn(&mut target_command("stop"), true)?;
    wait_until(&child.fd, Instant::now() + Duration::from_secs(1));
    match child.process.get_mut().try_wait()? {
        Some(status) if status.success() => Ok(()),
        Some(status) => Err(status.to_string().into()),
        None => Err("systemctl timed out".into()),
    }
}

impl Nagi {
    pub(crate) fn request_exit(&mut self) {
        self.stopping = true;
        self.loop_signal.stop();
    }

    pub(crate) fn launch_application(&mut self, command: &mut Command) -> Result<()> {
        let grant = self.shortcut_activation();
        application_env(command, self, &self.environment)
            .env("XDG_ACTIVATION_TOKEN", grant.as_str());
        // Shortcut applications may have unsaved work or outlive the session.
        let result = SessionChild::<OwnedFd>::spawn(command, false)
            .and_then(|child| child.watch(&self.events, |_, status| status.map(drop)));
        if let Err(error) = result {
            self.activation.remove_token(&grant);
            return Err(error);
        }
        self.input_trigger = Some(crate::input::InputTrigger::Shortcut(grant));
        Ok(())
    }
}

struct SessionChild<F = OwnedFd> {
    fd: F,
    process: RefCell<Child>,
    kill_on_drop: bool,
}

impl<F: AsFd> AsFd for SessionChild<F> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

type OnExit = fn(&mut Nagi, std::io::Result<std::process::ExitStatus>) -> std::io::Result<()>;

impl SessionChild<Rc<OwnedFd>> {
    fn managed(state: &Nagi, command: &mut Command, on_exit: OnExit) -> Result<Weak<OwnedFd>> {
        let child = Self::spawn(command, true)?;
        let fd = Rc::downgrade(&child.fd);
        child.watch(&state.events, on_exit)?;
        Ok(fd)
    }
}

impl<F: AsFd + From<OwnedFd> + 'static> SessionChild<F> {
    fn spawn(command: &mut Command, kill_on_drop: bool) -> Result<Self> {
        let mut process = command.spawn()?;
        let fd = pidfd_open(Pid::from_child(&process), PidfdFlags::empty()).inspect_err(|_| {
            let _ = stop(&mut process);
        })?;
        Ok(Self {
            fd: fd.into(),
            process: RefCell::new(process),
            kill_on_drop,
        })
    }

    fn watch(self, events: &LoopHandle<'static, Nagi>, on_exit: OnExit) -> Result<()> {
        events
            .insert_source(
                Generic::new(self, Interest::READ, Mode::Level),
                move |_, child, state| {
                    let status = child.process.borrow_mut().wait();
                    on_exit(state, status)?;
                    Ok(PostAction::Remove)
                },
            )
            .map_err(|error| {
                // Even a shortcut launch needs rollback until the loop owns it.
                let mut child = error.inserted.unwrap();
                child.kill_on_drop = true;
                error.error
            })?;
        Ok(())
    }
}

#[test]
fn registration_failure_reaps_even_an_independent_child() {
    use smithay::reexports::rustix::process::{WaitOptions, waitpid};
    let events = EventLoop::<Nagi>::try_new().unwrap().handle();
    let child = SessionChild::<Rc<OwnedFd>>::spawn(Command::new("sleep").arg("60"), false).unwrap();
    let pid = Pid::from_child(&child.process.borrow());
    // Duplicate registration of the same pidfd must fail on Linux.
    events
        .insert_source(
            Generic::new(child.fd.clone(), Interest::READ, Mode::Level),
            |_, _, _| Ok(PostAction::Remove),
        )
        .unwrap();
    assert!(child.watch(&events, |_, status| status.map(drop)).is_err());
    assert!(matches!(
        waitpid(Some(pid), WaitOptions::NOHANG),
        Err(Errno::CHILD)
    ));
}
impl<F> Drop for SessionChild<F> {
    fn drop(&mut self) {
        if self.kill_on_drop
            && let Err(error) = stop(self.process.get_mut())
        {
            eprintln!("nagi: stopping session child: {error}");
        }
    }
}
