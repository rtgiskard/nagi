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
    self, Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
    protocol::{wl_callback, wl_output, wl_registry},
};
use wayland_server::Display;

use super::__interfaces::*;
wayland_scanner::generate_client_code!("protocol/nagi-shell-v1.xml");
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

#[test]
fn shell_workspace_object_survives_reorder() {
    let mut display = Display::<Nagi>::new().unwrap();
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
    let mut queue = connection.new_event_queue();
    let mut peer = Peer::default();
    let _registry = connection.display().get_registry(&queue.handle(), ());
    let mut sync = |nagi: &mut Nagi, peer: &mut Peer| {
        connection.display().sync(&queue.handle(), ());
        connection.flush().unwrap();
        display.dispatch_clients(nagi).unwrap();
        nagi.publish_shell();
        display.flush_clients().unwrap();
        queue.prepare_read().unwrap().read().unwrap();
        queue.dispatch_pending(peer).unwrap();
        std::mem::take(&mut peer.events)
    };
    let first = nagi.scene.layout.workspaces().next().unwrap().id;
    assert!(sync(&mut nagi, &mut peer).is_empty());
    assert_eq!(
        sync(&mut nagi, &mut peer),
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
    assert!(sync(&mut nagi, &mut peer).is_empty());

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
        sub.publish_workspace(&handle, &client, moved, false)
            .unwrap()
    );
    sub.done();
    assert_eq!(
        sync(&mut nagi, &mut peer),
        [
            Event::Name("2".into()),
            Event::Index(2),
            Event::State(workspace::State::Hidden),
            Event::Done(2),
        ]
    );
    peer.shell.as_ref().unwrap().stop();
    assert_eq!(
        sync(&mut nagi, &mut peer),
        [Event::Removed, Event::Done(3), Event::Finished]
    );
}
