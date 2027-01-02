use super::{LayoutState, Logical, Rectangle, WindowId, Workspace, WorkspaceId};

pub(crate) struct WorkspaceView<'a> {
    pub id: WorkspaceId,
    pub index: usize,
    pub active: bool,
    pub(super) workspace: &'a Workspace,
    pub(super) layout: &'a LayoutState,
    pub(super) stack: &'a super::WorkspaceStack,
}

pub(crate) struct WindowView {
    pub id: WindowId,
    pub tile: Option<(usize, usize)>,
    pub column_display: Option<super::ColumnDisplay>,
    pub target: Option<Rectangle<f64, Logical>>,
}

#[derive(Clone, Copy)]
pub(crate) struct TabGroup<'a> {
    pub selected: usize,
    pub gap: i32,
    tiles: &'a [super::Tile],
}

impl TabGroup<'_> {
    pub fn len(&self) -> usize {
        self.tiles.len()
    }
    pub fn member(&self, index: usize) -> WindowId {
        self.tiles[index].id
    }
}

impl super::WorkspaceStack {
    // Rebind only when the parked workspace structure changes, not on each frame.
    pub(crate) fn departing_tabs(
        &self,
        workspace: WorkspaceId,
        id: WindowId,
        column: usize,
    ) -> Option<(isize, usize)> {
        let (row, ws) = self
            .above
            .iter()
            .rev()
            .enumerate()
            .map(|(i, ws)| (-(i as isize) - 1, ws))
            .chain(
                self.below
                    .iter()
                    .rev()
                    .enumerate()
                    .map(|(i, ws)| (i as isize + 1, ws)),
            )
            .find(|(_, ws)| ws.id == workspace)?;
        let selected = |col: &super::Column| col.tiles[col.focused].id == id;
        let column = if ws.columns.get(column).is_some_and(selected) {
            column
        } else {
            ws.columns.iter().position(selected)?
        };
        Some((row, column))
    }

    pub(crate) fn projected_tabs(
        &self,
        row: isize,
        column: usize,
        id: WindowId,
        position: crate::config::layout::TabPosition,
        projection: (f64, Rectangle<i32, smithay::utils::Physical>),
    ) -> Option<TabGroup<'_>> {
        use crate::config::layout::TabPosition::*;
        // Both stacks keep the nearest workspace at the end.
        let ws = match row {
            0 => &self.workspace,
            n if n < 0 => self.above.iter().rev().nth(n.unsigned_abs() - 1)?,
            n => self.below.iter().rev().nth(n as usize - 1)?,
        };
        // Overview placements have already materialized any deferred reflow.
        // Never clone a parked workspace just to draw a decoration.
        let ws = ws
            .deferred
            .as_ref()
            .and_then(|cache| cache.get())
            .map_or(ws, Box::as_ref);
        let col = ws.columns.get(column)?;
        if !col.has_tabs() || col.tiles[col.focused].id != id {
            return None;
        }
        // Area already accounts for pixel alignment and compressed margins.
        let a = self.area;
        let work = self.work_area;
        let (scale, visual) = projection;
        // Visual coordinates are relative to the projected workspace. A wide
        // column can consume the outer margin entirely. Between columns the
        // origin and the preceding width round independently at preview scale.
        let edge = |value| crate::output::pixel_position(value, scale) as i32;
        let room = match position {
            Left => visual.loc.x - edge(work.loc.x),
            Right => edge(work.loc.x + work.size.w) - visual.loc.x - visual.size.w,
            Top => visual.loc.y - edge(work.loc.y),
            Bottom => edge(work.loc.y + work.size.h) - visual.loc.y - visual.size.h,
        };
        let between =
            |width: f64| ((width + a.column_gap) * scale + 1e-7).floor() as i32 - edge(width);
        let pixels = match position {
            Left if column > 0 => between(ws.columns[column - 1].occupied_width),
            Right if column + 1 < ws.columns.len() => between(col.occupied_width),
            Left | Right => edge(a.column_gap),
            Top | Bottom => edge(a.row_gap),
        };
        let gap = pixels.min(room).max(0);
        Some(TabGroup {
            selected: col.focused,
            tiles: &col.tiles,
            gap,
        })
    }
}

