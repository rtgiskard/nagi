use crate::{
    config::Config,
    layout::{Transfer, WorkspaceTarget},
    protocol::ClientState,
    state::Nagi,
    window::{TagAction, WindowId},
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
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base::XdgWmBase};
use wayland_server::{Client, Display, Resource};

use super::client::{
    nagi_control_v1::{self as control, NagiControlV1, Status},
    nagi_inspect_v1::{ColorRole, Event as Inspection, NagiInspectV1},
    nagi_overview_v1::{self as overview, NagiOverviewV1},
    nagi_shell_v1::{self as shell, NagiShellV1},
    nagi_toplevel_v1::NagiToplevelV1,
    nagi_workspace_v1::{self as workspace, NagiWorkspaceV1},
};

#[derive(Debug, PartialEq)]
enum Event {
    Capabilities,
    Workspace,
    Toplevel,
    Focus,
    Id(String),
    Name(String),
    Index(i32),
    State(workspace::State),
    NoFocus,
    Done(u32),
    Result(u32, Status),
    ControlRemoved,
    Overview(overview::State),
    OverviewRemoved,
    Removed,
    Finished,
}

#[derive(Default)]
struct Peer {
    globals: HashMap<String, u32>,
    shell: Option<NagiShellV1>,
    workspace: Option<NagiWorkspaceV1>,
    toplevel: Option<NagiToplevelV1>,
    events: Vec<Event>,
    inspection: Vec<Inspection>,
}

