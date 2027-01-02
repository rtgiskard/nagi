use super::{DesktopQuery, wayland::Client};
use crate::{
    Result,
    protocol::nagi_shell::client::{
        nagi_inspect_v1::{ColorRole, ColumnDisplay, Event, NagiInspectV1},
        nagi_shell_v1::{Capability, InspectionScope},
        nagi_toplevel_v1::State,
    },
};
use serde::Serialize;
use std::io::Write;
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum};

pub(super) fn run(query: DesktopQuery, json_out: bool) -> Result<()> {
    let (mut client, mut queue) = Client::connect(Capability::Inspection, Catalog::new(query))?;
    if query.is_stream() {
        // Inspection notifications are independent of snapshot completion. The
        // first notification is bounded by subscribe_inspection's wait; later
        // notifications coalesce while a snapshot is being assembled.
        client.subscribe_inspection(&mut queue)?;
    }
    let mut previous: Option<Snapshot> = None;
    let mut json_buffer = Vec::new();
    loop {
        if query.is_stream() {
            client.next_batch(&mut queue)?;
        }
        let model = snapshot(&mut client, &mut queue)?;
        if !query.is_stream() {
            let value = serde_json::to_value(model)?;
            return super::print_response(&value, json_out);
        }
        let old = previous.take();
        if old.as_ref() == Some(&model) {
            previous = old;
            model.recycle(&mut client.data);
            continue;
        }
        if !super::output(|out| {
            if json_out {
                json_buffer.clear();
                serde_json::to_writer(&mut json_buffer, &model)?;
                out.write_all(&json_buffer)?;
            } else {
                let value = serde_json::to_value(&model)?;
                crate::cli::print_human(out, &value)?;
            }
            writeln!(out)
        })? {
            return Ok(());
        }
        if let Some(old) = old {
            old.recycle(&mut client.data);
        }
        previous = Some(model);
    }
}

fn snapshot(
    client: &mut Client<Catalog>,
    queue: &mut EventQueue<Client<Catalog>>,
) -> Result<Snapshot> {
    client.data.reset();
    let query = client.data.query;
    let scope = query.scope();
    client.shell().inspect(scope, &queue.handle(), ());
    client.wait(queue, |client| client.data.done)?;
    Ok(client.data.finish())
}

impl DesktopQuery {
    fn is_stream(self) -> bool {
        matches!(
            self,
            Self::Stream | Self::StreamWorkspaces | Self::StreamFocusedWindow
        )
    }

    fn scope(self) -> InspectionScope {
        match self {
            Self::Stream | Self::Windows => InspectionScope::Desktop,
            Self::StreamWorkspaces | Self::Workspaces => InspectionScope::Workspaces,
            Self::StreamFocusedWindow | Self::FocusedWindow => InspectionScope::FocusedWindow,
        }
    }

    fn includes_windows(self) -> bool {
        matches!(self, Self::Stream | Self::Windows)
    }

    fn includes_workspaces(self) -> bool {
        matches!(
            self,
            Self::Stream | Self::StreamWorkspaces | Self::Workspaces
        )
    }

    fn is_focused_window(self) -> bool {
        matches!(self, Self::StreamFocusedWindow | Self::FocusedWindow)
    }
}

