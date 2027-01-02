use std::num::NonZeroUsize;

use smithay::utils::Point;

use super::{
    Area, LayoutState, Logical, Rectangle, Slot, WindowId, Workspace, WorkspaceId, WorkspaceTarget,
    WorkspaceView, workspaces::Moved,
};

pub(crate) struct WorkspacePreview<'a> {
    id: WorkspaceId,
    ws: &'a Workspace,
    area: Area,
}

impl<'a> WorkspaceView<'a> {
    pub(crate) fn preview(&self) -> WorkspacePreview<'a> {
        let area = self.stack.area;
        let ws: &Workspace = match &self.workspace.deferred {
            None => self.workspace,
            Some(cache) => cache.get_or_init(|| {
                let mut ws = Box::new(self.workspace.clone());
                ws.deferred = None;
                let centered = self.layout.centered(&ws);
                ws.reflow(area, self.stack.work_area(), centered);
                ws
            }),
        };
        WorkspacePreview {
            id: self.id,
            ws,
            area,
        }
    }
}

// Use identities rather than slots: a close, map, or move can intervene between
// the last pointer motion and button release.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DropTarget {
    Column(WorkspaceId, Option<WindowId>), // before this column, or append
    Row(WorkspaceId, WindowId, bool),      // after the anchor if true
    Between(WorkspaceId, WorkspaceId),
    Above(WorkspaceId),
    Below(WorkspaceId),
}

impl WorkspacePreview<'_> {
    pub(crate) fn view_x(&self) -> f64 {
        self.ws.view_x()
    }

    // Let either outermost column reach the center, but never pan the strip
    // entirely off screen. Preserve the saved view even if it isn't centered.
    pub(crate) fn clamp_pan(&self, pan: f64, width: f64) -> f64 {
        let columns = &self.ws.columns;
        let (Some(first), Some(last)) = (columns.first(), columns.last()) else {
            return 0.;
        };
        let center = self.view_x() + width / 2.;
        let left = first.x + (first.occupied_width / 2.).min(width / 2.) - center;
        let right =
            last.x + last.occupied_width - (last.occupied_width / 2.).min(width / 2.) - center;
        pan.clamp(left.min(0.), right.max(0.))
    }

    // Front to back, in coordinates relative to the unscaled workspace viewport.
    pub(crate) fn placements(
        &self,
        min_x: f64,
        max_x: f64,
    ) -> impl Iterator<Item = (WindowId, Rectangle<f64, Logical>, bool, Option<usize>)> + '_ {
        let view = self.view_x();
        let columns = &self.ws.columns;
        let first = columns.partition_point(|c| c.x + c.occupied_width <= min_x + view);
        let last = first + columns[first..].partition_point(|c| c.x < max_x + view);
        // Floating windows stay in the viewport, independent of column panning.
        let floats = self
            .ws
            .floating
            .iter()
            .rev()
            .map(|item| (item.tile.id, item.rect, true, None));
        floats.chain(self.ws.placements_in_columns(self.area, first, last).map(
            move |(id, mut rect, tabs)| {
                rect.loc.x -= view;
                (id, rect, false, tabs)
            },
        ))
    }

    pub(crate) fn drop_target(
        &self,
        point: Point<f64, Logical>,
    ) -> (DropTarget, Rectangle<f64, Logical>) {
        const BAR: f64 = 8.;
        let columns = &self.ws.columns;
        let view = self.view_x();
        let x = point.x + view;
        // Reserve the outer quarters for inserting a column. In the middle,
        // compare against visible row centers, including just the selected tab.
        let i = columns.partition_point(|c| c.x + c.occupied_width * 0.75 < x);
        if let Some(col) = columns.get(i)
            && x >= col.x + col.occupied_width * 0.25
        {
            let mut rows = col.visible_rows();
            let last = rows.end - 1;
            let before = rows.find(|&row| {
                let rect = col.rect(row, self.area);
                point.y < rect.loc.y + rect.size.h / 2.
            });
            let row = before.unwrap_or(last);
            let rect = col.rect(row, self.area);
            let y = if before.is_none() {
                rect.loc.y + rect.size.h
            } else if row > col.visible_rows().start {
                let prev = col.rect(row - 1, self.area);
                (prev.loc.y + prev.size.h + rect.loc.y) / 2.
            } else {
                rect.loc.y
            };
            return (
                DropTarget::Row(self.id, col.tiles[row].id, before.is_none()),
                Rectangle::new(
                    (col.x - view, y - BAR / 2.).into(),
                    (col.occupied_width, BAR).into(),
                ),
            );
        }
        let anchor = columns.get(i).map(|col| col.tiles[col.focused].id);
        let x = if i > 0 {
            let prev = &columns[i - 1];
            prev.x + prev.occupied_width + self.area.column_gap / 2. - view
        } else if columns.is_empty() {
            self.area.left
        } else {
            -view - self.area.column_gap / 2.
        };
        (
            DropTarget::Column(self.id, anchor),
            Rectangle::new(
                (x - BAR / 2., self.area.top).into(),
                (BAR, self.area.height).into(),
            ),
        )
    }
}