impl LayoutState {
    pub(crate) fn window_members(&self) -> impl Iterator<Item = (WindowId, bool)> + '_ {
        self.all_workspaces().flat_map(Workspace::members)
    }

    pub(crate) fn workspaces(&self) -> impl Iterator<Item = WorkspaceView<'_>> {
        self.stack_workspaces(self.stack())
    }

    pub(crate) fn workspaces_for<'a>(
        &'a self,
        id: &crate::output::OutputId,
    ) -> impl Iterator<Item = WorkspaceView<'a>> + use<'a> {
        self.stack_for_output(id)
            .into_iter()
            .flat_map(|stack| self.stack_workspaces(stack))
    }

    fn stack_workspaces<'a>(
        &'a self,
        stack: &'a super::WorkspaceStack,
    ) -> impl Iterator<Item = WorkspaceView<'a>> {
        static EMPTY: std::sync::LazyLock<Workspace> = std::sync::LazyLock::new(Workspace::default);
        let leading = stack.leading_empty(self.empty_above_first);
        let active = stack.above.len() + 1 + usize::from(leading);
        leading
            .then(|| &*EMPTY)
            .into_iter()
            .chain(stack.above.iter())
            .chain(std::iter::once(&stack.workspace))
            .chain(stack.below.iter().rev())
            .enumerate()
            .map(move |(i, workspace)| WorkspaceView {
                id: if leading && i == 0 {
                    stack.leading_id
                } else {
                    workspace.id
                },
                index: i + 1,
                active: i + 1 == active,
                workspace,
                layout: self,
                stack,
            })
    }

    pub(crate) fn active_workspace_view(&self) -> WorkspaceView<'_> {
        WorkspaceView {
            id: self.workspace().id,
            index: self.workspace_index(),
            active: true,
            workspace: self.workspace(),
            layout: self,
            stack: self.stack(),
        }
    }

    // A hidden member's segment is painted together with its selected sibling.
    pub(crate) fn tab_indicator_owner(&self, id: WindowId) -> Option<WindowId> {
        self.options.tab_indicator?;
        for ws in self.all_workspaces() {
            let Some(slot) = ws.find(id) else { continue };
            let super::Slot::Tiled(index, _) = slot else {
                return None;
            };
            let col = &ws.columns[index];
            return col.has_tabs().then(|| col.tiles[col.focused].id);
        }
        None
    }

    #[cfg(test)]
    pub(crate) fn focused_view(&self) -> Option<WindowView> {
        self.active_workspace_view().selected_view()
    }
}

impl Workspace {
    // Neither shell membership nor rule matching needs placement or a reflow.
    fn members(&self) -> impl Iterator<Item = (WindowId, bool)> + '_ {
        self.columns
            .iter()
            .flat_map(|column| column.tiles.iter().map(|tile| (tile.id, false)))
            .chain(self.floating.iter().map(|item| (item.tile.id, true)))
    }
}

