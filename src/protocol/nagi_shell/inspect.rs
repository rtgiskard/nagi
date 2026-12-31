use super::{
    ToplevelState,
    nagi_inspect_v1::{ColorRole, ColumnDisplay, NagiInspectV1, Request},
};
use crate::{layout, state::Nagi, window::WindowRow};
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, Resource};

// Each row has a fixed set of events plus at most 64 tags. Stream directly
// from the borrowed catalog without keeping a copy of the desktop.
const MAX_ROWS: usize = 4096;

pub(super) fn publish(nagi: &Nagi, inspection: &NagiInspectV1, serial: u32) {
    let mut remaining = MAX_ROWS;
    let result = super::each_workspace(&nagi.scene, inspection.version(), |ws, output| {
        let count = ws.len();
        if count >= remaining {
            return Err(());
        }
        remaining -= count + 1;
        inspection.workspace(ws.id.0.to_string(), ws.index as u32, ws.active.into());
        if inspection.version() >= 2 {
            inspection.workspace_output(output.map(|id| id.0.to_string()));
        }
        for entry in ws.windows() {
            nagi.with_window_row(&entry, |row| publish_window(inspection, row));
        }
        inspection.selection(ws.selected().map(|id| id.to_string()), count as u32);
        Ok(())
    });
    if result.is_err() {
        inspection.failed();
        return;
    }
    inspection.done(serial);
}

fn publish_window(inspection: &NagiInspectV1, row: WindowRow<'_>) {
    let mut flags = ToplevelState::empty();
    flags.set(ToplevelState::Focused, row.focused);
    flags.set(ToplevelState::Urgent, row.urgent);
    flags.set(ToplevelState::Floating, row.floating);
    flags.set(ToplevelState::Fullscreen, row.fullscreen);
    flags.set(ToplevelState::Maximized, row.maximized);
    inspection.toplevel(
        row.id.to_string(),
        flags,
        row.size[0].into(),
        row.size[1].into(),
    );
    inspection.app_id(row.app_id.map(str::to_owned));
    inspection.title(row.title.map(str::to_owned));
    if let Some(display) = row.column_display {
        let display = match display {
            layout::ColumnDisplay::Normal => ColumnDisplay::Normal,
            layout::ColumnDisplay::Tabbed => ColumnDisplay::Tabbed,
        };
        inspection.tile(row.column.unwrap() as u32, row.row.unwrap() as u32, display);
    } else {
        inspection.no_tile();
    }
    if let Some([x, y, width, height]) = row.target {
        inspection.target(x, y, width, height);
    } else {
        inspection.no_target();
    }
    for tag in row.tags {
        inspection.tag(tag.to_string());
    }
    inspection.appearance(
        row.opacity.into(),
        row.clip_to_geometry.into(),
        row.corner_radius.into(),
    );
    inspection.border(row.border.into(), row.border_width.into());
    inspection.focus_ring(row.focus_ring.into(), row.focus_ring_width.into());
    inspection.shadow(
        row.shadow.into(),
        row.shadow_softness.into(),
        row.shadow_spread.into(),
        row.shadow_offset[0].into(),
        row.shadow_offset[1].into(),
    );
    for (role, [r, g, b, a]) in [
        (ColorRole::Border, row.border_color),
        (ColorRole::FocusRingActive, row.focus_ring_active_color),
        (ColorRole::FocusRingInactive, row.focus_ring_inactive_color),
        (ColorRole::FocusRingUrgent, row.focus_ring_urgent_color),
        (ColorRole::Shadow, row.shadow_color),
    ] {
        inspection.color(role, r.into(), g.into(), b.into(), a.into());
    }
}

impl Dispatch<NagiInspectV1, ()> for Nagi {
    fn request(
        state: &mut Self,
        _: &Client,
        inspection: &NagiInspectV1,
        Request::Destroy: Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        for sub in &mut state.nagi_shell.subscriptions {
            if sub.inspection.as_ref() == Some(inspection) {
                sub.inspection = None;
                break;
            }
        }
    }
}