impl LayoutState {
    pub(crate) fn drop_target(
        &self,
        point: smithay::utils::Point<f64, Logical>,
    ) -> (DropTarget, Rectangle<f64, Logical>) {
        self.active_workspace_view().preview().drop_target(point)
    }

    pub(crate) fn clear_workspace_previews(&mut self) {
        let stack = self.stack_mut();
        for ws in stack.above.iter_mut().chain(&mut stack.below) {
            if let Some(cache) = &mut ws.deferred {
                cache.take();
            }
        }
    }

    pub(crate) fn active_workspace_id(&self) -> WorkspaceId {
        self.workspace().id
    }

    pub(crate) fn workspace_count(&self) -> usize {
        self.workspace_index() + self.below().len()
    }

    pub(crate) fn active_workspace_index(&self) -> usize {
        self.workspace_index() - 1
    }

    pub(crate) fn select_workspace(&mut self, id: WorkspaceId) -> bool {
        let index = self.workspaces().find(|ws| ws.id == id).map(|ws| ws.index);
        let Some(index) = index else { return false };
        index == self.workspace_index()
            || self.switch_workspace(
                WorkspaceTarget::Index(NonZeroUsize::new(index).unwrap()),
                None,
            )
    }

    // Validate all identities before changing selection or detaching a window.
    // Resolve indices against the pre-drop layout, then account for the source
    // disappearing only when source and destination are the same workspace.
    pub(crate) fn drop_window(
        &mut self,
        id: WindowId,
        target: DropTarget,
        float_loc: Point<f64, Logical>,
    ) -> bool {
        if !self.workspaces().any(|ws| ws.workspace.find(id).is_some()) {
            return false;
        }
        let (mut column, row) = match target {
            DropTarget::Column(dest, None) => {
                if !self.select_workspace(dest) {
                    return false;
                }
                (self.workspace().columns.len(), None)
            }
            DropTarget::Column(dest, Some(anchor)) | DropTarget::Row(dest, anchor, _) => {
                let slot = self
                    .workspaces()
                    .find(|ws| ws.id == dest)
                    .and_then(|ws| ws.workspace.find(anchor));
                let Some(Slot::Tiled(col, row)) = slot else {
                    return false;
                };
                if !self.select_workspace(dest) {
                    return false;
                }
                let row = match target {
                    DropTarget::Row(_, _, after) => Some(row + usize::from(after)),
                    _ => None,
                };
                (col, row)
            }
            _ => {
                if !self.open_gap(target) {
                    return false;
                }
                (0, None)
            }
        };
        let view = self.view_x();
        let moved = if let Some(slot) = self.workspace().find(id) {
            if let Slot::Tiled(src, from) = slot {
                let ws = self.workspace_mut();
                let col = &mut ws.columns[src];
                if src == column
                    && let Some(to) = row
                {
                    // Reorder in place, preserving manual heights and weights.
                    let tile = col.tiles.remove(from);
                    col.focused = to - usize::from(from < to);
                    col.tiles.insert(col.focused, tile);
                    ws.focused_column = src;
                    ws.floating_active = false;
                    ws.screen_x = col.x - view;
                    self.reflow_workspace();
                    return true;
                }
                if src < column && col.tiles.len() == 1 {
                    column -= 1;
                }
            }
            self.workspace_mut().extract_window(slot)
        } else {
            self.edit_hidden(id, Workspace::extract_window)
        };
        match moved {
            Moved::Floating(mut item) => {
                item.rect.loc = float_loc;
                item.reflow(self.work_area());
                self.workspace_mut().raise_float(item);
            }
            Moved::Column(mut incoming) => {
                let ws = self.workspace_mut();
                if let Some(row) = row {
                    let col = &mut ws.columns[column];
                    col.tiles.insert(row, incoming.tiles.pop().unwrap());
                    col.focused = row;
                } else {
                    ws.columns.insert(column, incoming);
                }
                ws.focused_column = column;
                ws.floating_active = false;
                self.reflow_workspace();
                self.workspace_mut().screen_x = self.workspace().columns[column].x - view;
                self.fit_active();
            }
        }
        true
    }

