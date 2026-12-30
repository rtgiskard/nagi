use crate::{layout::WindowView, state::Nagi};
use smithay::wayland::{compositor::with_states, shell::xdg::XdgToplevelSurfaceData};

pub(crate) struct WindowRow<'a> {
    pub app_id: Option<&'a str>,
    pub column: Option<usize>,
    pub column_display: Option<crate::layout::ColumnDisplay>,
    pub floating: bool,
    pub focused: bool,
    pub fullscreen: bool,
    pub id: u64,
    pub maximized: bool,
    pub opacity: f32,
    pub border: bool,
    pub border_width: f32,
    pub border_color: [f32; 4],
    pub clip_to_geometry: bool,
    pub corner_radius: f32,
    pub focus_ring: bool,
    pub focus_ring_width: f32,
    pub focus_ring_active_color: [f32; 4],
    pub focus_ring_inactive_color: [f32; 4],
    pub focus_ring_urgent_color: [f32; 4],
    pub shadow: bool,
    pub shadow_softness: f32,
    pub shadow_spread: f32,
    pub shadow_offset: [f32; 2],
    pub shadow_color: [f32; 4],
    pub row: Option<usize>,
    pub size: [i32; 2],
    pub tags: &'a [super::Tag],
    pub target: Option<[f64; 4]>,
    pub title: Option<&'a str>,
    pub urgent: bool,
}

impl Nagi {
    pub(crate) fn with_window_row<T>(
        &self,
        entry: &WindowView,
        emit: impl FnOnce(WindowRow<'_>) -> T,
    ) -> T {
        let scene = &self.scene;
        let state = &scene.windows.windows[&entry.id];
        let size = state.geometry.unwrap().visual.size;
        let fullscreen = scene.windows.fullscreen(entry.id);
        let target = if scene.layout.focused_window() == Some(entry.id) && state.modes.active() {
            scene.cover_area(entry.id)
        } else {
            entry.target
        };
        with_states(state.toplevel().wl_surface(), |states| {
            let role = states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .unwrap()
                .lock()
                .unwrap();
            emit(WindowRow {
                app_id: role.app_id.as_deref(),
                column: entry.tile.map(|p| p.0),
                column_display: entry.column_display,
                floating: entry.tile.is_none(),
                focused: self.focused_window() == Some(entry.id),
                fullscreen,
                id: entry.id.0,
                maximized: state.modes.active() && !fullscreen,
                opacity: state.policy.opacity,
                border: state.policy.border.enabled,
                border_width: state.policy.border.width,
                border_color: state.policy.border.inactive.start().0,
                clip_to_geometry: state.policy.clip_to_geometry,
                corner_radius: state.policy.corner_radius,
                focus_ring: state.policy.focus_ring.enabled,
                focus_ring_width: state.policy.focus_ring.width,
                focus_ring_active_color: state.policy.focus_ring.active.start().0,
                focus_ring_inactive_color: state.policy.focus_ring.inactive_color.0,
                focus_ring_urgent_color: state.policy.focus_ring.urgent.start().0,
                shadow: state.policy.shadow.enabled,
                shadow_softness: state.policy.shadow.softness,
                shadow_spread: state.policy.shadow.spread,
                shadow_offset: state.policy.shadow.offset,
                shadow_color: state.policy.shadow.color.0,
                row: entry.tile.map(|p| p.1),
                size: [size.w, size.h],
                tags: &state.tags,
                target: target.map(|r| [r.loc.x, r.loc.y, r.size.w, r.size.h]),
                title: role.title.as_deref(),
                urgent: state.urgent_since.is_some(),
            })
        })
    }
}
