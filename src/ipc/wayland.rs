use crate::{
    Result,
    protocol::nagi_shell::client::{
        nagi_shell_v1::{self as shell, Capability, NagiShellV1},
        nagi_toplevel_v1::{self as toplevel, NagiToplevelV1},
        nagi_workspace_v1::{self as workspace, NagiWorkspaceV1},
    },
};
use smithay::reexports::rustix::{
    event::{PollFd, PollFlags, poll},
    io::Errno,
    net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with},
};
use std::{
    env, io,
    path::PathBuf,
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
    backend::WaylandError,
    event_created_child,
    protocol::{wl_callback, wl_registry},
};

const TIMEOUT: Duration = Duration::from_secs(2);

fn connection() -> Result<Connection> {
    if env::var_os("WAYLAND_SOCKET").is_some() {
        return Ok(Connection::connect_to_env()?);
    }
    let mut path = PathBuf::from(env::var_os("WAYLAND_DISPLAY").ok_or("set WAYLAND_DISPLAY")?);
    if !path.is_absolute() {
        let dir = env::var_os("XDG_RUNTIME_DIR").ok_or("XDG_RUNTIME_DIR is not set")?;
        path = PathBuf::from(dir).join(path);
        if !path.is_absolute() {
            return Err("XDG_RUNTIME_DIR must be absolute".into());
        }
    }
    // A full Unix listener backlog must not block before the first read deadline.
    let fd = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )?;
    connect(&fd, &SocketAddrUnix::new(path)?)?;
    Ok(Connection::from_socket(fd.into())?)
}

pub(super) struct Client<T> {
    shell: Option<NagiShellV1>,
    capabilities: Capability,
    changed: bool,
    pub(super) error: Option<&'static str>,
    pub(super) data: T,
}

impl<T: 'static> Client<T> {
    pub(super) fn connect(capability: Capability, data: T) -> Result<(Self, EventQueue<Self>)> {
        let conn = connection()?;
        let mut queue = conn.new_event_queue();
        let handle = queue.handle();
        conn.display().get_registry(&handle, ());
        conn.display().sync(&handle, ());
        let mut client = Self {
            shell: None,
            capabilities: Capability::empty(),
            changed: false,
            error: None,
            data,
        };
        client.wait(&mut queue, |client| client.changed)?;

        if !client.capabilities.contains(capability) {
            if capability.contains(Capability::Desktop)
                && client.capabilities.contains(Capability::Inspection)
            {
                return Err("desktop subscription limit reached".into());
            }
            if capability == Capability::Diagnostics {
                return Err("DRM session required".into());
            }
            return Err(format!("nagi_shell_v1 does not advertise {capability:?}").into());
        }
        Ok((client, queue))
    }

    pub(super) fn shell(&self) -> &NagiShellV1 {
        self.shell.as_ref().expect("done from bound shell")
    }

    // A single deadline covers the entire reply, even if unrelated shell
    // events keep arriving. Only an idle subscription may wait indefinitely.
    pub(super) fn wait(
        &mut self,
        queue: &mut EventQueue<Self>,
        ready: impl Fn(&Self) -> bool,
    ) -> Result<()> {
        self.wait_for(queue, Duration::ZERO, ready)
    }

    pub(super) fn wait_for(
        &mut self,
        queue: &mut EventQueue<Self>,
        measurement: Duration,
        ready: impl Fn(&Self) -> bool,
    ) -> Result<()> {
        let deadline = Instant::now() + TIMEOUT + measurement;
        loop {
            queue.dispatch_pending(self)?;
            queue.flush()?;
            self.check()?;
            if ready(self) {
                return Ok(());
            }
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or("timed out waiting for nagi_shell_v1")?;
            let Some(guard) = queue.prepare_read() else {
                continue;
            };
            let mut fds = [PollFd::new(queue, PollFlags::IN)];
            match poll(&mut fds, Some(&remaining.try_into()?)) {
                Ok(0) => return Err("timed out waiting for nagi_shell_v1".into()),
                Err(Errno::INTR) => continue,
                Err(err) => return Err(err.into()),
                Ok(_) => {}
            }
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(err) => return Err(err.into()),
            }
        }
    }

    pub(super) fn subscribe_desktop(&mut self, queue: &mut EventQueue<Self>) -> Result<()> {
        self.changed = false;
        self.shell().subscribe_desktop();
        self.wait(queue, |client| client.changed)
    }

    pub(super) fn next_batch(&mut self, queue: &mut EventQueue<Self>) -> Result<()> {
        while !self.changed {
            queue.blocking_dispatch(self)?;
            self.check()?;
        }
        self.changed = false;
        Ok(())
    }

    fn check(&self) -> Result<()> {
        match self.error {
            Some(msg) => Err(msg.into()),
            None => Ok(()),
        }
    }
}

impl<T: 'static> Dispatch<wl_registry::WlRegistry, ()> for Client<T> {
    fn event(
        client: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
            && interface == NagiShellV1::interface().name
            && client.shell.is_none()
        {
            if version != NagiShellV1::interface().version {
                client.error = Some("incompatible nagi_shell_v1 interface version");
                return;
            }
            client.shell = Some(registry.bind(name, version, handle, ()));
        }
    }
}

impl<T: 'static> Dispatch<wl_callback::WlCallback, ()> for Client<T> {
    fn event(
        client: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if client.shell.is_none() && client.error.is_none() {
            client.error = Some("cannot bind nagi_shell_v1: global not advertised");
        }
    }
}

impl<T: 'static> Dispatch<NagiShellV1, ()> for Client<T> {
    event_created_child!(Client<T>, NagiShellV1, [
        shell::EVT_WORKSPACE_OPCODE => (NagiWorkspaceV1, ()),
        shell::EVT_TOPLEVEL_OPCODE => (NagiToplevelV1, ()),
    ]);

    fn event(
        client: &mut Self,
        _: &NagiShellV1,
        event: shell::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            shell::Event::Capabilities { flags } => {
                client.capabilities = Capability::from_bits_retain(flags.into());
            }
            shell::Event::Done { .. } => client.changed = true,
            shell::Event::Finished => client.error = Some("nagi_shell_v1 subscription ended"),
            _ => {}
        }
    }
}

impl<T: 'static> Dispatch<NagiWorkspaceV1, ()> for Client<T> {
    fn event(
        _: &mut Self,
        workspace: &NagiWorkspaceV1,
        event: workspace::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, workspace::Event::Removed) {
            workspace.destroy();
        }
    }
}

impl<T: 'static> Dispatch<NagiToplevelV1, ()> for Client<T> {
    fn event(
        _: &mut Self,
        toplevel: &NagiToplevelV1,
        event: toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, toplevel::Event::Removed) {
            toplevel.destroy();
        }
    }
}
