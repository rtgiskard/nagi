use crate::{
    config::Config,
    layout::{Transfer, WorkspaceTarget},
    protocol::ClientState,
    state::Nagi,
    window::WindowId,
};
use smithay::reexports::calloop::EventLoop;
use std::{os::unix::net::UnixStream, sync::Arc};
use wayland_client::{
    self, Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop,
    event_created_child,
    protocol::{wl_callback, wl_output, wl_registry},
};
use wayland_server::{Client, Display, Resource};

use super::__interfaces::*;
wayland_scanner::generate_client_code!("protocol/nagi-shell-v1.xml");
use nagi_control_v1::{self as control, NagiControlV1, Status};
use nagi_shell_v1::{self as shell, NagiShellV1};
use nagi_workspace_v1::{self as workspace, NagiWorkspaceV1};

#[derive(Debug, PartialEq)]
enum Event {
    Capabilities,
    Workspace,
    Id(String),
    Name(String),
    Index(i32),
    State(workspace::State),
    NoFocus,
    Done(u32),
    Result(u32, Status),
    ControlRemoved,
    Removed,
    Finished,
}

#[derive(Default)]
struct Peer {
    shell: Option<NagiShellV1>,
    workspace: Option<NagiWorkspaceV1>,
    events: Vec<Event>,
}

delegate_noop!(Peer: ignore wl_callback::WlCallback);

impl Dispatch<wl_registry::WlRegistry, ()> for Peer {
    fn event(
        peer: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, ..
        } = event
            && interface == NagiShellV1::interface().name
        {
            peer.shell = Some(registry.bind(name, 1, queue, ()));
        }
    }
}

impl Dispatch<NagiShellV1, ()> for Peer {
    event_created_child!(Peer, NagiShellV1, [
        shell::EVT_WORKSPACE_OPCODE => (NagiWorkspaceV1, ()),
    ]);

    fn event(
        peer: &mut Self,
        _: &NagiShellV1,
        event: shell::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        peer.events.push(match event {
            shell::Event::Capabilities {
                flags: WEnum::Value(flags),
            } => {
                assert!(flags.contains(shell::Capability::Workspaces | shell::Capability::Focus));
                assert!(flags.contains(shell::Capability::Control));
                assert!(!flags.contains(shell::Capability::Overview));
                Event::Capabilities
            }
            shell::Event::Workspace { workspace } => {
                assert!(peer.workspace.replace(workspace).is_none());
                Event::Workspace
            }
            shell::Event::Focus { toplevel: None } => Event::NoFocus,
            shell::Event::Done { serial } => Event::Done(serial),
            shell::Event::Finished => Event::Finished,
            other => panic!("unexpected shell event {other:?}"),
        });
    }
}

impl Dispatch<NagiControlV1, ()> for Peer {
    fn event(
        peer: &mut Self,
        _: &NagiControlV1,
        event: control::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        peer.events.push(match event {
            control::Event::Result {
                serial,
                status: WEnum::Value(status),
            } => Event::Result(serial, status),
            control::Event::Removed => Event::ControlRemoved,
            other => panic!("unexpected control event {other:?}"),
        });
    }
}

impl Dispatch<NagiWorkspaceV1, ()> for Peer {
    fn event(
        peer: &mut Self,
        resource: &NagiWorkspaceV1,
        event: workspace::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        assert_eq!(peer.workspace.as_ref(), Some(resource));
        peer.events.push(match event {
            workspace::Event::Id { identifier } => Event::Id(identifier),
            workspace::Event::Name { name } => Event::Name(name),
            workspace::Event::Index { index } => Event::Index(index),
            workspace::Event::State {
                flags: WEnum::Value(flags),
            } => Event::State(flags),
            workspace::Event::Removed => Event::Removed,
            other => panic!("unexpected workspace event {other:?}"),
        });
    }
}

struct Session {
    display: Display<Nagi>,
    client: Client,
    connection: Connection,
    queue: EventQueue<Peer>,
    peer: Peer,
}

impl Session {
    fn sync(&mut self, nagi: &mut Nagi) -> Vec<Event> {
        self.connection.display().sync(&self.queue.handle(), ());
        self.connection.flush().unwrap();
        self.display.dispatch_clients(nagi).unwrap();
        nagi.publish_shell();
        self.display.flush_clients().unwrap();
        self.queue.prepare_read().unwrap().read().unwrap();
        self.queue.dispatch_pending(&mut self.peer).unwrap();
        std::mem::take(&mut self.peer.events)
    }
}

