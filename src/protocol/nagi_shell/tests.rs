use crate::{
    config::Config, layout::WorkspaceTarget, operation::Operation, protocol::ClientState,
    state::Nagi, window::TagAction,
};
use smithay::reexports::{
    calloop::EventLoop,
    rustix::fs::{MemfdFlags, ftruncate, memfd_create},
};
use std::{collections::HashMap, os::fd::AsFd, os::unix::net::UnixStream, sync::Arc};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop,
    event_created_child,
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface,
    },
};
use wayland_protocols::{
    ext::foreign_toplevel_list::v1::client::{
        ext_foreign_toplevel_handle_v1::{self as foreign, ExtForeignToplevelHandleV1},
        ext_foreign_toplevel_list_v1::{self as list, ExtForeignToplevelListV1},
    },
    xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base::XdgWmBase},
};
use wayland_server::{Display, Resource};

use super::client::{
    nagi_control_v1::{self as control, NagiControlV1, Status},
    nagi_inspect_v1::{ColorRole, Event as Inspection, NagiInspectV1},
    nagi_overview_v1::{self as overview, NagiOverviewV1},
    nagi_shell_v1::{self as shell, NagiShellV1},
    nagi_toplevel_v1::{self as toplevel, NagiToplevelV1},
    nagi_workspace_v1::{self as workspace, NagiWorkspaceV1},
};

#[derive(Debug, PartialEq)]
enum Event {
    Capabilities(bool),
    Output(String, u32, u32),
    OutputFocus(Option<String>),
    OutputRemoved(String),
    OnOutput(usize, Option<String>),
    Workspace(usize),
    Toplevel(usize),
    Focus(usize),
    Id(usize, String),
    Name(usize, String),
    Index(usize, u32),
    State(usize, workspace::State),
    Selected(usize, Option<usize>),
    ToplevelId(usize, String),
    AppId(usize, Option<String>),
    Title(usize, Option<String>),
    ToplevelState(usize, toplevel::State),
    Enter(usize, usize),
    Leave(usize, usize),
    ToplevelRemoved(usize),
    NoFocus,
    Done(u32),
    Result(u32, Status),
    ControlRemoved,
    Overview(overview::State),
    OverviewRemoved,
    Removed(usize),
    Finished,
    InspectionChanged,
    SubscriptionFailed,
}

#[derive(Default)]
struct Peer {
    globals: HashMap<String, u32>,
    shell: Option<NagiShellV1>,
    workspaces: Vec<NagiWorkspaceV1>,
    toplevels: Vec<NagiToplevelV1>,
    foreign_ids: Vec<String>,
    shell_foreign_ids: Vec<String>,
    closes: Vec<xdg_toplevel::XdgToplevel>,
    delay_destroy: bool,
    events: Vec<Event>,
    inspection: Vec<Inspection>,
}

// Announcement order distinguishes successive proxies for the same desktop ID.
fn object<T: PartialEq>(objects: &[T], resource: &T) -> usize {
    objects.iter().position(|item| item == resource).unwrap()
}

delegate_noop!(Peer: ignore wl_callback::WlCallback);
delegate_noop!(Peer: ignore wl_compositor::WlCompositor);
delegate_noop!(Peer: ignore wl_surface::WlSurface);
delegate_noop!(Peer: ignore wl_shm::WlShm);
delegate_noop!(Peer: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Peer: ignore wl_buffer::WlBuffer);
delegate_noop!(Peer: ignore XdgWmBase);
impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Peer {
    fn event(
        peer: &mut Self,
        top: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, xdg_toplevel::Event::Close) {
            peer.closes.push(top.clone());
        }
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for Peer {
    event_created_child!(Peer, ExtForeignToplevelListV1, [
        list::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);

    fn event(
        _: &mut Self,
        _: &ExtForeignToplevelListV1,
        _: list::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for Peer {
    fn event(
        peer: &mut Self,
        handle: &ExtForeignToplevelHandleV1,
        event: foreign::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            foreign::Event::Identifier { identifier } => peer.foreign_ids.push(identifier),
            foreign::Event::Closed => handle.destroy(),
            _ => {}
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Peer {
    fn event(
        _: &mut Self,
        surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
        }
    }
}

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
            name,
            interface,
            version,
        } = event
        {
            if interface == NagiShellV1::interface().name {
                peer.shell = Some(registry.bind(name, version, queue, ()));
            }
            peer.globals.insert(interface, name);
        }
    }
}

impl Dispatch<NagiShellV1, ()> for Peer {
    event_created_child!(Peer, NagiShellV1, [
        shell::EVT_WORKSPACE_OPCODE => (NagiWorkspaceV1, ()),
        shell::EVT_TOPLEVEL_OPCODE => (NagiToplevelV1, ()),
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
                assert!(flags.contains(shell::Capability::Control));
                assert!(flags.contains(shell::Capability::Inspection));
                assert!(!flags.contains(shell::Capability::Diagnostics));
                assert!(flags.contains(shell::Capability::Overview));
                Event::Capabilities(flags.contains(shell::Capability::Desktop))
            }
            shell::Event::Workspace { workspace } => {
                peer.workspaces.push(workspace);
                Event::Workspace(peer.workspaces.len() - 1)
            }
            shell::Event::Toplevel { toplevel } => {
                peer.toplevels.push(toplevel);
                Event::Toplevel(peer.toplevels.len() - 1)
            }
            shell::Event::Focus {
                toplevel: Some(top),
            } => Event::Focus(object(&peer.toplevels, &top)),
            shell::Event::Focus { toplevel: None } => Event::NoFocus,
            shell::Event::Output {
                identifier,
                active,
                primary,
            } => Event::Output(identifier, active, primary),
            shell::Event::OutputFocus { identifier } => Event::OutputFocus(identifier),
            shell::Event::OutputRemoved { identifier } => Event::OutputRemoved(identifier),
            shell::Event::Done { serial } => Event::Done(serial),
            shell::Event::Finished => Event::Finished,
            shell::Event::InspectionChanged => Event::InspectionChanged,
            shell::Event::SubscriptionFailed => Event::SubscriptionFailed,
            other => panic!("unexpected shell event {other:?}"),
        });
    }
}

