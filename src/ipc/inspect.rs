use super::{DesktopQuery, wayland::Client};
use crate::{
    Result,
    protocol::nagi_shell::client::{
        nagi_inspect_v1::{ColorRole, ColumnDisplay, Event, NagiInspectV1},
        nagi_shell_v1::Capability,
        nagi_toplevel_v1::State,
    },
};
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    mem,
};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};

// None selects the complete, continuously refreshed desktop snapshot.
pub(super) fn run(query: Option<DesktopQuery>, json_out: bool) -> Result<()> {
    let mut required = Capability::Inspection;
    required.set(Capability::Workspaces, query.is_none());
    let (mut client, mut queue) = Client::connect(required, Catalog::new(query))?;
    let mut previous = None;
    loop {
        // Consume the shell barrier before requesting. Barriers arriving during
        // this inspection coalesce into one refresh after its destruction.
        client.next_batch(&mut queue)?;
        client.shell().inspect(&queue.handle(), ());
        client.wait(&mut queue, |client| client.data.done)?;
        let value = mem::replace(&mut client.data, Catalog::new(query)).into_value();
        if query.is_some() {
            return super::print_response(&value, json_out);
        }
        if previous.as_ref() == Some(&value) {
            continue;
        }
        if json_out {
            let mut out = io::stdout().lock();
            if let Err(err) = writeln!(out, "{value}").and_then(|_| out.flush()) {
                if err.kind() == io::ErrorKind::BrokenPipe {
                    return Ok(());
                }
                return Err(err.into());
            }
        } else {
            crate::cli::print_human(&value);
            println!();
        }
        previous = Some(value);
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

struct Workspace {
    index: u32,
    active: bool,
    include_window: bool,
    // v1 omits the event; v2 can explicitly report a detached workspace.
    output: Option<Value>,
}

struct Catalog {
    query: Option<DesktopQuery>,
    workspace: Option<Workspace>,
    windows: Vec<Value>,
    workspaces: Vec<Value>,
    done: bool,
}

impl Catalog {
    fn new(query: Option<DesktopQuery>) -> Self {
        Self {
            query,
            workspace: None,
            windows: Vec::new(),
            workspaces: Vec::new(),
            done: false,
        }
    }

    fn event(&mut self, event: Event) -> Result<(), &'static str> {
        match event {
            Event::Workspace { index, active, .. } => {
                self.workspace = Some(Workspace {
                    index,
                    active: active != 0,
                    include_window: false,
                    output: None,
                });
            }
            Event::WorkspaceOutput { identifier } => {
                self.workspace
                    .as_mut()
                    .ok_or("workspace output outside workspace")?
                    .output = Some(identifier.into());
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
                workspace.include_window = match self.query {
                    Some(DesktopQuery::Workspaces) => false,
                    Some(DesktopQuery::FocusedWindow) => focused,
                    _ => true,
                };
                if workspace.include_window {
                    let id = identifier
                        .parse::<u64>()
                        .map_err(|_| "invalid toplevel ID")?;
                    // wayland-client has decoded fixed arguments to f64 already.
                    // Only committed visual sizes are integer catalog fields.
                    let mut window = json!({
                        "id": id,
                        "workspace": workspace.index,
                        "size": [width as i32, height as i32],
                        "focused": focused,
                        "floating": flags.contains(State::Floating),
                        "fullscreen": flags.contains(State::Fullscreen),
                        "maximized": flags.contains(State::Maximized),
                        "urgent": flags.contains(State::Urgent),
                        "tags": [],
                    });
                    if let Some(output) = &workspace.output {
                        window["output"] = output.clone();
                    }
                    self.windows.push(window);
                }
            }
            Event::Selection {
                selected_window_id,
                window_count,
            } => {
                let workspace = self.workspace.take().ok_or("selection outside workspace")?;
                if matches!(self.query, None | Some(DesktopQuery::Workspaces)) {
                    let selected = selected_window_id
                        .map(|id| id.parse::<u64>())
                        .transpose()
                        .map_err(|_| "invalid selected window ID")?;
                    let mut item = json!({
                        "active": workspace.active,
                        "index": workspace.index,
                        "selected_window_id": selected,
                        "window_count": window_count,
                    });
                    if let Some(output) = workspace.output {
                        item["output"] = output;
                    }
                    self.workspaces.push(item);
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

    fn into_value(mut self) -> Value {
        let mut result = json!({});
        if matches!(self.query, None | Some(DesktopQuery::Windows)) {
            result["windows"] = Value::Array(self.windows);
        } else if self.query == Some(DesktopQuery::FocusedWindow) {
            result["focused_window"] = self.windows.pop().unwrap_or(Value::Null);
        }
        if matches!(self.query, None | Some(DesktopQuery::Workspaces)) {
            result["workspaces"] = Value::Array(self.workspaces);
        }
        result
    }
}

fn window_property(window: &mut Value, event: Event) -> Result<(), &'static str> {
    match event {
        Event::AppId { app_id } => window["app_id"] = app_id.into(),
        Event::Title { title } => window["title"] = title.into(),
        Event::Tile {
            column,
            row,
            display,
        } => {
            window["column"] = column.into();
            window["row"] = row.into();
            window["column_display"] = match display {
                WEnum::Value(ColumnDisplay::Normal) => "normal".into(),
                WEnum::Value(ColumnDisplay::Tabbed) => "tabbed".into(),
                _ => return Err("unknown column display"),
            };
        }
        Event::NoTile => {
            window["column"] = Value::Null;
            window["row"] = Value::Null;
            window["column_display"] = Value::Null;
        }
        Event::Target {
            x,
            y,
            width,
            height,
        } => window["target"] = json!([x, y, width, height]),
        Event::NoTarget => window["target"] = Value::Null,
        Event::Tag { name } => window["tags"].as_array_mut().unwrap().push(name.into()),
        Event::Appearance {
            opacity,
            clip_to_geometry,
            corner_radius,
        } => {
            window["opacity"] = opacity.into();
            window["clip_to_geometry"] = (clip_to_geometry != 0).into();
            window["corner_radius"] = corner_radius.into();
        }
        Event::Border { enabled, width } => {
            window["border"] = (enabled != 0).into();
            window["border_width"] = width.into();
        }
        Event::FocusRing { enabled, width } => {
            window["focus_ring"] = (enabled != 0).into();
            window["focus_ring_width"] = width.into();
        }
        Event::Shadow {
            enabled,
            softness,
            spread,
            offset_x,
            offset_y,
        } => {
            window["shadow"] = (enabled != 0).into();
            window["shadow_softness"] = softness.into();
            window["shadow_spread"] = spread.into();
            window["shadow_offset"] = json!([offset_x, offset_y]);
        }
        Event::Color {
            role,
            red,
            green,
            blue,
            alpha,
        } => {
            let key = match role {
                WEnum::Value(ColorRole::Border) => "border_color",
                WEnum::Value(ColorRole::FocusRingActive) => "focus_ring_active_color",
                WEnum::Value(ColorRole::FocusRingInactive) => "focus_ring_inactive_color",
                WEnum::Value(ColorRole::FocusRingUrgent) => "focus_ring_urgent_color",
                WEnum::Value(ColorRole::Shadow) => "shadow_color",
                _ => return Ok(()),
            };
            window[key] = json!([red, green, blue, alpha]);
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(index: u32) -> Event {
        Event::Workspace {
            identifier: (100 - index).to_string(),
            index,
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

    fn snapshot(query: Option<DesktopQuery>) -> Value {
        let mut catalog = Catalog::new(query);
        catalog.event(workspace(1)).unwrap();
        catalog
            .event(Event::WorkspaceOutput {
                identifier: Some("DP-1".into()),
            })
            .unwrap();
        catalog.event(selection(None, 0)).unwrap();
        catalog.event(workspace(2)).unwrap();
        catalog
            .event(Event::WorkspaceOutput {
                identifier: Some("DP-1".into()),
            })
            .unwrap();
        window(&mut catalog, u64::MAX, State::Focused | State::Maximized);
        window(&mut catalog, 42, State::Floating | State::Urgent);
        catalog.event(selection(Some(u64::MAX), 2)).unwrap();
        catalog.event(workspace(3)).unwrap();
        catalog
            .event(Event::WorkspaceOutput {
                identifier: Some("DP-1".into()),
            })
            .unwrap();
        window(&mut catalog, 7, State::Fullscreen);
        catalog.event(selection(Some(7), 1)).unwrap();
        catalog.event(Event::Done { serial: 1 }).unwrap();
        catalog.into_value()
    }

    #[test]
    fn focused_projection_keeps_catalog_types_and_all_appearance_roles() {
        assert_eq!(
            snapshot(Some(DesktopQuery::FocusedWindow)),
            json!({"focused_window": {
                "id": u64::MAX, "workspace": 2, "output": "DP-1", "app_id": "term", "title": "notes",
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
        let stream = snapshot(None);
        let workspaces = json!([
            {"index":1, "active":false, "output":"DP-1", "selected_window_id":null, "window_count":0},
            {"index":2, "active":true, "output":"DP-1", "selected_window_id":u64::MAX, "window_count":2},
            {"index":3, "active":false, "output":"DP-1", "selected_window_id":7, "window_count":1}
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
        assert_eq!(windows[2]["workspace"], 3);
        assert_eq!(windows[2]["fullscreen"], true);
        assert_eq!(
            snapshot(Some(DesktopQuery::Windows)),
            json!({"windows": windows})
        );
        assert_eq!(
            snapshot(Some(DesktopQuery::Workspaces)),
            json!({"workspaces": workspaces})
        );
    }

    #[test]
    fn selection_does_not_imply_focus() {
        let mut catalog = Catalog::new(Some(DesktopQuery::FocusedWindow));
        catalog.event(workspace(2)).unwrap();
        window(&mut catalog, 42, State::Floating);
        catalog.event(selection(Some(42), 1)).unwrap();
        catalog.event(Event::Done { serial: 1 }).unwrap();
        assert_eq!(catalog.into_value(), json!({"focused_window":null}));
    }

    #[test]
    fn v1_absence_and_v2_detachment_are_distinct() {
        for version in [1, 2] {
            let mut catalog = Catalog::new(None);
            catalog.event(workspace(1)).unwrap();
            if version == 2 {
                catalog
                    .event(Event::WorkspaceOutput { identifier: None })
                    .unwrap();
            }
            window(&mut catalog, 7, State::Focused);
            catalog.event(selection(Some(7), 1)).unwrap();
            catalog.event(Event::Done { serial: 1 }).unwrap();
            let value = catalog.into_value();
            let expected = (version == 2).then_some(&Value::Null);
            assert_eq!(value["windows"][0].get("output"), expected);
            assert_eq!(value["workspaces"][0].get("output"), expected);
        }
    }

    #[test]
    fn failed_or_removed_inspection_rejects_preceding_complete_groups() {
        for event in [Event::Failed, Event::Removed] {
            let mut catalog = Catalog::new(None);
            catalog.event(workspace(1)).unwrap();
            catalog.event(selection(None, 0)).unwrap();
            assert!(catalog.event(event).is_err());
        }
    }
}
