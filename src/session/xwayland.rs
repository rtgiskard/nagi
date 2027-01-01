use super::SessionChild;
use crate::config::Xwayland;
use crate::{Nagi, Result, session_env};
use smithay::reexports::{
    calloop::{
        Interest, Mode, PostAction, RegistrationToken,
        generic::Generic,
        timer::{TimeoutAction, Timer},
    },
    rustix::{
        event::{PollFd, PollFlags, poll},
        io::{FdFlags, fcntl_setfd},
        process::getuid,
    },
};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        linux::net::SocketAddrExt,
        unix::{
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
            net::{SocketAddr, UnixListener},
            process::CommandExt,
        },
    },
    process::{Command, Stdio},
    rc::{Rc, Weak},
    sync::Arc,
    time::Duration,
};

const DIRECTORY: &str = "/tmp/.X11-unix";

struct Unlink(String);

impl Drop for Unlink {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

enum Phase {
    Unarmed,
    Listening([RegistrationToken; 2]),
    Running(Weak<OwnedFd>),
}

pub(crate) struct Satellite {
    phase: Phase,
    listeners: [Arc<UnixListener>; 2],
    pub(super) display: String,
    _socket: Unlink,
    _lock: Unlink,
}

pub(super) fn available(state: &Nagi, policy: Xwayland) -> bool {
    if policy == Xwayland::Off {
        return false;
    }
    if let Err(error) = probe(state) {
        let missing = error
            .downcast_ref::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::NotFound);
        if policy == Xwayland::On || !missing {
            eprintln!("nagi: disabling xwayland-satellite: {error}");
        }
        return false;
    }
    if !std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).any(|dir| {
        let path = dir.join("Xwayland");
        path.is_file()
            && smithay::reexports::rustix::fs::access(
                &path,
                smithay::reexports::rustix::fs::Access::EXEC_OK,
            )
            .is_ok()
    }) {
        if policy == Xwayland::On {
            eprintln!("nagi: Xwayland not executable on PATH");
        }
        return false;
    }
    true
}

pub(super) fn setup(state: &mut Nagi) {
    match Satellite::bind() {
        Ok(satellite) => {
            satellite.arm(state);
            if let Some(active) = &state.xwayland {
                eprintln!("nagi: X11 {}", active.display);
            }
        }
        Err(error) => eprintln!("nagi: disabling X11: {error}"),
    }
}

fn command(state: &Nagi) -> Command {
    let mut cmd = Command::new("xwayland-satellite");
    session_env(&mut cmd, state)
        .env_remove("NOTIFY_SOCKET")
        .stdin(Stdio::null());
    cmd
}

fn probe(state: &Nagi) -> Result<()> {
    let mut child = SessionChild::<OwnedFd>::spawn(
        command(state)
            .args([":0", "--test-listenfd-support"])
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
        true,
    )?;
    let timeout = Duration::from_secs(1).try_into()?;
    if poll(&mut [PollFd::new(&child, PollFlags::IN)], Some(&timeout))? == 0 {
        return Err("capability probe timed out".into());
    }
    if !child.process.get_mut().wait()?.success() {
        return Err("requires -listenfd support".into());
    }
    Ok(())
}

impl Satellite {
    pub(super) fn pidfd(&self) -> Option<Rc<OwnedFd>> {
        match &self.phase {
            Phase::Running(fd) => fd.upgrade(),
            _ => None,
        }
    }

    fn bind() -> Result<Self> {
        match fs::DirBuilder::new().mode(0o1777).create(DIRECTORY) {
            Ok(()) => {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(DIRECTORY, fs::Permissions::from_mode(0o1777))?;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
        let dir = fs::symlink_metadata(DIRECTORY)?;
        if !dir.is_dir()
            || dir.mode() & 0o1777 != 0o1777
            || (dir.uid() != 0 && dir.uid() != getuid().as_raw())
        {
            return Err("unsafe /tmp/.X11-unix".into());
        }
        for n in 0..100 {
            match Self::reserve(n, format!("/tmp/.X{n}-lock"), format!("{DIRECTORY}/X{n}")) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::AlreadyExists | io::ErrorKind::AddrInUse
                    ) =>
                {
                    continue;
                }
                result => return Ok(result?),
            }
        }
        Err("no free X11 display".into())
    }