impl Dispatch<NagiInspectV1, ()> for Client<Catalog> {
    fn event(
        client: &mut Self,
        inspection: &NagiInspectV1,
        event: Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, Event::Done { .. } | Event::Failed) {
            inspection.destroy();
        }
        if client.error.is_none() {
            client.error = client.data.event(event).err();
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
struct Snapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    active_output: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    primary_output: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    windows: Option<Vec<WindowSnapshot>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    focused_window: Option<Option<WindowSnapshot>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspaces: Option<Vec<WorkspaceSnapshot>>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
struct WindowSnapshot {
    id: u64,
    output: Option<String>,
    workspace: u32,
    workspace_id: u64,
    size: [i32; 2],
    focused: bool,
    floating: bool,
    fullscreen: bool,
    maximized: bool,
    urgent: bool,
    tags: Vec<String>,
    app_id: Option<String>,
    title: Option<String>,
    column: Option<u32>,
    row: Option<u32>,
    column_display: Option<&'static str>,
    target: Option<[f64; 4]>,
    opacity: Option<f64>,
    clip_to_geometry: Option<bool>,
    corner_radius: Option<f64>,
    border: Option<bool>,
    border_width: Option<f64>,
    border_color: Option<[f64; 4]>,
    focus_ring: Option<bool>,
    focus_ring_width: Option<f64>,
    focus_ring_active_color: Option<[f64; 4]>,
    focus_ring_inactive_color: Option<[f64; 4]>,
    focus_ring_urgent_color: Option<[f64; 4]>,
    shadow: Option<bool>,
    shadow_softness: Option<f64>,
    shadow_spread: Option<f64>,
    shadow_color: Option<[f64; 4]>,
    shadow_offset: Option<[f64; 2]>,
}

impl Snapshot {
    fn recycle(self, catalog: &mut Catalog) {
        if let Some(windows) = self.windows
            && catalog.windows.capacity() < windows.capacity()
        {
            catalog.windows = windows;
        }
        if let Some(workspaces) = self.workspaces
            && catalog.workspaces.capacity() < workspaces.capacity()
        {
            catalog.workspaces = workspaces;
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
struct WorkspaceSnapshot {
    active: bool,
    index: u32,
    id: u64,
    selected_window_id: Option<u64>,
    window_count: u32,
    output: Option<String>,
}

struct PendingWorkspace {
    id: u64,
    index: u32,
    active: bool,
    include_window: bool,
    output: Option<String>,
}

struct Catalog {
    query: DesktopQuery,
    active_output: Option<String>,
    primary_output: Option<String>,
    workspace: Option<PendingWorkspace>,
    windows: Vec<WindowSnapshot>,
    workspaces: Vec<WorkspaceSnapshot>,
    done: bool,
}

impl Catalog {
    fn new(query: DesktopQuery) -> Self {
        Self {
            query,
            active_output: None,
            primary_output: None,
            workspace: None,
            windows: Vec::new(),
            workspaces: Vec::new(),
            done: false,
        }
    }

    fn reset(&mut self) {
        self.active_output = None;
        self.primary_output = None;
        self.workspace = None;
        self.windows.clear();
        self.workspaces.clear();
        self.done = false;
    }

    fn event(&mut self, event: Event) -> Result<(), &'static str> {
        match event {
            Event::OutputContext {
                active_output,
                primary_output,
            } => {
                self.active_output = active_output;
                self.primary_output = primary_output;
            }
            Event::Workspace {
                index,
                output,
                active,
                identifier,
            } => {
                if self.workspace.is_some() {
                    return Err("workspace missing selection");
                }
                self.workspace = Some(PendingWorkspace {
                    id: identifier.parse().map_err(|_| "invalid workspace ID")?,
                    index,
                    active: active != 0,
                    include_window: false,
                    output,
                });
            }
            Event::Toplevel {
                identifier,
                flags,
                width,
                height,
            } => {
                let workspace = self
                    .workspace
                    .as_mut()
                    .ok_or("toplevel outside workspace")?;
                let flags = State::from_bits_retain(flags.into());
                let focused = flags.contains(State::Focused);
                workspace.include_window = if self.query.is_focused_window() {
                    focused
                } else {
                    self.query.includes_windows()
                };
                if workspace.include_window {
                    let id = identifier
                        .parse::<u64>()
                        .map_err(|_| "invalid toplevel ID")?;
                    self.windows.push(WindowSnapshot {
                        id,
                        output: workspace.output.clone(),
                        workspace: workspace.index,
                        workspace_id: workspace.id,
                        size: [width as i32, height as i32],
                        focused,
                        floating: flags.contains(State::Floating),
                        fullscreen: flags.contains(State::Fullscreen),
                        maximized: flags.contains(State::Maximized),
                        urgent: flags.contains(State::Urgent),
                        tags: Vec::new(),
                        app_id: None,
                        title: None,
                        column: None,
                        row: None,
                        column_display: None,
                        target: None,
                        opacity: None,
                        clip_to_geometry: None,
                        corner_radius: None,
                        border: None,
                        border_width: None,
                        border_color: None,
                        focus_ring: None,
                        focus_ring_width: None,
                        focus_ring_active_color: None,
                        focus_ring_inactive_color: None,
                        focus_ring_urgent_color: None,
                        shadow: None,
                        shadow_softness: None,
                        shadow_spread: None,
                        shadow_color: None,
                        shadow_offset: None,
                    });
                }
            }
            Event::Selection {
                selected_window_id,
                window_count,
            } => {
                let workspace = self.workspace.take().ok_or("selection outside workspace")?;
                if self.query.includes_workspaces() {
                    let selected = selected_window_id
                        .map(|id| id.parse::<u64>())
                        .transpose()
                        .map_err(|_| "invalid selected window ID")?;
                    self.workspaces.push(WorkspaceSnapshot {
                        active: workspace.active,
                        index: workspace.index,
                        id: workspace.id,
                        selected_window_id: selected,
                        window_count,
                        output: workspace.output,
                    });
                }
            }
            Event::Done { .. } => {
                if self.workspace.is_some() {
                    return Err("incomplete inspection workspace");
                }
                self.done = true;
            }
            Event::Failed => return Err("desktop inspection exceeds 4096 rows"),
            Event::Removed => return Err("desktop inspection removed before completion"),
            property => {
                if self.workspace.as_ref().is_some_and(|ws| ws.include_window) {
                    let window = self.windows.last_mut().expect("included toplevel");
                    window_property(window, property)?;
                }
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Snapshot {
        let collected_windows = std::mem::take(&mut self.windows);
        let workspaces = std::mem::take(&mut self.workspaces);
        let (windows, focused_window) = if self.query.is_focused_window() {
            (None, Some(collected_windows.into_iter().next()))
        } else {
            (
                self.query.includes_windows().then_some(collected_windows),
                None,
            )
        };
        Snapshot {
            active_output: (!self.query.is_focused_window()).then_some(self.active_output.clone()),
            primary_output: (!self.query.is_focused_window())
                .then_some(self.primary_output.clone()),
            windows,
            focused_window,
            workspaces: self.query.includes_workspaces().then_some(workspaces),
        }
    }
}

fn window_property(window: &mut WindowSnapshot, event: Event) -> Result<(), &'static str> {
    match event {
        Event::AppId { app_id } => window.app_id = app_id,
        Event::Title { title } => window.title = title,
        Event::Tile {
            column,
            row,
            display,
        } => {
            window.column = Some(column);
            window.row = Some(row);
            window.column_display = Some(match display {
                WEnum::Value(ColumnDisplay::Normal) => "normal",
                WEnum::Value(ColumnDisplay::Tabbed) => "tabbed",
                _ => return Err("unknown column display"),
            });
        }
        Event::NoTile => {
            window.column = None;
            window.row = None;
            window.column_display = None;
        }
        Event::Target {
            x,
            y,
            width,
            height,
        } => window.target = Some([x, y, width, height]),
        Event::NoTarget => window.target = None,
        Event::Tag { name } => window.tags.push(name),
        Event::Appearance {
            opacity,
            clip_to_geometry,
            corner_radius,
        } => {
            window.opacity = Some(opacity);
            window.clip_to_geometry = Some(clip_to_geometry != 0);
            window.corner_radius = Some(corner_radius);
        }
        Event::Border { enabled, width } => {
            window.border = Some(enabled != 0);
            window.border_width = Some(width);
        }
        Event::FocusRing { enabled, width } => {
            window.focus_ring = Some(enabled != 0);
            window.focus_ring_width = Some(width);
        }
        Event::Shadow {
            enabled,
            softness,
            spread,
            offset_x,
            offset_y,
        } => {
            window.shadow = Some(enabled != 0);
            window.shadow_softness = Some(softness);
            window.shadow_spread = Some(spread);
            window.shadow_offset = Some([offset_x, offset_y]);
        }
        Event::Color {
            role,
            red,
            green,
            blue,
            alpha,
        } => {
            let color = [red, green, blue, alpha];
            match role {
                WEnum::Value(ColorRole::Border) => window.border_color = Some(color),
                WEnum::Value(ColorRole::FocusRingActive) => {
                    window.focus_ring_active_color = Some(color)
                }
                WEnum::Value(ColorRole::FocusRingInactive) => {
                    window.focus_ring_inactive_color = Some(color)
                }
                WEnum::Value(ColorRole::FocusRingUrgent) => {
                    window.focus_ring_urgent_color = Some(color)
                }
                WEnum::Value(ColorRole::Shadow) => window.shadow_color = Some(color),
                _ => {}
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn workspace(index: u32, output: Option<&str>) -> Event {
        Event::Workspace {
            identifier: (100 - index).to_string(),
            index,
            output: output.map(str::to_owned),
            active: (index == 2).into(),
        }
    }

    fn selection(id: Option<u64>, window_count: u32) -> Event {
        Event::Selection {
            selected_window_id: id.map(|id| id.to_string()),
            window_count,
        }
    }

    fn window(catalog: &mut Catalog, id: u64, flags: State) {
        let floating = flags.contains(State::Floating);
        let mut send = |event| catalog.event(event).unwrap();
        send(Event::Toplevel {
            identifier: id.to_string(),
            flags: WEnum::Unknown(flags.bits() | (1 << 30)),
            width: 640.0,
            height: 380.0,
        });
        send(Event::AppId {
            app_id: (!floating).then(|| "term".into()),
        });
        send(Event::Title {
            title: (!floating).then(|| "notes".into()),
        });
        if floating {
            send(Event::NoTile);
            send(Event::NoTarget);
        } else {
            send(Event::Tile {
                column: 2,
                row: 3,
                display: WEnum::Value(ColumnDisplay::Tabbed),
            });
            send(Event::Target {
                x: -10.25,
                y: 4.0,
                width: 800.5,
                height: 599.75,
            });
            for tag in ["z", "two words"] {
                send(Event::Tag { name: tag.into() });
            }
        }
        send(Event::Appearance {
            opacity: 0.75,
            clip_to_geometry: 1,
            corner_radius: 4.5,
        });
        send(Event::Border {
            enabled: 0,
            width: 1.25,
        });
        send(Event::FocusRing {
            enabled: 1,
            width: 2.5,
        });
        send(Event::Shadow {
            enabled: 1,
            softness: 8.5,
            spread: 1.0,
            offset_x: -2.5,
            offset_y: 0.25,
        });
        for (role, red) in [
            (ColorRole::Shadow, 0.0),
            (ColorRole::Border, 0.25),
            (ColorRole::FocusRingInactive, 0.5),
            (ColorRole::FocusRingActive, 0.75),
            (ColorRole::FocusRingUrgent, 1.0),
        ] {
            send(Event::Color {
                role: WEnum::Value(role),
                red,
                green: 0.125,
                blue: 0.875,
                alpha: 0.5,
            });
        }
    }

    wayland_client::delegate_noop!(Client<Catalog>: ignore crate::protocol::nagi_shell::client::nagi_control_v1::NagiControlV1);
    wayland_client::delegate_noop!(Client<Catalog>: ignore crate::protocol::nagi_shell::client::nagi_overview_v1::NagiOverviewV1);

    #[test]
    fn watch_distinguishes_two_empty_outputs_without_window_focus() {
        use crate::protocol::{ClientState, test_support::Server};
        use smithay::reexports::rustix::event::{PollFd, PollFlags, poll};
        use std::{os::unix::net::UnixStream, sync::Arc, time::Duration};
        let (mut server, _app, _ime) = Server::new();
        let second =
            smithay::output::Output::new("other".into(), server.output.physical_properties());
        second.change_current_state(server.output.current_mode(), None, None, None);
        server.nagi.attach_secondary_output(&second);
        let (socket, peer) = UnixStream::pair().unwrap();
        server
            .display
            .handle()
            .insert_client(
                socket.try_clone().unwrap(),
                Arc::new(ClientState::default()),
            )
            .unwrap();
        let client = std::thread::spawn(move || {
            let (mut client, mut queue) = Client::bind(
                Connection::from_socket(peer).unwrap(),
                Capability::Inspection,
                Catalog::new(DesktopQuery::Stream),
            )
            .unwrap();
            client.subscribe_inspection(&mut queue).unwrap();
            client.next_batch(&mut queue).unwrap();
            let first =
                serde_json::to_value(super::snapshot(&mut client, &mut queue).unwrap()).unwrap();
            assert_eq!(first["active_output"], "nested");
            let workspaces = first["workspaces"].as_array().unwrap();
            assert_eq!(
                workspaces.iter().filter(|ws| ws["active"] == true).count(),
                2
            );
            let id = workspaces
                .iter()
                .find(|ws| ws["output"] == "other")
                .unwrap()["id"]
                .to_string();
            let overview = client.shell().overview(&queue.handle(), ());
            queue.roundtrip(&mut client).unwrap();
            assert!(!client.take_inspection_change());
            overview.destroy();
            let control = client.shell().control(&queue.handle(), ());
            control.focus(
                1,
                crate::protocol::nagi_shell::client::nagi_control_v1::FocusTarget::Workspace,
                Some(id),
            );
            client.next_batch(&mut queue).unwrap();
            let next =
                serde_json::to_value(super::snapshot(&mut client, &mut queue).unwrap()).unwrap();
            assert_eq!(next["active_output"], "other");
            assert_eq!(next["primary_output"], "nested");
            assert_eq!(next["windows"], json!([]));
            assert_eq!(first["workspaces"], next["workspaces"]);
        });
        let timeout = Duration::from_secs(5).try_into().unwrap();
        loop {
            let mut fds = [PollFd::new(&socket, PollFlags::IN)];
            assert_ne!(poll(&mut fds, Some(&timeout)).unwrap(), 0, "client stalled");
            if fds[0].revents().contains(PollFlags::HUP) {
                break;
            }
            server.display.dispatch_clients(&mut server.nagi).unwrap();
            server.nagi.publish_shell();
            server.display.flush_clients().unwrap();
        }
        client.join().unwrap();
    }

    fn snapshot(query: DesktopQuery) -> Value {
        let mut catalog = Catalog::new(query);
        if query != DesktopQuery::FocusedWindow {
            catalog
                .event(Event::OutputContext {
                    active_output: Some("DP-1".into()),
                    primary_output: Some("DP-2".into()),
                })
                .unwrap();
        }
        catalog.event(workspace(1, Some("DP-1"))).unwrap();
        catalog.event(selection(None, 0)).unwrap();
        catalog.event(workspace(2, Some("DP-1"))).unwrap();
        window(&mut catalog, u64::MAX, State::Focused | State::Maximized);
        window(&mut catalog, 42, State::Floating | State::Urgent);
        catalog.event(selection(Some(u64::MAX), 2)).unwrap();
        catalog.event(workspace(3, Some("DP-1"))).unwrap();
        window(&mut catalog, 7, State::Fullscreen);
        catalog.event(selection(Some(7), 1)).unwrap();
        catalog.event(Event::Done { serial: 1 }).unwrap();
        serde_json::to_value(catalog.finish()).unwrap()
    }

    #[test]
    fn focused_projection_keeps_catalog_types_and_all_appearance_roles() {
        assert_eq!(
            snapshot(DesktopQuery::FocusedWindow),
            json!({"focused_window": {
                "id": u64::MAX, "workspace":2, "workspace_id": 98, "output": "DP-1", "app_id": "term", "title": "notes",
                "column": 2, "row": 3, "column_display": "tabbed", "tags": ["z", "two words"],
                "size": [640, 380], "target": [-10.25, 4.0, 800.5, 599.75],
                "focused": true, "maximized": true, "floating": false,
                "urgent": false, "fullscreen": false,
                "opacity": 0.75, "corner_radius": 4.5, "clip_to_geometry": true,
                "border": false, "border_width": 1.25, "border_color": [0.25, 0.125, 0.875, 0.5],
                "focus_ring": true, "focus_ring_width": 2.5,
                "focus_ring_active_color": [0.75, 0.125, 0.875, 0.5],
                "focus_ring_inactive_color": [0.5, 0.125, 0.875, 0.5],
                "focus_ring_urgent_color": [1.0, 0.125, 0.875, 0.5],
                "shadow": true, "shadow_softness": 8.5, "shadow_spread": 1.0,
                "shadow_color": [0.0, 0.125, 0.875, 0.5], "shadow_offset": [-2.5, 0.25]
            }})
        );
    }

    #[test]
    fn stream_combines_ordered_projections_and_preserves_explicit_nulls() {
        let stream = snapshot(DesktopQuery::Stream);
        let workspaces = json!([
            {"id":99,"index":1, "active":false, "output":"DP-1", "selected_window_id":null, "window_count":0},
            {"id":98,"index":2, "active":true, "output":"DP-1", "selected_window_id":u64::MAX, "window_count":2},
            {"id":97,"index":3, "active":false, "output":"DP-1", "selected_window_id":7, "window_count":1}
        ]);
        assert_eq!(stream["workspaces"], workspaces);
        let windows = &stream["windows"];
        assert_eq!(windows[0]["id"], u64::MAX);
        assert_eq!(windows[1]["id"], 42);
        assert_eq!(windows[1]["floating"], true);
        assert_eq!(windows[1]["urgent"], true);
        assert_eq!(windows[1]["tags"], json!([]));
        for key in [
            "app_id",
            "title",
            "column",
            "row",
            "column_display",
            "target",
        ] {
            assert_eq!(windows[1].get(key), Some(&Value::Null));
        }
        assert_eq!(windows[2]["id"], 7);
        assert_eq!(windows[2]["workspace_id"], 97);
        assert_eq!(windows[2]["fullscreen"], true);
        assert_eq!(
            snapshot(DesktopQuery::Windows),
            json!({"active_output":"DP-1","primary_output":"DP-2","windows": windows})
        );
        assert_eq!(
            snapshot(DesktopQuery::Workspaces),
            json!({"active_output":"DP-1","primary_output":"DP-2","workspaces": workspaces})
        );
    }

    #[test]
    fn scoped_streams_match_their_one_shot_projection() {
        assert_eq!(
            snapshot(DesktopQuery::StreamFocusedWindow),
            snapshot(DesktopQuery::FocusedWindow)
        );
        assert_eq!(
            snapshot(DesktopQuery::StreamWorkspaces),
            snapshot(DesktopQuery::Workspaces)
        );
    }

    #[test]
    fn selection_does_not_imply_focus() {
        let mut catalog = Catalog::new(DesktopQuery::FocusedWindow);
        catalog.event(workspace(2, None)).unwrap();
        window(&mut catalog, 42, State::Floating);
        catalog.event(selection(Some(42), 1)).unwrap();
        catalog.event(Event::Done { serial: 1 }).unwrap();
        assert_eq!(
            serde_json::to_value(catalog.finish()).unwrap(),
            json!({"focused_window":null})
        );
    }

    #[test]
    fn detached_workspace_and_its_windows_report_null_output() {
        let mut catalog = Catalog::new(DesktopQuery::Stream);
        catalog
            .event(Event::OutputContext {
                active_output: None,
                primary_output: None,
            })
            .unwrap();
        catalog.event(workspace(1, None)).unwrap();
        window(&mut catalog, 7, State::Focused);
        catalog.event(selection(Some(7), 1)).unwrap();
        catalog.event(Event::Done { serial: 1 }).unwrap();
        let value = serde_json::to_value(catalog.finish()).unwrap();
        assert_eq!(value.get("active_output"), Some(&Value::Null));
        assert_eq!(value.get("primary_output"), Some(&Value::Null));
        assert_eq!(value["windows"][0].get("output"), Some(&Value::Null));
        assert_eq!(value["workspaces"][0].get("output"), Some(&Value::Null));
    }

    #[test]
    fn failed_or_removed_inspection_rejects_preceding_complete_groups() {
        for event in [Event::Failed, Event::Removed] {
            let mut catalog = Catalog::new(DesktopQuery::Stream);
            catalog.event(workspace(1, None)).unwrap();
            catalog.event(selection(None, 0)).unwrap();
            assert!(catalog.event(event).is_err());
        }
    }

    #[test]
    fn workspace_requires_selection_before_the_next_workspace() {
        let mut catalog = Catalog::new(DesktopQuery::Stream);
        catalog.event(workspace(1, None)).unwrap();
        assert_eq!(
            catalog.event(workspace(2, None)),
            Err("workspace missing selection")
        );
    }

    #[test]
    fn client_reports_subscription_termination() {
        use crate::protocol::{ClientState, test_support::Server};
        use smithay::reexports::rustix::event::{PollFd, PollFlags, poll};
        use std::{os::unix::net::UnixStream, sync::Arc, thread, time::Duration};

        let (mut server, _app, _ime) = Server::new();
        let (socket, peer) = UnixStream::pair().unwrap();
        server
            .display
            .handle()
            .insert_client(
                socket.try_clone().unwrap(),
                Arc::new(ClientState::default()),
            )
            .unwrap();
        let client = thread::spawn(move || {
            let (mut client, mut queue) = Client::bind(
                Connection::from_socket(peer).unwrap(),
                Capability::Inspection,
                Catalog::new(DesktopQuery::Stream),
            )
            .unwrap();
            client.subscribe_inspection(&mut queue).unwrap();
            client.shell().stop();
            let error = client.wait(&mut queue, |_| false).unwrap_err();
            assert_eq!(error.to_string(), "nagi_shell_v1 subscription ended");
        });
        let timeout = Duration::from_secs(5).try_into().unwrap();
        loop {
            let mut fds = [PollFd::new(&socket, PollFlags::IN)];
            assert_ne!(poll(&mut fds, Some(&timeout)).unwrap(), 0, "client stalled");
            if fds[0].revents().contains(PollFlags::HUP) {
                break;
            }
            server.display.dispatch_clients(&mut server.nagi).unwrap();
            server.nagi.publish_shell();
            server.display.flush_clients().unwrap();
        }
        client.join().unwrap();
    }
}