delegate_noop!(Peer: ignore wl_callback::WlCallback);
delegate_noop!(Peer: ignore NagiToplevelV1);
delegate_noop!(Peer: ignore wl_compositor::WlCompositor);
delegate_noop!(Peer: ignore wl_surface::WlSurface);
delegate_noop!(Peer: ignore wl_shm::WlShm);
delegate_noop!(Peer: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Peer: ignore wl_buffer::WlBuffer);
delegate_noop!(Peer: ignore XdgWmBase);
delegate_noop!(Peer: ignore xdg_toplevel::XdgToplevel);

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
            name, interface, ..
        } = event
        {
            if interface == NagiShellV1::interface().name {
                peer.shell = Some(registry.bind(name, 1, queue, ()));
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
                assert!(flags.contains(shell::Capability::Workspaces | shell::Capability::Focus));
                assert!(flags.contains(shell::Capability::Control));
                assert!(flags.contains(shell::Capability::Inspection));
                assert!(!flags.contains(shell::Capability::Diagnostics));
                assert!(flags.contains(shell::Capability::Overview));
                Event::Capabilities
            }
            shell::Event::Workspace { workspace } => {
                assert!(peer.workspace.replace(workspace).is_none());
                Event::Workspace
            }
            shell::Event::Toplevel { toplevel } => {
                assert!(peer.toplevel.replace(toplevel).is_none());
                Event::Toplevel
            }
            shell::Event::Focus {
                toplevel: Some(top),
            } => {
                assert_eq!(peer.toplevel.as_ref(), Some(&top));
                Event::Focus
            }
            shell::Event::Focus { toplevel: None } => Event::NoFocus,
            shell::Event::Done { serial } => Event::Done(serial),
            shell::Event::Finished => Event::Finished,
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
fn overview_state_is_batched_and_destroy_does_not_close_it() {
    use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
    let (mut nagi, mut session) = setup();
    let output = Output::new(
        "nested".into(),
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
    nagi.scene.set_output(&output);
    session.sync(&mut nagi);
    let shell = session.peer.shell.clone().unwrap();
    let obj = shell.overview(&session.queue.handle(), ());
    assert_eq!(
        session.sync(&mut nagi),
        [Event::Overview(overview::State::Closed), Event::Done(2)]
    );
    obj.open();
    assert_eq!(
        session.sync(&mut nagi),
        [Event::Overview(overview::State::Open), Event::Done(3)]
    );
    obj.open();
    assert!(session.sync(&mut nagi).is_empty());
    obj.destroy();
    let _obj = shell.overview(&session.queue.handle(), ());
    assert_eq!(
        session.sync(&mut nagi),
        [Event::Overview(overview::State::Open), Event::Done(4)]
    );
    shell.stop();
    assert_eq!(
        session.sync(&mut nagi),
        [
            Event::OverviewRemoved,
            Event::Removed,
            Event::Done(5),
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
        assert_eq!(peer.workspace.as_ref(), Some(resource));
        let removed = matches!(event, workspace::Event::Removed);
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
        if removed {
            resource.destroy();
        }
    }
}

struct Session {
    display: Display<Nagi>,
    client: Client,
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
    let registry = connection.display().get_registry(&queue.handle(), ());
    let mut session = Session {
        display,
        client,
        connection,
        registry,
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
    assert_eq!(session.sync(&mut nagi), [Event::Done(2)]);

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
            Event::Done(3),
        ]
    );
    session.peer.shell.as_ref().unwrap().stop();
    assert_eq!(
        session.sync(&mut nagi),
        [Event::Removed, Event::Done(4), Event::Finished]
    );
}

#[test]
fn shell_drag_sampling_waits_for_redraw_boundary() {
    let (mut nagi, mut session) = setup();
    assert!(
        session
            .sync(&mut nagi)
            .iter()
            .any(|event| matches!(event, Event::Done(1)))
    );

    nagi.nagi_shell.drag_changed();
    assert!(session.sync(&mut nagi).is_empty());

    nagi.nagi_shell.flush_drag();
    assert_eq!(session.sync(&mut nagi), [Event::Done(2)]);
}

#[test]
fn shell_inspection_is_a_complete_independent_snapshot() {
    use Inspection::*;
    let (mut nagi, mut session) = setup();
    nagi.scene.layout.set_viewport((800., 600.).into());
    session.sync(&mut nagi);
    let queue = session.queue.handle();
    let shell = session.peer.shell.as_ref().unwrap().clone();
    let initial = shell.inspect(&queue, ());
    assert!(session.sync(&mut nagi).is_empty());
    let empty = std::mem::take(&mut session.peer.inspection);
    let [
        Workspace {
            identifier,
            index: 1,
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
    session.peer.workspace.take().unwrap().destroy();
    let surface = session
        .bind::<wl_compositor::WlCompositor>()
        .create_surface(&queue, ());
    let xdg = session
        .bind::<XdgWmBase>()
        .get_xdg_surface(&surface, &queue, ());
    let top = xdg.get_toplevel(&queue, ());
    top.set_app_id("test.app".into());
    surface.commit();
    session.sync(&mut nagi);
    let file = memfd_create("inspection", MemfdFlags::CLOEXEC).unwrap();
    ftruncate(&file, 128 * 64 * 4).unwrap();
    let pool = session
        .bind::<wl_shm::WlShm>()
        .create_pool(file.as_fd(), 128 * 64 * 4, &queue, ());
    let buffer = pool.create_buffer(0, 128, 64, 512, wl_shm::Format::Argb8888, &queue, ());
    pool.destroy();
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    session.sync(&mut nagi);
    for name in ["alpha", "beta"] {
        assert!(nagi.change_tags(TagAction::Add(name.parse().unwrap())));
    }
    assert!(session.peer.inspection.is_empty());
    initial.destroy();
    let snapshot = shell.inspect(&queue, ());
    session.sync(&mut nagi);
    let rows = session.peer.inspection.as_slice();
    let [
        Workspace {
            identifier: workspace,
            index: 1,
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
    use control::{Direction, TagOperation, Transfer, WorkspaceTarget};
    control.tag(23, TagOperation::Clear, Some("unexpected".into()));
    control.tag(24, TagOperation::Add, None);
    control.tag(25, TagOperation::Toggle, Some("é".repeat(65)));
    control.tag(26, TagOperation::Remove, Some(" bad".into()));
    control.tag(27, TagOperation::Add, Some("é".repeat(64)));
    control.tag(28, TagOperation::Clear, None);
    control.workspace(29, WorkspaceTarget::Up, 1, 0, Transfer::Window);
    control.workspace(30, WorkspaceTarget::Index, 0, 0, Transfer::Column);
    control.workspace(31, WorkspaceTarget::Down, 0, 0, Transfer::Window);
    control.consume_or_expel(32, Direction::Down);
    control.move_workspace(33, Direction::Left);
    control.move_selection(34, Direction::Up);
    control.set_column_display(35, control::ColumnDisplay::Tabbed);
    control
        .send_request(control::Request::MoveSelection {
            serial: 36,
            direction: WEnum::Unknown(99),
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