    fn reserve(n: u32, lock: String, path: String) -> io::Result<Self> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o444)
            .open(&lock)?;
        let lock = Unlink(lock);
        writeln!(file, "{:>10}", std::process::id())?;
        let abstract_socket =
            UnixListener::bind_addr(&SocketAddr::from_abstract_name(path.as_bytes())?)?;
        let socket = UnixListener::bind(&path)?;
        Ok(Self {
            phase: Phase::Unarmed,
            listeners: [Arc::new(socket), Arc::new(abstract_socket)],
            display: format!(":{n}"),
            _socket: Unlink(path),
            _lock: lock,
        })
    }

    fn arm(mut self, state: &mut Nagi) {
        let register = |socket: &Arc<UnixListener>| {
            state.events.insert_source(
                Generic::new(socket.clone(), Interest::READ, Mode::Level),
                |_, _, state| {
                    if state.stopping {
                        return Ok(PostAction::Remove);
                    }
                    let mut satellite = state.xwayland.take().unwrap();
                    let Phase::Listening(tokens) = satellite.phase else {
                        unreachable!()
                    };
                    for token in tokens {
                        state.events.remove(token);
                    }
                    match satellite.launch(state) {
                        Ok(()) => state.xwayland = Some(satellite),
                        Err(error) => {
                            eprintln!("nagi: starting xwayland-satellite: {error}");
                            satellite.recover(state);
                        }
                    }
                    Ok(PostAction::Remove)
                },
            )
        };
        let [first, second] = &self.listeners;
        match register(first).and_then(|a| {
            register(second)
                .map(|b| [a, b])
                .inspect_err(|_| state.events.remove(a))
        }) {
            Ok(tokens) => {
                self.phase = Phase::Listening(tokens);
                state.xwayland = Some(self);
            }
            Err(error) => eprintln!("nagi: disabling X11 listeners: {error}"),
        }
    }

    fn launch(&mut self, state: &Nagi) -> Result<()> {
        let mut cmd = command(state);
        cmd.arg(&self.display);
        for socket in &self.listeners {
            cmd.arg("-listenfd").arg(socket.as_raw_fd().to_string());
        }
        let sockets = self.listeners.clone();
        // Only clear CLOEXEC in the forked child. The listeners outlive spawn.
        unsafe {
            cmd.pre_exec(move || {
                for socket in &sockets {
                    fcntl_setfd(socket, FdFlags::empty())?;
                }
                Ok(())
            });
        }
        let fd = SessionChild::managed(state, &mut cmd, |state, status| {
            match status {
                Ok(status) => eprintln!("nagi: xwayland-satellite exited: {status}"),
                Err(error) => eprintln!("nagi: waiting for xwayland-satellite: {error}"),
            }
            state.xwayland.take().unwrap().recover(state);
            Ok(())
        })?;
        self.phase = Phase::Running(fd);
        Ok(())
    }

    fn recover(mut self, state: &mut Nagi) {
        let mut drained = false;
        match state
            .events
            .insert_source(Timer::immediate(), move |_, _, state| {
                if drained {
                    state.xwayland.take().unwrap().arm(state);
                    return TimeoutAction::Drop;
                }
                match state.xwayland.as_ref().unwrap().reject_pending() {
                    Ok(false) => TimeoutAction::ToDuration(Duration::ZERO),
                    Ok(true) => {
                        drained = true;
                        TimeoutAction::ToDuration(Duration::from_millis(400))
                    }
                    Err(error) => {
                        eprintln!("nagi: disabling X11 listeners: {error}");
                        state.xwayland = None;
                        TimeoutAction::Drop
                    }
                }
            }) {
            Ok(_) => {
                self.phase = Phase::Unarmed;
                state.xwayland = Some(self);
            }
            Err(e) => eprintln!("nagi: disabling X11 after recovery failure: {e}"),
        }
    }

    // Unaccepted requests stay readable even after a failed launch. Drop
    // them before rearming, with bounded work per event-loop dispatch.
    fn reject_pending(&self) -> io::Result<bool> {
        let mut drained = true;
        for socket in &self.listeners {
            socket.set_nonblocking(true)?;
            let mut remaining = 64;
            while remaining > 0 {
                match socket.accept() {
                    Ok(_) => remaining -= 1,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e),
                }
            }
            drained &= remaining > 0;
            socket.set_nonblocking(false)?;
        }
        Ok(drained)
    }
}

#[test]
fn occupied_path_rolls_back_only_our_reservation() {
    let path = format!(".nagi-x11-test-{}", std::process::id());
    let lock = format!("{path}.lock");
    let other = UnixListener::bind(&path).unwrap();
    let guard = Unlink(path.clone());
    let reserve = || Satellite::reserve(0, lock.clone(), path.clone());
    assert!(matches!(reserve(), Err(e) if e.kind() == io::ErrorKind::AddrInUse));
    assert!(!std::path::Path::new(&lock).exists());
    std::os::unix::net::UnixStream::connect(&path).unwrap();
    drop((other, guard));
    let owned = reserve().unwrap();
    assert!(matches!(reserve(), Err(e) if e.kind() == io::ErrorKind::AlreadyExists));
    drop(owned);
    assert!(!std::path::Path::new(&lock).exists());
    assert!(!std::path::Path::new(&path).exists());
}

#[test]
fn recovery_rejects_both_queues_and_keeps_the_display() {
    use std::{io::Read, os::unix::net::UnixStream};
    let path = format!(".nagi-recovery-test-{}", std::process::id());
    let satellite = Satellite::reserve(0, format!("{path}.lock"), path.clone()).unwrap();
    let addr = SocketAddr::from_abstract_name(path.as_bytes()).unwrap();
    let clients = [
        UnixStream::connect(&path).unwrap(),
        UnixStream::connect_addr(&addr).unwrap(),
    ];
    assert!(satellite.reject_pending().unwrap());
    for mut client in clients {
        client.set_nonblocking(true).unwrap();
        assert_eq!(client.read(&mut [0]).unwrap(), 0);
    }
    let mut next = UnixStream::connect(&path).unwrap();
    let (mut peer, _) = satellite.listeners[0].accept().unwrap();
    peer.write_all(b"x").unwrap();
    let mut reply = [0];
    next.read_exact(&mut reply).unwrap();
    assert_eq!(reply, *b"x");
}
