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
