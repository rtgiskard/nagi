use crate::{Nagi, Result, session_env, stop};
use signal_hook::{
    consts::{SIGINT, SIGTERM},
    low_level::{pipe, unregister},
};
use smithay::reexports::{
    calloop::{Interest, Mode, PostAction, generic::Generic},
    rustix::{
        event::{PollFd, PollFlags, poll},
        io::{Errno, FdFlags, fcntl_setfd},
        process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal},
    },
};
use std::{
    cell::Cell,
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Child, Command, Stdio},
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

pub(crate) fn configured_command(args: &[String]) -> Command {
    let mut command = Command::new(&args[0]);
    command
        .args(&args[1..])
        .stdin(Stdio::null())
        .env_remove("DISPLAY");
    command
}

pub(crate) struct Startup {
    input_method: Option<Vec<String>>,
    programs: Vec<Vec<String>>,
    command: Option<Command>,
}

impl Startup {
    pub(crate) fn take(config: &mut crate::config::Config, command: Option<Command>) -> Self {
        let startup = std::mem::take(&mut config.startup);
        Self {
            input_method: startup.input_method,
            programs: startup.programs,
            command,
        }
    }
}

// The event source owns each pidfd until it reaps the process. The shutdown
// list is bounded by the startup batch and never pins an exited child's fd.
pub(crate) struct Session {
    children: Vec<Weak<OwnedFd>>,
    pending: Option<Startup>,
    stopping: Rc<Cell<bool>>,
    signals: [signal_hook::SigId; 2],
}

impl Session {
    pub(crate) fn new(state: &Nagi, startup: Startup) -> Result<Self> {
        // Wake calloop without blocking signals in threads or exec'd children.
        let (read, write) = UnixStream::pair()?;
        let stopping = Rc::new(Cell::new(false));
        let cancel = stopping.clone();
        state.events.insert_source(
            Generic::new(read, Interest::READ, Mode::Level),
            move |_, _, state| {
                cancel.set(true);
                state.loop_signal.stop();
                Ok(PostAction::Disable)
            },
        )?;
        let term = pipe::register(SIGTERM, write.try_clone()?)?;
        let interrupt = pipe::register(SIGINT, write).inspect_err(|_| {
            unregister(term);
        })?;
        Ok(Self {
            children: Vec::new(),
            pending: Some(startup),
            stopping,
            signals: [term, interrupt],
        })
    }

    pub(crate) fn start_when_ready(&mut self, state: &mut Nagi) -> Result<()> {
        // libseat may activate asynchronously. Consume the whole batch once,
        // after initial scanout and IPC setup, never on a later VT resume.
        if self.pending.is_none()
            || self.stopping.get()
            || state.failure.is_some()
            || matches!(&state.backend, Some(crate::backend::Backend::Drm(d)) if !d.has_scanout())
        {
            return Ok(());
        }
        let Some(Startup {
            input_method,
            programs,
            command,
        }) = self.pending.take()
        else {
            return Ok(());
        };
        self.children.reserve(
            programs.len() + usize::from(input_method.is_some()) + usize::from(command.is_some()),
        );
        if let Some(args) = input_method
            && let Err(error) = self.launch_input_method(state, &args)
        {
            eprintln!("nagi: launching input method {:?}: {error}", args[0]);
        }
        for args in programs {
            if let Err(error) = self.launch(state, &mut configured_command(&args)) {
                eprintln!("nagi: launching startup command {:?}: {error}", args[0]);
            }
        }
        if let Some(mut cmd) = command {
            self.launch(state, &mut cmd)?;
        }
        Ok(())
    }

    fn launch_input_method(&mut self, state: &mut Nagi, args: &[String]) -> Result<()> {
        let socket = state.input_method_socket()?;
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
        self.track(state, &mut command)
    }

    fn launch(&mut self, state: &Nagi, command: &mut Command) -> Result<()> {
        self.track(state, command.env_remove("WAYLAND_SOCKET"))
    }

    fn track(&mut self, state: &Nagi, command: &mut Command) -> Result<()> {
        let (child, fd) = SessionChild::spawn(state, session_env(command, state))?;
        let fd = Rc::new(fd);
        let weak = Rc::downgrade(&fd);
        child.watch(state, fd)?;
        self.children.push(weak);
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Notify everyone before waiting. No Wayland/IPC dispatch or new
        // launches during shutdown. Event source teardown reaps survivors.
        let live = || self.children.iter().filter_map(Weak::upgrade);
        for fd in live() {
            if let Err(error) = pidfd_send_signal(&fd, Signal::TERM)
                && error != Errno::SRCH
            {
                eprintln!("nagi: terminating startup command: {error}");
            }
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        for fd in live() {
            let mut wait = [PollFd::new(&fd, PollFlags::IN)];
            while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
                let timeout = remaining.try_into().unwrap();
                if poll(&mut wait, Some(&timeout)) != Err(Errno::INTR) {
                    break;
                }
            }
        }
        for id in self.signals {
            unregister(id);
        }
    }
}

impl Nagi {
    pub(crate) fn launch_application(&mut self, command: &mut Command) -> Result<()> {
        let grant = self.shortcut_activation();
        session_env(command, self)
            .env_remove("WAYLAND_SOCKET")
            .env("XDG_ACTIVATION_TOKEN", grant.as_str());
        let (mut child, fd) = match SessionChild::spawn(self, command) {
            Ok(result) => result,
            Err(error) => {
                self.activation.remove_token(&grant);
                return Err(error);
            }
        };
        self.input_trigger = Some(crate::input::InputTrigger::Shortcut(grant));
        // The user may have unsaved work or outlive the Wayland connection.
        child.startup = false;
        child.watch(self, fd)
    }
}

struct SessionChild {
    process: Child,
    startup: bool,
}

impl SessionChild {
    fn spawn(state: &Nagi, command: &mut Command) -> Result<(Self, OwnedFd)> {
        command.envs(&state.environment);
        command.env("XCURSOR_SIZE", state.cursor_config.size.to_string());
        if let Some(theme) = &state.cursor_config.theme {
            command.env("XCURSOR_THEME", theme);
        }
        let child = Self {
            process: command.spawn()?,
            startup: true,
        };
        let fd = pidfd_open(Pid::from_child(&child.process), PidfdFlags::empty())?;
        Ok((child, fd))
    }

    fn watch(mut self, state: &Nagi, fd: impl AsFd + 'static) -> Result<()> {
        state.events.insert_source(
            Generic::new(fd, Interest::READ, Mode::Level),
            move |_, _, _| {
                self.process.wait()?;
                Ok(PostAction::Remove)
            },
        )?;
        Ok(())
    }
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