impl Dispatch<NagiInspectV1, ()> for Peer {
    fn event(
        peer: &mut Self,
        _: &NagiInspectV1,
        event: Inspection,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        peer.inspection.push(event);
    }
}

impl Dispatch<NagiOverviewV1, ()> for Peer {
    fn event(
        peer: &mut Self,
        _: &NagiOverviewV1,
        event: overview::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        peer.events.push(match event {
            overview::Event::State {
                state: WEnum::Value(state),
            } => Event::Overview(state),
            overview::Event::Removed => Event::OverviewRemoved,
            other => panic!("unexpected overview event {other:?}"),
        });
    }
}

#[test]
fn second_output_can_be_activated_by_workspace_identity() {
    let (mut nagi, mut session) = setup();
    nagi.scene.set_output(&monitor("A"));
    let b = monitor("B");
    nagi.attach_secondary_output(&b);
    let events = session.sync(&mut nagi);
    assert!(events.contains(&Event::Output("B".into(), 0, 0)));
    let ws = events
        .iter()
        .find_map(|e| match e {
            Event::OnOutput(index, Some(name)) if name == "B" => Some(*index),
            _ => None,
        })
        .unwrap();
    let control = session
        .peer
        .shell
        .as_ref()
        .unwrap()
        .control(&session.queue.handle(), ());
    let workspace_id = events
        .iter()
        .find_map(|event| match event {
            Event::Id(index, id) if *index == ws => Some(id.clone()),
            _ => None,
        })
        .unwrap();
    control.focus(1, control::FocusTarget::Workspace, Some(workspace_id));
    let events = session.sync(&mut nagi);
    assert!(events.contains(&Event::OutputFocus(Some("B".into()))));
    assert_eq!(nagi.scene.output(), Some(&b));
    let shell = session.peer.shell.as_ref().unwrap();
    shell.inspect(shell::InspectionScope::Desktop, &session.queue.handle(), ());
    session.sync(&mut nagi);
    assert!(
        session
            .peer
            .inspection
            .iter()
            .any(|e| matches!(e, Inspection::Workspace { output: Some(name), .. } if name == "B"))
    );
    nagi.scene.remove_output(&b);
    nagi.nagi_shell.changed();
    assert!(
        session
            .sync(&mut nagi)
            .contains(&Event::OutputRemoved("B".into()))
    );
}

#[test]
fn activating_a_hidden_workspace_does_not_focus_the_outputs_old_selection() {
    let (mut nagi, mut session) = setup();
    nagi.set_output(&monitor("A"));
    nagi.attach_secondary_output(&monitor("B"));
    let events = session.sync(&mut nagi);
    let workspace = events
        .iter()
        .find_map(|event| match event {
            Event::OnOutput(index, Some(name)) if name == "B" => Some(*index),
            _ => None,
        })
        .unwrap();
    let control = session
        .peer
        .shell
        .as_ref()
        .unwrap()
        .control(&session.queue.handle(), ());
    control.output_named(1, "B".into(), control::OutputTransfer::Focus);
    session.sync(&mut nagi);
    let map = |nagi: &mut Nagi, session: &mut Session| {
        let (surface, buffer, _) = xdg_window(nagi, session);
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        session.sync(nagi);
        nagi.focused_window().unwrap()
    };
    let destination = map(&mut nagi, &mut session);
    control.workspace_index(2, 2, control::Transfer::Focus);
    session.sync(&mut nagi);
    let old = map(&mut nagi, &mut session);
    control.output_named(3, "A".into(), control::OutputTransfer::Focus);
    session.sync(&mut nagi);
    assert!(nagi.scene.windows.mark_urgent(old));
    let workspace_id = events
        .iter()
        .find_map(|event| match event {
            Event::Id(index, id) if *index == workspace => Some(id.clone()),
            _ => None,
        })
        .unwrap();
    control.focus(4, control::FocusTarget::Workspace, Some(workspace_id));
    session.sync(&mut nagi);
    assert_eq!(nagi.focused_window(), Some(destination));
    assert!(nagi.scene.windows.status(old).urgent);
}

#[test]
fn detached_workspace_reports_output_on_attachment() {
    let (mut nagi, mut session) = setup();
    let events = session.sync(&mut nagi);
    assert!(events.contains(&Event::OnOutput(0, None)));
    nagi.nagi_shell.changed();
    assert!(!session.sync(&mut nagi).contains(&Event::OnOutput(0, None)));
    nagi.set_output(&monitor("A"));
    assert!(
        session
            .sync(&mut nagi)
            .contains(&Event::OnOutput(0, Some("A".into())))
    );
}

#[test]
fn output_actions_distinguish_malformed_targets_from_missing_connectors() {
    let (mut nagi, mut session) = setup();
    nagi.set_output(&monitor("A"));
    session.sync(&mut nagi);
    let control = session
        .peer
        .shell
        .as_ref()
        .unwrap()
        .control(&session.queue.handle(), ());
    for (serial, target) in [(1, ""), (2, " A"), (3, "A "), (4, "D\tP"), (5, "DP-1")] {
        control.output_named(serial, target.into(), control::OutputTransfer::Focus);
    }
    control.focus(7, control::FocusTarget::Output, Some("DP-1".into()));
    control.focus(8, control::FocusTarget::Output, Some(" A".into()));
    control.focus(9, control::FocusTarget::Output, Some("DP-2".into()));
    control.output_relative(
        6,
        control::OutputDirection::Right,
        control::OutputTransfer::Focus,
    );
    assert_eq!(
        session.sync(&mut nagi),
        [
            Event::Result(1, Status::Rejected),
            Event::Result(2, Status::Rejected),
            Event::Result(3, Status::Rejected),
            Event::Result(4, Status::Rejected),
            Event::Result(5, Status::NotFound),
            Event::Result(7, Status::NotFound),
            Event::Result(8, Status::Rejected),
            Event::Result(9, Status::NotFound),
            Event::Result(6, Status::NotApplied),
        ]
    );
}

