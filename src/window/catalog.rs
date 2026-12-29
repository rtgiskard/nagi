use crate::{ipc::DesktopQuery, layout::WindowView, state::Nagi};
use serde_json::{Value, json};
use smithay::wayland::{compositor::with_states, shell::xdg::XdgToplevelSurfaceData};

impl Nagi {
    pub(crate) fn desktop_snapshot(&self) -> Value {
        let mut result = serde_json::Map::new();
        self.add_query(&mut result, DesktopQuery::Windows);
        self.add_query(&mut result, DesktopQuery::Workspaces);
        Value::Object(result)
    }

    pub(crate) fn desktop_query(&self, query: DesktopQuery) -> Value {
        let mut result = serde_json::Map::new();
        self.add_query(&mut result, query);
        Value::Object(result)
    }

    fn add_query(&self, result: &mut serde_json::Map<String, Value>, query: DesktopQuery) {
        let layout = &self.scene.layout;
        let focused = self.focused_window();
        let window = |entry: WindowView| {
            let state = &self.scene.windows.windows[&entry.id];
            let (title, app_id) = with_states(state.toplevel().wl_surface(), |states| {
                let role = states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .unwrap()
                    .lock()
                    .unwrap();
                (role.title.clone(), role.app_id.clone())
            });
            let size = state.geometry.unwrap().visual.size;
            let active = focused == Some(entry.id);
            let fullscreen = self.scene.windows.fullscreen(entry.id);
            let target = if layout.focused_window() == Some(entry.id) && state.modes.active() {
                self.scene.cover_area(entry.id)
            } else {
                entry.target
            };
            let mut value = json!({
                "id":entry.id.0,"workspace":entry.workspace,"focused":active,
                "column":entry.tile.map(|p|p.0),"row":entry.tile.map(|p|p.1),
                "floating":entry.tile.is_none(),"fullscreen":fullscreen,
                "maximized":state.modes.active() && !fullscreen,
                "size":[size.w,size.h],
                "target":target.map(|r|[r.loc.x,r.loc.y,r.size.w,r.size.h]),
            });
            value["title"] = title.into();
            value["app_id"] = app_id.into();
            value
        };
        let (key, value) = match query {
            DesktopQuery::FocusedWindow => (
                "focused_window",
                focused
                    .and_then(|_| layout.focused_view())
                    .map_or(Value::Null, window),
            ),
            DesktopQuery::Workspaces => {
                let entries = layout
                    .workspaces()
                    .map(|ws| {
                        json!({
                            "index":ws.index, "active":ws.active, "window_count":ws.len(),
                            "selected_window_id":ws.selected().map(|id|id.0),
                        })
                    })
                    .collect();
                ("workspaces", Value::Array(entries))
            }
            DesktopQuery::Windows => {
                let mut entries = Vec::with_capacity(self.scene.windows.windows.len());
                for ws in layout.workspaces() {
                    entries.extend(ws.windows().map(window));
                }
                ("windows", Value::Array(entries))
            }
        };
        result.insert(key.into(), value);
    }
}