    fn open_gap(&mut self, target: DropTarget) -> bool {
        let (anchor, before) = match target {
            DropTarget::Above(id) if self.workspaces().next().is_some_and(|ws| ws.id == id) => {
                (id, true)
            }
            DropTarget::Below(id) if self.workspaces().last().is_some_and(|ws| ws.id == id) => {
                (id, false)
            }
            DropTarget::Between(above, below) => {
                let mut rows = self.workspaces();
                if !rows.any(|ws| ws.id == above) || rows.next().is_none_or(|ws| ws.id != below) {
                    return false;
                }
                (above, false)
            }
            _ => return false,
        };
        if !self.select_workspace(anchor) {
            return false;
        }
        // Reuse a leading or trailing empty slot instead of parking an empty
        // workspace in the occupied stacks.
        if self.focused_window().is_some() {
            let current = std::mem::take(self.workspace_mut());
            if before {
                self.below_mut().push(current);
            } else {
                self.above_mut().push(current);
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{ColumnDisplay, Limits};

    fn pair() -> LayoutState {
        let mut l = LayoutState::default();
        l.set_viewport((1200., 800.).into());
        for n in [1, 2] {
            l.insert_window(WindowId::from_raw(n), Limits::default());
        }
        l
    }

    #[test]
    fn partial_columns_are_visible_outside_the_normal_viewport() {
        let mut l = pair();
        let id = WindowId::from_raw;
        l.insert_window(id(3), Limits::default());
        l.insert_window(id(4), Limits::default());
        let preview = l.workspaces().next().unwrap().preview();
        let first = l.geometry(id(1)).unwrap();
        let right = first.loc.x + first.size.w - l.view_x();
        assert!(right < 0.);
        let (window, rect, _, _) = preview.placements(right - 1., right).next().unwrap();
        assert_eq!(window, id(1));
        assert_eq!(rect.loc.x + rect.size.w, right);
        assert!(preview.placements(right, right + 1.).next().is_none());
    }

    #[test]
    fn panning_stops_at_the_outer_columns() {
        let l = pair();
        let preview = l.workspaces().next().unwrap().preview();
        let left = preview.clamp_pan(-1e6, 1200.);
        let right = preview.clamp_pan(1e6, 1200.);
        assert!(left < right);
        for (pan, id) in [(left, 1), (right, 2)] {
            let center = 600. + pan;
            let (window, rect, _, _) = preview.placements(center, center + 1.).next().unwrap();
            assert_eq!(window, WindowId::from_raw(id));
            assert!((rect.loc.x + rect.size.w / 2. - center).abs() < 1e-9);
        }
    }

    #[test]
    fn hidden_preview_honors_new_constraints_without_activation_or_ipc_targets() {
        let mut l = pair();
        let id = WindowId::from_raw;
        let top = l.workspace().id;
        assert!(l.switch_workspace(WorkspaceTarget::Relative(crate::layout::Step::Next), None));
        l.insert_window(id(3), Limits::default());
        l.set_viewport((1440., 900.).into());
        let preview = |l: &LayoutState| {
            let ws = l.workspaces().next().unwrap();
            assert!(ws.windows().all(|win| win.target.is_none()));
            ws.preview()
                .placements(-2000., 2000.)
                .find(|w| w.0 == id(2))
                .unwrap()
                .1
        };
        assert_eq!(preview(&l).size.w, l.geometry(id(3)).unwrap().size.w);
        l.update_limits(
            id(2),
            Limits {
                min: (880, 0).into(),
                ..Default::default()
            },
        );
        let rect = preview(&l);
        assert_eq!(rect.size.w, 880.);
        assert_eq!(l.focused_window(), Some(id(3)));
        assert!(l.select_workspace(top));
        assert_eq!(l.focused_view().unwrap().target, Some(rect));
    }

    #[test]
    fn hidden_transfers_and_dialogs_invalidate_preview_geometry() {
        let mut l = pair();
        let id = WindowId::from_raw;
        let top = l.workspace().id;
        assert!(l.consume_or_expel(crate::layout::Step::Prev));
        assert!(l.switch_workspace(
            WorkspaceTarget::Relative(crate::layout::Step::Next),
            Some(crate::layout::Selection::Window)
        ));
        let front = |l: &LayoutState| {
            let preview = l.workspaces().next().unwrap().preview();
            preview.placements(0., 1200.).next().unwrap()
        };
        let (window, tile, floating, _) = front(&l);
        assert_eq!(window, id(1));
        assert!(!floating);
        assert_eq!(tile.size.h, l.geometry(id(2)).unwrap().size.h);
        l.insert_floating(id(3), Limits::default(), (300., 200.).into(), id(1));
        let (window, _, floating, _) = front(&l);
        assert_eq!(window, id(3));
        assert!(floating);
        l.remove_window(id(3));
        assert_eq!(front(&l).1, tile);
        l.clear_workspace_previews();
        assert!(l.select_workspace(top));
        assert_eq!(l.focused_view().unwrap().target, Some(tile));
    }

    #[test]
    fn drop_reindexes_columns_and_reorders_rows_including_tabs() {
        let mut l = pair();
        let id = WindowId::from_raw;
        let ws = l.workspace().id;
        let point = Point::default();
        let preview = l.workspaces().next().unwrap().preview();
        let rect = l.focused_view().unwrap().target.unwrap();
        let (target, _) = preview
            .drop_target((rect.loc.x + rect.size.w / 2., rect.loc.y + rect.size.h - 1.).into());
        assert!(l.drop_window(id(1), target, point));
        assert!(l.ids().eq([id(2), id(1)]));
        assert_eq!(l.focused_view().unwrap().tile, Some((1, 2)));
        assert!(l.drop_window(id(1), DropTarget::Row(ws, id(2), false), point));
        assert!(l.ids().eq([id(1), id(2)]));
        l.set_column_display(Some(ColumnDisplay::Tabbed));
        let preview = l.workspaces().next().unwrap().preview();
        assert!(preview.placements(0., 1200.).map(|w| w.0).eq([id(1)]));
        assert!(l.drop_window(id(1), DropTarget::Column(ws, None), point));
        assert_eq!(l.focused_view().unwrap().tile, Some((2, 1)));
    }

    #[test]
    fn gap_creation_preserves_neighbors_and_rejects_stale_releases() {
        let mut l = pair();
        let id = WindowId::from_raw;
        let top = l.workspace().id;
        assert!(l.switch_workspace(WorkspaceTarget::Relative(crate::layout::Step::Next), None));
        l.insert_window(id(3), Limits::default());
        let bottom = l.workspace().id;
        let gap = DropTarget::Between(top, bottom);
        assert!(l.drop_window(id(1), gap, Point::default()));
        assert!(
            l.workspaces()
                .map(|ws| ws.selected())
                .eq([2, 1, 3].map(|n| Some(id(n))))
        );
        assert!(!l.drop_window(id(3), gap, Point::default()));
        assert!(!l.drop_window(id(3), DropTarget::Row(top, id(1), false), Point::default()));
        assert_eq!(l.focused_window(), Some(id(1)));
        assert!(l.drop_window(id(1), DropTarget::Above(top), Point::default()));
        assert!(
            l.workspaces()
                .map(|ws| ws.selected())
                .eq([1, 2, 3].map(|n| Some(id(n))))
        );
    }

    #[test]
    fn floating_drop_clamps_to_destination_and_preserves_layer() {
        let mut l = pair();
        let id = WindowId::from_raw;
        l.insert_floating(id(3), Limits::default(), (200., 100.).into(), id(2));
        let top = l.workspace().id;
        assert!(l.drop_window(id(3), DropTarget::Below(top), (1100., -10.).into()));
        assert!(l.floating_active());
        assert_eq!(l.geometry(id(3)).unwrap().loc, (1000., 0.).into());
        assert!(l.drop_window(id(3), DropTarget::Row(top, id(1), true), (55., 70.).into()));
        assert!(l.floating_active());
        assert_eq!(l.geometry(id(3)).unwrap().loc, (55., 70.).into());
        assert_eq!(l.workspaces().count(), 1);
    }
}