impl WorkspaceView<'_> {
    pub(crate) fn selected(&self) -> Option<WindowId> {
        self.workspace.selection()
    }

    pub(crate) fn selected_view(&self) -> Option<WindowView> {
        let ws = self.workspace;
        if ws.floating_active {
            Some(self.floating(ws.floating.last()?))
        } else {
            let column = ws.focused_column;
            Some(self.tiled(column, ws.columns.get(column)?.focused))
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.workspace
            .columns
            .iter()
            .map(|col| col.tiles.len())
            .sum::<usize>()
            + self.workspace.floating.len()
    }

    // Inactive workspaces have no live target: their constraints are applied
    // only when reactivated. Do not expose stale rectangles after an output change.
    fn tiled(&self, column: usize, row: usize) -> WindowView {
        let col = &self.workspace.columns[column];
        let target = (self.active && col.visible_rows().contains(&row)).then(|| {
            let mut rect = col.rect(row, self.stack.area);
            rect.loc.x -= self.stack.view_x();
            rect
        });
        WindowView {
            id: col.tiles[row].id,
            tile: Some((column + 1, row + 1)),
            column_display: Some(col.display),
            target,
        }
    }

    fn floating(&self, item: &super::Floating) -> WindowView {
        WindowView {
            id: item.tile.id,
            tile: None,
            column_display: None,
            target: self.active.then_some(item.rect),
        }
    }

    pub(crate) fn members(&self) -> impl Iterator<Item = (WindowId, bool)> + '_ {
        self.workspace.members()
    }

    pub(crate) fn windows(&self) -> impl Iterator<Item = WindowView> + '_ {
        self.workspace
            .columns
            .iter()
            .enumerate()
            .flat_map(move |(column, col)| {
                (0..col.tiles.len()).map(move |row| self.tiled(column, row))
            })
            .chain(
                self.workspace
                    .floating
                    .iter()
                    .map(|item| self.floating(item)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::Step::{Next, Prev};
    use crate::layout::WorkspaceTarget::Relative;

    #[test]
    fn indicators_fit_the_rounded_gap_and_compressed_outer_margins() {
        use crate::config::layout::TabPosition::*;
        let mut layout = LayoutState::default();
        layout.options.gaps = 2;
        let size = (800., 600.).into();
        layout.set_output_geometry(size, Rectangle::from_size(size), 1.25);
        for n in 1..=2 {
            layout.insert_window(WindowId::from_raw(n), Default::default());
        }
        assert!(layout.consume_or_expel(Prev));
        assert!(layout.set_column_display(Some(crate::layout::ColumnDisplay::Tabbed)));
        let id = layout.focused_window().unwrap();
        let gap = |l: &LayoutState, position| {
            let a = l.area();
            let visual =
                Rectangle::<f64, Logical>::new((a.left, a.top).into(), (a.width, a.height).into())
                    .to_physical_precise_round(1.25);
            l.stack()
                .projected_tabs(0, 0, id, position, (1.25, visual))
                .unwrap()
                .gap
        };
        assert_eq!(gap(&layout, Left), 3);
        let mut config = layout.options.clone();
        config.gaps = 1000;
        config.struts = crate::config::layout::Struts {
            top: 0,
            bottom: 0,
            left: 0,
            right: 0,
        };
        layout.reload_options(config);
        assert_eq!(gap(&layout, Left), 250);
        assert_eq!(gap(&layout, Right), 250);
        // The top and bottom share 375 physical pixels of margin.
        assert_eq!(gap(&layout, Top), 188);
        assert_eq!(gap(&layout, Bottom), 187);
    }

    #[test]
    fn projected_tab_gap_falls_back_inside_full_output_column() {
        use crate::config::layout::TabPosition::Left;
        let mut layout = LayoutState::default();
        layout.options.gaps = 2;
        let size = (800., 600.).into();
        layout.set_output_geometry(size, Rectangle::from_size(size), 1.25);
        layout.insert_window(WindowId::from_raw(1), Default::default());
        layout.insert_window(WindowId::from_raw(2), Default::default());
        assert!(layout.consume_or_expel(crate::layout::Step::Prev));
        assert!(layout.set_column_display(Some(crate::layout::ColumnDisplay::Tabbed)));
        let id = layout.focused_window().unwrap();
        let visual = Rectangle::from_size((600, 450).into());
        assert_eq!(
            layout
                .stack()
                .projected_tabs(0, 0, id, Left, (0.75, visual))
                .unwrap()
                .gap,
            0
        );
    }

    #[test]
    fn snapshots_keep_workspace_order_and_omit_parked_geometry() {
        let id = WindowId::from_raw;
        let mut l = LayoutState::default();
        l.set_viewport((1200., 800.).into());
        for n in 1..=3 {
            l.insert_window(id(n), Default::default());
            l.switch_workspace(Relative(Next), None);
        }
        assert!(l.focused_view().is_none());
        for _ in 0..2 {
            l.switch_workspace(Relative(Prev), None);
        }
        l.toggle_floating();
        let focus = l.focused_view().unwrap();
        assert_eq!(focus.id, id(2));
        assert_eq!(focus.tile, None);
        assert_eq!(focus.target.unwrap(), l.geometry(id(2)).unwrap());
        for (n, ws) in (1..=3).zip(l.workspaces()) {
            assert_eq!(ws.selected(), Some(id(n)));
            assert_eq!(ws.index, n as usize);
            let item = ws.windows().next().unwrap();
            assert_eq!(item.id, id(n));
            assert_eq!(item.target.is_some(), n == 2);
        }
        l.remove_window(id(1));
        assert_eq!(l.workspaces().last().unwrap().selected(), Some(id(3)));
    }
}