fn setup() -> (Nagi, Session) {
    let display = Display::<Nagi>::new().unwrap();
    let mut handle = display.handle();
    let events = EventLoop::try_new().unwrap();
    let mut nagi = Nagi::with_display(
        &events,
        handle.clone(),
        Default::default(),
        &mut Config::default(),
    )
    .unwrap();
    let (server, socket) = UnixStream::pair().unwrap();
    let client = handle
        .insert_client(server, Arc::new(ClientState::default()))
        .unwrap();
    let connection = Connection::from_socket(socket).unwrap();
    let queue = connection.new_event_queue();
    let _registry = connection.display().get_registry(&queue.handle(), ());
    let mut session = Session {
        display,
        client,
        connection,
        queue,
        peer: Peer::default(),
    };
    assert!(session.sync(&mut nagi).is_empty());
    (nagi, session)
}

#[test]
fn shell_workspace_object_survives_reorder() {
    let (mut nagi, mut session) = setup();
    let first = nagi.scene.layout.workspaces().next().unwrap().id;
    assert_eq!(
        session.sync(&mut nagi),
        [
            Event::Capabilities,
            Event::Workspace,
            Event::Id(first.0.to_string()),
            Event::Name("1".into()),
            Event::Index(1),
            Event::State(workspace::State::Active),
            Event::NoFocus,
            Event::Done(1),
        ]
    );
    nagi.desktop_changed();
    assert!(session.sync(&mut nagi).is_empty());

    // Exercise just the workspace publisher for a real layout reorder. The
    // layout IDs here do not require mapped XDG clients or a renderer.
    let mut layout = nagi.scene.layout.clone();
    layout.insert_window(WindowId::from_raw(1), Default::default());
    assert!(layout.switch_workspace(WorkspaceTarget::Down, Transfer::Focus));
    layout.insert_window(WindowId::from_raw(2), Default::default());
    assert!(layout.move_workspace(false));
    let moved = layout.workspaces().find(|ws| ws.id == first).unwrap();
    let sub = &mut nagi.nagi_shell.subscriptions[0];
    assert!(
        sub.publish_workspace(&session.display.handle(), &session.client, moved, false)
            .unwrap()
    );
    sub.done();
    assert_eq!(
        session.sync(&mut nagi),
        [
            Event::Name("2".into()),
            Event::Index(2),
            Event::State(workspace::State::Hidden),
            Event::Done(2),
        ]
    );
    session.peer.shell.as_ref().unwrap().stop();
    assert_eq!(
        session.sync(&mut nagi),
        [Event::Removed, Event::Done(3), Event::Finished]
    );
}

#[test]
fn shell_control_reports_each_request_and_ends_with_subscription() {
    use Status::{NotApplied, NotFound, Rejected};
    let (mut nagi, mut session) = setup();
    session.sync(&mut nagi);
    let queue = session.queue.handle();
    let shell = session.peer.shell.as_ref().unwrap().clone();
    let control = shell.control(&queue, ());
    control.close_focused(50);
    control.activate_workspace(0, 0);
    control.activate_workspace(12, 1);
    control.activate_workspace(13, u32::MAX);
    control.activate_toplevel(14, u64::MAX.to_string());
    control.activate_toplevel(15, "18446744073709551616".into());
    control.close_toplevel(16, "+1".into());
    control.close_toplevel(17, "0".into());
    control.close_toplevel(18, "1".into());
    control.focus_window(19, control::FocusTarget::Previous);
    control.set_mode(20, control::Mode::Maximized, control::State::Toggle);
    control.resize(21, control::ResizeKind::HeightPercent, 101);
    control.resize(22, control::ResizeKind::WidthPixelsDelta, i32::MIN);
    control.resize(u32::MAX, control::ResizeKind::WidthPixelsDelta, -100);
    assert_eq!(
        session.sync(&mut nagi),
        [
            Event::Result(50, NotApplied),
            Event::Result(0, Rejected),
            Event::Result(12, NotApplied),
            Event::Result(13, NotFound),
            Event::Result(14, NotFound),
            Event::Result(15, Rejected),
            Event::Result(16, Rejected),
            Event::Result(17, Rejected),
            Event::Result(18, NotFound),
            Event::Result(19, NotApplied),
            Event::Result(20, NotApplied),
            Event::Result(21, Rejected),
            Event::Result(22, Rejected),
            Event::Result(u32::MAX, NotApplied),
        ]
    );

    control.destroy();
    let next = shell.control(&queue, ());
    next.close_focused(42);
    shell.stop();
    assert_eq!(
        session.sync(&mut nagi),
        [
            Event::Result(42, NotApplied),
            Event::ControlRemoved,
            Event::Removed,
            Event::Done(2),
            Event::Finished,
        ]
    );
    assert!(!next.is_alive());
}

#[test]
fn shell_cancel_discards_live_control() {
    let (mut nagi, mut session) = setup();
    session.sync(&mut nagi);
    let shell = session.peer.shell.as_ref().unwrap().clone();
    let _control = shell.control(&session.queue.handle(), ());
    assert!(session.sync(&mut nagi).is_empty());
    let resource = nagi.nagi_shell.subscriptions[0].control.clone().unwrap();
    shell.destroy();
    assert!(session.sync(&mut nagi).is_empty());
    assert!(!resource.is_alive());
}