fn monitor(name: &str) -> smithay::output::Output {
    use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
    let output = Output::new(
        name.into(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: String::new(),
            model: String::new(),
            serial_number: String::new(),
        },
    );
    output.change_current_state(
        Some(Mode {
            size: (800, 600).into(),
            refresh: 60_000,
        }),
        None,
        None,
        None,
    );
    output
}

#[test]
fn overview_state_is_batched_and_destroy_does_not_close_it() {
    let (mut nagi, mut session) = setup();
    nagi.scene.set_output(&monitor("nested"));
    session.sync(&mut nagi);
    let shell = session.peer.shell.clone().unwrap();
    let obj = shell.overview(&session.queue.handle(), ());
    let control = shell.control(&session.queue.handle(), ());
    assert_eq!(
        session.sync(&mut nagi),
        [Event::Overview(overview::State::Closed), Event::Done(3)]
    );
    control.set_overview(1, control::State::On);
    assert_eq!(
        session.sync(&mut nagi),
        [
            Event::Result(1, Status::Applied),
            Event::Overview(overview::State::Open),
            Event::Done(4)
        ]
    );
    control.set_overview(2, control::State::On);
    assert_eq!(
        session.sync(&mut nagi),
        [Event::Result(2, Status::NotApplied)]
    );
    control.destroy();
    obj.destroy();
    let _obj = shell.overview(&session.queue.handle(), ());
    assert_eq!(
        session.sync(&mut nagi),
        [Event::Overview(overview::State::Open), Event::Done(5)]
    );
    shell.stop();
    assert_eq!(
        session.sync(&mut nagi),
        [
            Event::OverviewRemoved,
            Event::Removed(0),
            Event::Done(6),
            Event::Finished
        ]
    );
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
        let ws = object(&peer.workspaces, resource);
        peer.events.push(match event {
            workspace::Event::Id { identifier } => Event::Id(ws, identifier),
            workspace::Event::Output { identifier } => Event::OnOutput(ws, identifier),
            workspace::Event::Name { name } => Event::Name(ws, name),
            workspace::Event::Index { index } => Event::Index(ws, index),
            workspace::Event::State {
                flags: WEnum::Value(flags),
            } => Event::State(ws, flags),
            workspace::Event::Selected { toplevel } => {
                Event::Selected(ws, toplevel.map(|top| object(&peer.toplevels, &top)))
            }
            workspace::Event::Removed => {
                if !peer.delay_destroy {
                    resource.destroy();
                }
                Event::Removed(ws)
            }
            other => panic!("unexpected workspace event {other:?}"),
        });
    }
}

impl Dispatch<NagiToplevelV1, ()> for Peer {
    fn event(
        peer: &mut Self,
        resource: &NagiToplevelV1,
        event: toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let top = object(&peer.toplevels, resource);
        peer.events.push(match event {
            toplevel::Event::Id { identifier } => Event::ToplevelId(top, identifier),
            toplevel::Event::ForeignIdentifier { identifier } => {
                peer.shell_foreign_ids.push(identifier);
                return;
            }
            toplevel::Event::AppId { app_id } => Event::AppId(top, app_id),
            toplevel::Event::Title { title } => Event::Title(top, title),
            toplevel::Event::State {
                flags: WEnum::Value(flags),
            } => Event::ToplevelState(top, flags),
            toplevel::Event::WorkspaceEnter { workspace } => {
                Event::Enter(top, object(&peer.workspaces, &workspace))
            }
            toplevel::Event::WorkspaceLeave { workspace } => {
                Event::Leave(top, object(&peer.workspaces, &workspace))
            }
            toplevel::Event::Removed => {
                if !peer.delay_destroy {
                    resource.destroy();
                }
                Event::ToplevelRemoved(top)
            }
            other => panic!("unexpected toplevel event {other:?}"),
        });
    }
}

struct Session {
    display: Display<Nagi>,
    connection: Connection,
    registry: wl_registry::WlRegistry,
    queue: EventQueue<Peer>,
    peer: Peer,
}

