use super::nagi_inspect_v1::{ColorRole, ColumnDisplay, NagiInspectV1, Request};
use super::nagi_shell_v1::InspectionScope;
use crate::{layout, state::Nagi, window::WindowRow};
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle};

// Each row has a fixed set of events plus at most 64 tags. Stream directly
// from the borrowed catalog without keeping a copy of the desktop.
const MAX_ROWS: usize = 4096;

fn reserve_rows(remaining: &mut usize, windows: usize) -> bool {
    if windows >= *remaining {
        return false;
    }
    *remaining -= windows + 1;
    true
}

pub(super) fn publish(
    nagi: &Nagi,
    inspection: &NagiInspectV1,
    serial: u32,
    scope: InspectionScope,
) {
    let layout = &nagi.scene.layout;
    if scope == InspectionScope::FocusedWindow {
        let ws = layout.active_workspace_view();
        if let Some(id) = nagi.focused_window()
            && let Some(entry) = ws.selected_view().filter(|w| w.id == id)
        {
            inspection.workspace(
                ws.id.0.to_string(),
                ws.index as u32,
                layout.active_output().map(|o| o.0.to_string()),
                1,
            );
            publish_window(inspection, nagi.window_row(&entry));
            inspection.selection(Some(id.to_string()), ws.len() as u32);
        }
        inspection.done(serial);
        return;
    }
    inspection.output_context(
        layout.active_output().map(|id| id.0.to_string()),
        nagi.scene.primary_output_id().map(|id| id.0.to_string()),
    );
    let mut remaining = MAX_ROWS;
    let result = super::each_workspace(&nagi.scene, |ws, output| {
        let count = ws.len();
        let rows = if scope == InspectionScope::Desktop {
            count
        } else {
            0
        };
        if !reserve_rows(&mut remaining, rows) {
            return Err(());
        }
        inspection.workspace(
            ws.id.0.to_string(),
            ws.index as u32,
            output.map(|id| id.0.to_string()),
            ws.active.into(),
        );
        if scope == InspectionScope::Desktop {
            for entry in ws.windows() {
                publish_window(inspection, nagi.window_row(&entry));
            }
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
    let flags = super::toplevel_flags(row.status, row.focused, row.floating);
    inspection.toplevel(
        row.id.to_string(),
        flags,
        row.size[0].into(),
        row.size[1].into(),
    );
    inspection.app_id(row.app_id);
    inspection.title(row.title);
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

#[cfg(test)]
mod tests {
    use super::{MAX_ROWS, reserve_rows};

    #[test]
    fn row_budget_accepts_exact_limit_and_rejects_overflow() {
        let mut remaining = MAX_ROWS;
        assert!(reserve_rows(&mut remaining, MAX_ROWS - 1));
        assert_eq!(remaining, 0);

        let mut remaining = MAX_ROWS;
        assert!(!reserve_rows(&mut remaining, MAX_ROWS));
        assert_eq!(remaining, MAX_ROWS);
    }
}
