use super::{Environment, SessionChild, application_env, configured_command};
use crate::{Nagi, Result};
use smithay::reexports::{
    calloop::timer::{TimeoutAction, Timer},
    rustix::io::{FdFlags, fcntl_setfd},
    wayland_server::backend::{ClientId, DisconnectReason},
};
use std::{
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    process::ExitStatus,
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

pub(crate) struct InputMethod {
    args: Vec<String>,
    environment: Environment,
    retries: u8,
    running: Option<Running>,
}

struct Running {
    fd: Weak<OwnedFd>,
    client: ClientId,
    since: Instant,
}

impl InputMethod {
    pub(super) fn pidfd(&self) -> Option<Rc<OwnedFd>> {
        self.running.as_ref()?.fd.upgrade()
    }

    pub(super) fn start(state: &mut Nagi, args: Vec<String>, environment: Environment) {
        let ime = Box::new(Self {
            args,
            environment,
            retries: 0,
            running: None,
        });
        ime.launch(state);
    }

    fn launch(mut self: Box<Self>, state: &mut Nagi) {
        if state.stopping {
            return;
        }
        match self.spawn(state) {
            Ok(running) => {
                self.running = Some(running);
                state.input_method = Some(self);
            }
            Err(error) => {
                eprintln!("nagi: launching input method {:?}: {error}", self.args[0]);
                self.retry(state);
            }
        }
    }

    fn spawn(&self, state: &mut Nagi) -> Result<Running> {
        let (socket, client) = state.input_method_socket()?;
        let mut command = configured_command(&self.args);
        application_env(&mut command, state, &self.environment)
            .env("WAYLAND_SOCKET", socket.as_raw_fd().to_string());
        // Only the forked child clears CLOEXEC, using async-signal-safe fcntl.
        unsafe {
            command.pre_exec(move || {
                fcntl_setfd(&socket, FdFlags::empty())?;
                Ok(())
            });
        }
        let fd = match SessionChild::managed(state, &mut command, Self::exited) {
            Ok(fd) => fd,
            Err(error) => {
                Self::revoke(state, client);
                return Err(error);
            }
        };
        Ok(Running {
            fd,
            client,
            since: Instant::now(),
        })
    }

    // A descendant may retain the socket even if registering the pidfd failed.
    fn revoke(state: &Nagi, client: ClientId) {
        state
            .display_handle
            .backend_handle()
            .kill_client(client, DisconnectReason::ConnectionClosed);
    }

    fn exited(state: &mut Nagi, status: std::io::Result<ExitStatus>) -> std::io::Result<()> {
        let mut ime = state.input_method.take().unwrap();
        let running = ime.running.take().unwrap();
        Self::revoke(state, running.client);
        let status = status?;
        if !status.success() {
            eprintln!("nagi: input method {:?} exited: {status}", ime.args[0]);
            if running.since.elapsed() >= Duration::from_secs(30) {
                ime.retries = 0;
            }
            ime.retry(state);
        }
        Ok(())
    }

    fn retry(mut self: Box<Self>, state: &mut Nagi) {
        if state.stopping {
            return;
        }
        if self.retries == 3 {
            eprintln!("nagi: input method restart limit reached");
            return;
        }
        let timer = Timer::from_duration(Duration::from_secs(1 << self.retries));
        self.retries += 1;
        match state.events.insert_source(timer, |_, _, state| {
            state.input_method.take().unwrap().launch(state);
            TimeoutAction::Drop
        }) {
            Ok(_) => state.input_method = Some(self),
            Err(error) => eprintln!("nagi: scheduling input method restart: {error}"),
        }
    }
}