impl Session {
    fn bind<P: Proxy + 'static>(&self) -> P
    where
        Peer: Dispatch<P, ()>,
    {
        self.registry.bind(
            self.peer.globals[P::interface().name],
            1,
            &self.queue.handle(),
            (),
        )
    }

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

fn root() -> (Nagi, Session) {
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
    handle
        .insert_client(server, Arc::new(ClientState::default()))
        .unwrap();
    let connection = Connection::from_socket(socket).unwrap();
    let queue = connection.new_event_queue();
    let registry = connection.display().get_registry(&queue.handle(), ());
    let mut session = Session {
        display,
        connection,
        registry,
        queue,
        peer: Peer::default(),
    };
    assert!(session.sync(&mut nagi).is_empty());
    (nagi, session)
}

fn setup() -> (Nagi, Session) {
    let (nagi, session) = root();
    session.peer.shell.as_ref().unwrap().subscribe_desktop();
    (nagi, session)
}

#[test]
fn shell_workspace_object_survives_reorder() {
    let (mut nagi, mut session) = setup();
    let first = nagi.scene.layout.workspaces().next().unwrap().id;
    assert_eq!(
        session.sync(&mut nagi),
        [
            Event::Capabilities(true),
            Event::Done(1),
            Event::OutputFocus(None),
            Event::Workspace(0),
            Event::Id(0, first.0.to_string()),
            Event::Name(0, "1".into()),
            Event::Index(0, 1),
            Event::OnOutput(0, None),
            Event::State(0, workspace::State::Active),
            Event::NoFocus,
            Event::Done(2),
        ]
    );
    nagi.desktop_changed();
    assert_eq!(session.sync(&mut nagi), [Event::Done(3)]);

    use crate::operation::{Destination, FocusTarget, Transfer};
    nagi.scene.layout.set_viewport((800., 600.).into());
    for i in 0..2 {
        if i == 1 {
            assert!(
                nagi.execute_operation(&Operation::Focus(FocusTarget::Workspace(
                    WorkspaceTarget::Relative(crate::layout::Step::Next)
                )))
                .applied()
            );
            session.sync(&mut nagi);
        }
        let (surface, buffer, _) = xdg_window(&mut nagi, &mut session);
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        assert!(session.sync(&mut nagi).contains(&Event::Enter(i, i)));
    }
    assert!(
        nagi.execute_operation(&Operation::ReorderWorkspace(crate::layout::Step::Prev))
            .applied()
    );
    let reordered = session.sync(&mut nagi);
    assert!(reordered.contains(&Event::Name(0, "2".into())));
    assert!(reordered.contains(&Event::Index(0, 2)));
    assert!(reordered.contains(&Event::Index(1, 1)));
    assert!(
        !reordered
            .iter()
            .any(|e| matches!(e, Event::Workspace(_) | Event::Removed(_)))
    );

    let control = session
        .peer
        .shell
        .as_ref()
        .unwrap()
        .control(&session.queue.handle(), ());
    let current = nagi.scene.layout.active_workspace_id();
    control.focus(
        1,
        control::FocusTarget::Workspace,
        Some(first.0.to_string()),
    );
    assert!(
        session
            .sync(&mut nagi)
            .contains(&Event::Result(1, Status::Applied))
    );
    assert_eq!(nagi.scene.layout.active_workspace_id(), first);
    control.focus(
        2,
        control::FocusTarget::Workspace,
        Some(first.0.to_string()),
    );
    control.focus(
        3,
        control::FocusTarget::Workspace,
        Some(current.0.to_string()),
    );
    let events = session.sync(&mut nagi);
    assert!(events.contains(&Event::Result(2, Status::NotApplied)));
    assert!(events.contains(&Event::Result(3, Status::Applied)));

    // Moving the only window out retires its source in the same batch.
    assert!(
        nagi.execute_operation(&Operation::Transfer(Transfer::Selection {
            selection: crate::layout::Selection::Window,
            destination: Destination::Workspace(WorkspaceTarget::Relative(
                crate::layout::Step::Next
            ))
        }))
        .applied()
    );
    let moved = session.sync(&mut nagi);
    let links = moved.iter().filter(|e| {
        matches!(
            e,
            Event::Leave(..) | Event::Enter(..) | Event::Selected(..) | Event::Removed(_)
        )
    });
    assert!(
        links.eq([
            &Event::Leave(1, 1),
            &Event::Enter(1, 0),
            &Event::Selected(0, Some(1)),
            &Event::Removed(1)
        ]),
        "{moved:?}"
    );
    assert!(matches!(moved.last(), Some(Event::Done(_))));
    control.focus(
        4,
        control::FocusTarget::Workspace,
        Some(current.0.to_string()),
    );
    control.focus(5, control::FocusTarget::Workspace, Some("01".into()));
    assert_eq!(
        session.sync(&mut nagi),
        [
            Event::Result(4, Status::NotFound),
            Event::Result(5, Status::Rejected)
        ]
    );
    control.destroy();
    session.peer.shell.as_ref().unwrap().stop();
    let stopped = session.sync(&mut nagi);
    assert!(matches!(
        stopped.as_slice(),
        [.., Event::Removed(0), Event::Done(_), Event::Finished]
    ));
}

#[test]
fn shell_drag_sampling_waits_for_redraw_boundary() {
    let (mut nagi, mut session) = setup();
    assert!(
        session
            .sync(&mut nagi)
            .iter()
            .any(|event| matches!(event, Event::Done(2)))
    );

    nagi.nagi_shell.drag_changed();
    assert!(session.sync(&mut nagi).is_empty());

    nagi.nagi_shell.flush_drag();
    assert_eq!(session.sync(&mut nagi), [Event::Done(3)]);
}

fn xdg_window(
    nagi: &mut Nagi,
    session: &mut Session,
) -> (
    wl_surface::WlSurface,
    wl_buffer::WlBuffer,
    xdg_toplevel::XdgToplevel,
) {
    let queue = session.queue.handle();
    let surface = session
        .bind::<wl_compositor::WlCompositor>()
        .create_surface(&queue, ());
    let xdg = session
        .bind::<XdgWmBase>()
        .get_xdg_surface(&surface, &queue, ());
    let top = xdg.get_toplevel(&queue, ());
    top.set_app_id("test.app".into());
    surface.commit();
    session.sync(nagi);
    let file = memfd_create("shell-test", MemfdFlags::CLOEXEC).unwrap();
    ftruncate(&file, 128 * 64 * 4).unwrap();
    let pool = session
        .bind::<wl_shm::WlShm>()
        .create_pool(file.as_fd(), 128 * 64 * 4, &queue, ());
    let buffer = pool.create_buffer(0, 128, 64, 512, wl_shm::Format::Argb8888, &queue, ());
    pool.destroy();
    (surface, buffer, top)
}

#[test]
fn metadata_batches_coalesce_and_yield_to_membership_changes() {
    let (mut nagi, mut session) = setup();
    nagi.scene.layout.set_viewport((800., 600.).into());
    session.sync(&mut nagi);
    let mut map = || {
        let (surface, buffer, top) = xdg_window(&mut nagi, &mut session);
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        session.sync(&mut nagi);
        (surface, top)
    };
    let (root, first) = map();
    let (_, second) = map();
    first.set_title("intermediate".into());
    first.set_app_id("editor".into());
    first.set_title("final".into());
    let batch = session.sync(&mut nagi);
    assert!(
        matches!(batch.as_slice(), [Event::AppId(0, Some(app)), Event::Title(0, Some(title)), Event::Done(_)] if app == "editor" && title == "final"),
        "{batch:?}"
    );
    nagi.nagi_shell.drag_changed();
    first.set_title("during resize".into());
    assert!(
        matches!(session.sync(&mut nagi).as_slice(), [Event::Title(0, Some(title)), Event::Done(_)] if title == "during resize")
    );
    nagi.nagi_shell.flush_drag();
    assert!(session.sync(&mut nagi).is_empty());
    nagi.nagi_shell.drag_changed();
    nagi.nagi_shell.flush_drag();
    first.set_title("one".into());
    second.set_title("two".into());
    let mixed = session.sync(&mut nagi);
    assert!(mixed.contains(&Event::Title(0, Some("one".into()))));
    assert!(mixed.contains(&Event::Title(1, Some("two".into()))));
    nagi.nagi_shell.drag_changed();
    nagi.nagi_shell.flush_drag();
    first.set_title("removed".into());
    root.attach(None, 0, 0);
    root.commit();
    let removed = session.sync(&mut nagi);
    assert!(removed.contains(&Event::ToplevelRemoved(0)));
    assert!(!removed.iter().any(|e| matches!(e, Event::Title(..))));
    second.set_title("intermediate".into());
    second.set_title("two".into());
    assert!(matches!(
        session.sync(&mut nagi).as_slice(),
        [Event::Done(_)]
    ));
    session.peer.toplevels[1].destroy();
    session.sync(&mut nagi);
    second.set_title("opted out".into());
    assert!(matches!(
        session.sync(&mut nagi).as_slice(),
        [Event::Done(_)]
    ));
}

fn unmap_with_pending_destroy(
    nagi: &mut Nagi,
    session: &mut Session,
) -> (wl_surface::WlSurface, wl_buffer::WlBuffer, String, String) {
    nagi.scene.layout.empty_above_first = true;
    nagi.scene.layout.set_viewport((800., 600.).into());
    session.peer.delay_destroy = true;
    session.sync(nagi);
    let (surface, buffer, _) = xdg_window(nagi, session);
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    let mapped = session.sync(nagi);
    let leading = nagi
        .scene
        .layout
        .workspaces()
        .next()
        .unwrap()
        .id
        .0
        .to_string();
    let window = nagi.scene.layout.focused_window().unwrap().to_string();
    assert!(mapped.contains(&Event::Id(1, leading.clone())));
    assert!(mapped.contains(&Event::Index(1, 1)));
    assert!(mapped.contains(&Event::ToplevelId(0, window.clone())));
    assert!(mapped.contains(&Event::Enter(0, 0)));
    assert!(mapped.contains(&Event::Selected(0, Some(0))));
    assert!(mapped.contains(&Event::Focus(0)));

    surface.attach(None, 0, 0);
    surface.commit();
    let unmapped = session.sync(nagi);
    assert!(unmapped.contains(&Event::Selected(0, None)));
    assert!(unmapped.contains(&Event::NoFocus));
    assert!(unmapped.contains(&Event::ToplevelRemoved(0)));
    assert!(unmapped.contains(&Event::Removed(1)));
    assert!(matches!(unmapped.last(), Some(Event::Done(_))));
    (surface, buffer, leading, window)
}

#[test]
fn opted_out_selection_stays_null_when_the_application_unmaps() {
    let (mut nagi, mut session) = setup();
    nagi.scene.layout.set_viewport((800., 600.).into());
    session.sync(&mut nagi);
    let (surface, buffer, _) = xdg_window(&mut nagi, &mut session);
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    assert!(
        session
            .sync(&mut nagi)
            .contains(&Event::Selected(0, Some(0)))
    );
    session.peer.toplevels[0].destroy();
    let events = session.sync(&mut nagi);
    assert!(events.contains(&Event::Selected(0, None)));
    assert!(events.contains(&Event::NoFocus));
    assert!(nagi.focused_window().is_some());
    surface.attach(None, 0, 0);
    surface.commit();
    let unmapped = session.sync(&mut nagi);
    assert!(nagi.focused_window().is_none());
    assert!(matches!(unmapped.last(), Some(Event::Done(_))));
    assert!(
        !unmapped
            .iter()
            .any(|event| matches!(event, Event::Selected(..) | Event::NoFocus))
    );
}

#[test]
fn shell_remap_replaces_removed_proxies_before_destroy() {
    let (mut nagi, mut session) = setup();
    let _list = session.bind::<ExtForeignToplevelListV1>();
    let (surface, buffer, leading, window) = unmap_with_pending_destroy(&mut nagi, &mut session);
    // Start another configure cycle without replacing the XDG role.
    surface.commit();
    session.sync(&mut nagi);
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    let remapped = session.sync(&mut nagi);
    assert!(remapped.contains(&Event::Workspace(2)));
    assert!(remapped.contains(&Event::Id(2, leading)));
    assert!(remapped.contains(&Event::Index(2, 1)));
    assert!(remapped.contains(&Event::Toplevel(1)));
    assert!(remapped.contains(&Event::ToplevelId(1, window)));
    let [first, second] = session.peer.foreign_ids.as_slice() else {
        panic!("expected one capture handle per mapping");
    };
    assert_ne!(first, second);
    assert_eq!(session.peer.shell_foreign_ids, session.peer.foreign_ids);
    assert!(remapped.contains(&Event::ToplevelState(1, toplevel::State::Focused)));
    let links = remapped.iter().filter(|event| {
        matches!(
            event,
            Event::Enter(..)
                | Event::Leave(..)
                | Event::Selected(..)
                | Event::Focus(_)
                | Event::NoFocus
        )
    });
    assert!(
        links.eq([
            &Event::Enter(1, 0),
            &Event::Selected(0, Some(1)),
            &Event::Focus(1)
        ]),
        "{remapped:?}"
    );
    assert!(matches!(remapped.last(), Some(Event::Done(_))));

    // Object proxies only observe state and may be destroyed independently.
    session.peer.workspaces[1].destroy();
    session.peer.toplevels[0].destroy();
    let retired = session.sync(&mut nagi);
    assert!(retired.is_empty());
}

#[test]
fn shell_stop_skips_already_removed_children_awaiting_destroy() {
    let (mut nagi, mut session) = setup();
    unmap_with_pending_destroy(&mut nagi, &mut session);
    session.peer.shell.as_ref().unwrap().stop();
    let stopped = session.sync(&mut nagi);
    assert!(
        matches!(
            stopped.as_slice(),
            [Event::Removed(0), Event::Done(_), Event::Finished]
        ),
        "{stopped:?}"
    );
    session.peer.toplevels[0].destroy();
    for ws in &session.peer.workspaces {
        ws.destroy();
    }
    assert!(session.sync(&mut nagi).is_empty());
}

#[test]
fn shell_and_inspection_report_only_the_effective_cover_mode() {
    use toplevel::State;
    let (mut nagi, mut session) = setup();
    nagi.set_output(&monitor("A"));
    session.sync(&mut nagi);
    let (surface, buffer, top) = xdg_window(&mut nagi, &mut session);
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    session.sync(&mut nagi);
    let shell = session.peer.shell.as_ref().unwrap().clone();
    let mut check = |expected| {
        let inspection =
            shell.inspect(shell::InspectionScope::Desktop, &session.queue.handle(), ());
        let flags = State::Focused | expected;
        assert!(
            session
                .sync(&mut nagi)
                .contains(&Event::ToplevelState(0, flags))
        );
        assert!(
            session
                .peer
                .inspection
                .drain(..)
                .any(|event| matches!(event,
            Inspection::Toplevel {flags: WEnum::Value(actual), ..} if actual == flags))
        );
        inspection.destroy();
    };
    top.set_maximized();
    check(State::Maximized);
    top.set_fullscreen(None);
    check(State::Fullscreen);
    top.unset_fullscreen();
    check(State::Maximized);
    top.unset_maximized();
    check(State::empty());
}

#[test]
fn shell_inspection_is_a_complete_independent_snapshot() {
    use Inspection::*;
    let (mut nagi, mut session) = setup();
    nagi.scene.layout.set_viewport((800., 600.).into());
    session.sync(&mut nagi);
    let queue = session.queue.handle();
    let shell = session.peer.shell.as_ref().unwrap().clone();
    let initial = shell.inspect(shell::InspectionScope::Desktop, &queue, ());
    assert!(session.sync(&mut nagi).is_empty());
    let empty = std::mem::take(&mut session.peer.inspection);
    let [
        OutputContext {
            active_output: None,
            primary_output: None,
        },
        Workspace {
            identifier,
            index: 1,
            output: None,
            active: 1,
        },
        Selection {
            selected_window_id: None,
            window_count: 0,
        },
        Done { serial: 1 },
    ] = empty.as_slice()
    else {
        panic!("unexpected empty inspection: {empty:?}");
    };

    // Retire the core workspace before mapping a real XDG window. Inspection
    // must still describe it and resolve its selection without a live proxy.
    session.peer.workspaces[0].destroy();
    let (surface, buffer, _) = xdg_window(&mut nagi, &mut session);
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    session.sync(&mut nagi);
    for name in ["alpha", "beta"] {
        assert!(
            nagi.execute_operation(&Operation::Tag(TagAction::Add(name.parse().unwrap())))
                .applied()
        );
    }
    assert!(session.peer.inspection.is_empty());
    initial.destroy();
    let snapshot = shell.inspect(shell::InspectionScope::Desktop, &queue, ());
    session.sync(&mut nagi);
    let rows = session.peer.inspection.as_slice();
    let [
        OutputContext {
            active_output: None,
            primary_output: None,
        },
        Workspace {
            identifier: workspace,
            index: 1,
            output: None,
            active: 1,
        },
        Toplevel {
            identifier: window,
            width: 128.,
            height: 64.,
            ..
        },
        AppId { app_id: Some(app) },
        Title { title: None },
        Tile {
            column: 1, row: 1, ..
        },
        Target { .. },
        Tag { name: first },
        Tag { name: second },
        Appearance { .. },
        Border { .. },
        FocusRing { .. },
        Shadow { .. },
        colors @ ..,
        Selection {
            selected_window_id: Some(selected),
            window_count: 1,
        },
        Done { serial: 2 },
    ] = rows
    else {
        panic!("unexpected mapped inspection: {rows:?}");
    };
    assert_eq!(identifier, workspace);
    assert_eq!(app, "test.app");
    assert_eq!([first, second], ["alpha", "beta"]);
    assert_eq!(window, selected);
    assert_eq!(
        window,
        &nagi.scene.layout.focused_window().unwrap().to_string()
    );
    let roles = [
        ColorRole::Border,
        ColorRole::FocusRingActive,
        ColorRole::FocusRingInactive,
        ColorRole::FocusRingUrgent,
        ColorRole::Shadow,
    ];
    assert_eq!(colors.len(), roles.len());
    for expected in roles {
        assert!(colors.iter().any(|color| {
            matches!(color, Color { role: WEnum::Value(role), .. } if *role == expected)
        }));
    }
    session.peer.inspection.clear();
    shell.stop();
    session.sync(&mut nagi);
    assert!(matches!(session.peer.inspection.as_slice(), [Removed]));
    assert!(!snapshot.is_alive());
}

#[test]
fn quit_reports_applied_before_exit() {
    let (mut nagi, mut session) = setup();
    session.sync(&mut nagi);
    let queue = session.queue.handle();
    let shell = session.peer.shell.as_ref().unwrap().clone();
    let control = shell.control(&queue, ());
    control.quit(7);
    control.quit(8);
    assert_eq!(
        session.sync(&mut nagi),
        [
            Event::Result(7, Status::Applied),
            Event::Result(8, Status::NotApplied),
        ]
    );
    assert!(!nagi.execute_operation(&Operation::Quit).applied());
}

#[test]
fn focus_rejects_identifiers_for_symbolic_targets() {
    let (mut nagi, mut session) = setup();
    session.sync(&mut nagi);
    let queue = session.queue.handle();
    let shell = session.peer.shell.as_ref().unwrap().clone();
    let control = shell.control(&queue, ());
    control.focus(1, control::FocusTarget::WindowPrev, Some("1".into()));
    assert_eq!(
        session.sync(&mut nagi),
        [Event::Result(1, Status::Rejected)]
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
    control.close(50, None);
    control.workspace_index(0, 0, Transfer::Focus);
    control.workspace_index(12, 1, Transfer::Focus);
    control.workspace_index(13, u32::MAX, Transfer::Focus);
    control.focus(
        14,
        control::FocusTarget::Toplevel,
        Some(u64::MAX.to_string()),
    );
    control.focus(
        15,
        control::FocusTarget::Toplevel,
        Some("18446744073709551616".into()),
    );
    control.close(16, Some("+1".into()));
    control.close(17, Some("0".into()));
    control.close(18, Some("1".into()));
    control.focus(19, control::FocusTarget::Last, None);
    control.set_mode(20, control::Mode::Maximized, control::State::Toggle);
    control.resize(
        21,
        control::ResizeAxis::WindowHeight,
        control::ResizeKind::Percent,
        101,
    );
    control.resize(
        22,
        control::ResizeAxis::ColumnWidth,
        control::ResizeKind::PixelsDelta,
        i32::MIN,
    );
    control.resize(
        u32::MAX,
        control::ResizeAxis::ColumnWidth,
        control::ResizeKind::PixelsDelta,
        -100,
    );
    use control::{TagOperation, Transfer};
    control.tag(23, TagOperation::Clear, Some("unexpected".into()));
    control.tag(24, TagOperation::Add, None);
    control.tag(25, TagOperation::Toggle, Some("é".repeat(65)));
    control.tag(26, TagOperation::Remove, Some(" bad".into()));
    control.tag(27, TagOperation::Add, Some("é".repeat(64)));
    control.tag(28, TagOperation::Clear, None);
    control
        .send_request(control::Request::WorkspaceRelative {
            serial: 29,
            step: WEnum::Unknown(99),
            transfer: WEnum::Value(Transfer::Window),
        })
        .unwrap();
    control.workspace_index(30, 0, Transfer::Column);
    control.workspace_relative(31, control::Step::Next, Transfer::Window);
    control
        .send_request(control::Request::ConsumeOrExpel {
            serial: 32,
            step: WEnum::Unknown(99),
        })
        .unwrap();
    control
        .send_request(control::Request::MoveWorkspace {
            serial: 33,
            step: WEnum::Unknown(99),
        })
        .unwrap();
    control.move_selection(34, control::Selection::Window, control::Step::Prev);
    control.set_column_display(35, control::ColumnDisplay::Tabbed);
    control
        .send_request(control::Request::MoveSelection {
            serial: 36,
            selection: WEnum::Value(control::Selection::Column),
            step: WEnum::Unknown(99),
        })
        .unwrap();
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
            Event::Result(23, Rejected),
            Event::Result(24, Rejected),
            Event::Result(25, Rejected),
            Event::Result(26, Rejected),
            Event::Result(27, NotApplied),
            Event::Result(28, NotApplied),
            Event::Result(29, Rejected),
            Event::Result(30, Rejected),
            Event::Result(31, NotApplied),
            Event::Result(32, Rejected),
            Event::Result(33, Rejected),
            Event::Result(34, NotApplied),
            Event::Result(35, NotApplied),
            Event::Result(36, Rejected),
        ]
    );

    control.destroy();
    let next = shell.control(&queue, ());
    next.close(42, None);
    shell.stop();
    assert_eq!(
        session.sync(&mut nagi),
        [
            Event::Result(42, NotApplied),
            Event::ControlRemoved,
            Event::Removed(0),
            Event::Done(3),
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

#[test]
fn short_requests_leave_desktop_unsubscribed() {
    let (mut nagi, mut session) = root();
    let shell = session.peer.shell.clone().unwrap();
    let queue = session.queue.handle();
    let control = shell.control(&queue, ());
    control.close(9, None);
    let inspection = shell.inspect(shell::InspectionScope::Desktop, &queue, ());
    assert_eq!(
        session.sync(&mut nagi),
        [
            Event::Capabilities(true),
            Event::Done(1),
            Event::Result(9, Status::NotApplied)
        ]
    );
    assert!(matches!(
        session.peer.inspection.last(),
        Some(Inspection::Done { .. })
    ));
    inspection.destroy();
    nagi.nagi_shell.changed();
    assert!(session.sync(&mut nagi).is_empty());
    shell.subscribe_desktop();
    assert!(matches!(
        session.sync(&mut nagi).as_slice(),
        [
            Event::OutputFocus(None),
            Event::Workspace(_),
            ..,
            Event::NoFocus,
            Event::Done(2)
        ]
    ));
}

#[test]
fn full_desktop_capacity_still_allows_controls() {
    let (mut nagi, mut session) = root();
    let mut peers = Vec::new();
    for _ in 0..super::MAX_SUBSCRIPTIONS {
        let (server, socket) = UnixStream::pair().unwrap();
        session
            .display
            .handle()
            .insert_client(server, Arc::new(ClientState::default()))
            .unwrap();
        let conn = Connection::from_socket(socket).unwrap();
        let mut queue = conn.new_event_queue();
        let mut peer = Peer::default();
        conn.display().get_registry(&queue.handle(), ());
        for step in 0..2 {
            conn.flush().unwrap();
            session.display.dispatch_clients(&mut nagi).unwrap();
            session.display.flush_clients().unwrap();
            queue.prepare_read().unwrap().read().unwrap();
            queue.dispatch_pending(&mut peer).unwrap();
            if step == 0 {
                peer.shell.as_ref().unwrap().subscribe_desktop();
            }
        }
        assert!(peer.events.contains(&Event::Workspace(0)));
        peers.push((conn, queue, peer));
    }
    let control = session
        .peer
        .shell
        .as_ref()
        .unwrap()
        .control(&session.queue.handle(), ());
    let shell = session.peer.shell.clone().unwrap();
    shell.subscribe_inspection();
    control.close(31, None);
    assert_eq!(
        session.sync(&mut nagi),
        [
            Event::Capabilities(true),
            Event::Done(1),
            Event::SubscriptionFailed,
            Event::Result(31, Status::NotApplied)
        ]
    );
    let (conn, _, peer) = peers.last().unwrap();
    peer.shell.as_ref().unwrap().destroy();
    conn.flush().unwrap();
    session.sync(&mut nagi);
    shell.subscribe_inspection();
    assert_eq!(session.sync(&mut nagi), [Event::InspectionChanged]);
}

#[test]
fn older_interface_is_rejected_before_use() {
    let (mut nagi, mut session) = root();
    session.sync(&mut nagi);
    let _old = session.bind::<NagiShellV1>();
    session.connection.flush().unwrap();
    session.display.dispatch_clients(&mut nagi).unwrap();
    session.display.flush_clients().unwrap();
    let error = session.queue.prepare_read().unwrap().read().unwrap_err();
    assert!(
        matches!(error,wayland_client::backend::WaylandError::Protocol(e) if e.code==super::nagi_shell_v1::Error::UnsupportedVersion as u32)
    );
}

#[test]
fn inspection_watch_coalesces_and_projects_keyboard_focus() {
    use shell::InspectionScope::*;
    let (mut nagi, mut session) = root();
    nagi.scene.set_output(&monitor("nested"));
    let shell = session.peer.shell.clone().unwrap();
    let queue = session.queue.handle();
    shell.subscribe_inspection();
    assert_eq!(
        session.sync(&mut nagi),
        [
            Event::Capabilities(true),
            Event::Done(1),
            Event::InspectionChanged
        ]
    );
    let mut windows = Vec::new();
    for _ in 0..2 {
        let (surface, buffer, top) = xdg_window(&mut nagi, &mut session);
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        assert!(session.sync(&mut nagi).is_empty());
        windows.push((surface, buffer, top));
    }
    let inspect = |scope, nagi: &mut Nagi, session: &mut Session| {
        let obj = shell.inspect(scope, &queue, ());
        assert!(session.sync(nagi).is_empty());
        obj.destroy();
        std::mem::take(&mut session.peer.inspection)
    };
    let (_, _, unmapped) = xdg_window(&mut nagi, &mut session);
    let full = inspect(Desktop, &mut nagi, &mut session);
    assert_eq!(
        full.iter()
            .filter(|e| matches!(e, Inspection::Toplevel { .. }))
            .count(),
        2
    );
    unmapped.set_title("not mapped".into());
    unmapped.set_app_id("hidden".into());
    assert!(session.sync(&mut nagi).is_empty());
    windows[0].2.set_title("first".into());
    assert_eq!(session.sync(&mut nagi), [Event::InspectionChanged]);
    windows[0].2.set_title("second".into());
    assert!(session.sync(&mut nagi).is_empty());
    let workspaces = inspect(Workspaces, &mut nagi, &mut session);
    assert!(matches!(
        workspaces.as_slice(),
        [
            Inspection::OutputContext { .. },
            Inspection::Workspace { .. },
            Inspection::Selection {
                window_count: 2,
                selected_window_id: Some(_)
            },
            Inspection::Done { .. }
        ]
    ));
    let focus = inspect(FocusedWindow, &mut nagi, &mut session);
    assert!(
        matches!(focus.as_slice(),[Inspection::Workspace{..},Inspection::Toplevel{identifier,..},..,Inspection::Selection{window_count:2,..},Inspection::Done{..}] if *identifier==nagi.focused_window().unwrap().to_string())
    );
    assert_eq!(
        focus
            .iter()
            .filter(|e| matches!(e, Inspection::Toplevel { .. }))
            .count(),
        1
    );
    // A later request in the same dispatch can invalidate the just-read snapshot.
    let pending = shell.inspect(Desktop, &queue, ());
    windows[0].2.set_title("during query".into());
    windows[0].2.set_title("latest".into());
    assert_eq!(session.sync(&mut nagi), [Event::InspectionChanged]);
    pending.destroy();
    session.peer.inspection.clear();
    let latest = inspect(Desktop, &mut nagi, &mut session);
    assert!(
        latest
            .iter()
            .any(|row| matches!(row,Inspection::Title{title:Some(title)} if title=="latest"))
    );
    let control = shell.control(&queue, ());
    let focused = nagi.focused_window();
    let background = nagi
        .scene
        .layout
        .window_members()
        .map(|(id, _)| id)
        .find(|id| Some(*id) != focused)
        .unwrap();
    control.close(69, Some(background.to_string()));
    assert_eq!(
        session.sync(&mut nagi),
        [Event::Result(69, Status::Applied)]
    );
    assert_eq!(
        session.peer.closes.as_slice(),
        std::slice::from_ref(&windows[0].2)
    );
    assert_eq!(nagi.focused_window(), focused);
    control.tag(70, control::TagOperation::Add, Some("sample".into()));
    assert_eq!(
        session.sync(&mut nagi),
        [Event::Result(70, Status::Applied), Event::InspectionChanged]
    );
    assert!(
        inspect(Desktop, &mut nagi, &mut session)
            .iter()
            .any(|e| matches!(e,Inspection::Tag{name} if name=="sample"))
    );
    control.set_overview(71, control::State::On);
    assert!(session.sync(&mut nagi).contains(&Event::InspectionChanged));
    assert!(matches!(
        inspect(FocusedWindow, &mut nagi, &mut session).as_slice(),
        [Inspection::Done { .. }]
    ));
    control.close(72, None);
    assert!(
        session
            .sync(&mut nagi)
            .contains(&Event::Result(72, Status::Applied))
    );
}
