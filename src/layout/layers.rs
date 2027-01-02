use super::{
    Column, Floating, FocusDirection, LayoutState, Limits, Logical, Resize, Size, Tile, Width,
    WindowId, Workspace,
};

impl Workspace {
    pub(super) fn raise_float(&mut self, item: Floating) {
        self.floating.push(item);
        self.floating_active = true;
    }
}

impl LayoutState {
    pub(crate) fn floating_active(&self) -> bool {
        self.workspace().floating_active
    }
    pub(crate) fn is_floating(&self, id: WindowId) -> bool {
        self.all_workspaces()
            .any(|ws| ws.floating.iter().any(|item| item.tile.id == id))
    }

    pub(crate) fn switch_layer(&mut self) -> bool {
        let ws = self.workspace_mut();
        if ws.columns.is_empty() || ws.floating.is_empty() {
            return false;
        }
        ws.floating_active = !ws.floating_active;
        true
    }

    pub(crate) fn cycle_floating(&mut self) -> bool {
        let ws = self.workspace_mut();
        if ws.floating.is_empty() {
            return false;
        }
        if ws.floating_active {
            if ws.floating.len() == 1 {
                return false;
            }
            ws.floating.rotate_left(1);
        }
        ws.floating_active = true;
        true
    }

    /// Returns whether the dialog joined the current workspace.
    pub(crate) fn insert_floating(
        &mut self,
        id: WindowId,
        limits: Limits,
        size: Size<f64, Logical>,
        parent: WindowId,
    ) -> bool {
        let item = Floating::new(Tile::new(id, limits, size.w as i32), size, self.work_area());
        if self.workspace().find(parent).is_some() {
            self.workspace_mut().raise_float(item);
            true
        } else {
            self.edit_hidden(parent, |ws, _| ws.raise_float(item));
            false
        }
    }

    pub(crate) fn insert_floating_root(
        &mut self,
        id: WindowId,
        limits: Limits,
        size: Size<f64, Logical>,
    ) {
        let item = Floating::new(Tile::new(id, limits, size.w as i32), size, self.work_area());
        self.workspace_mut().raise_float(item);
    }

    // The caller already has the selected id. Only a surviving stack needs
    // reconfiguration in addition to the window changing layers.
    pub(crate) fn toggle_floating(&mut self) -> Option<usize> {
        let work_area = self.work_area();
        let ws = self.workspace_mut();
        if ws.floating_active {
            let item = ws.take_float(ws.floating.len() - 1);
            self.insert_column(Column::single(
                item.tile,
                Width::Fixed(item.rect.size.w),
                false,
                self.options.default_column_display,
            ));
            return None;
        }
        let index = ws.focused_column;
        let column = ws.columns.get(index)?;
        let row = column.focused;
        let size = column.requested_size(&column.tiles[row]).to_f64();
        let (mut tile, empty) = ws.take_row(index, row);
        tile.weight = 1.;
        ws.raise_float(Floating::new(tile, size, work_area));
        self.reflow_after_removal(index, empty)
    }

    pub(crate) fn float_move_target(
        &self,
        direction: FocusDirection,
    ) -> Option<smithay::utils::Point<f64, Logical>> {
        self.workspace()
            .floating
            .last()?
            .move_target(direction, self.work_area())
    }

    pub(crate) fn move_float(&mut self, target: smithay::utils::Point<f64, Logical>) {
        self.workspace_mut().floating.last_mut().unwrap().rect.loc = target;
    }

    pub(crate) fn resize_float(&mut self, change: Resize) -> bool {
        let work_area = self.work_area();
        let (stack, options) = self.stack_and_options();
        stack
            .workspace
            .floating
            .last_mut()
            .unwrap()
            .resize(change, work_area, options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::Step::{Next, Prev};
    use crate::layout::{Selection, WorkspaceTarget::Relative};

    #[test]
    fn detach_reflows_siblings_and_floating_focus_survives_workspace_changes() {
        let id = WindowId::from_raw;
        let mut l = LayoutState::centered_fixture();
        l.set_viewport((1200., 800.).into());
        for i in 1..=2 {
            l.insert_window(id(i), Limits::default());
        }
        l.consume_or_expel(crate::layout::Step::Prev);
        l.toggle_floating();
        assert_eq!(l.focused_window(), Some(id(2)));
        assert_eq!(l.geometry(id(1)).unwrap().size.h, 752.);
        l.move_float(l.float_move_target(FocusDirection::Left).unwrap());
        let rect = l.geometry(id(2)).unwrap();
        assert!(l.switch_layer());
        assert_eq!(l.focused_window(), Some(id(1)));
        assert!(l.focus_window(id(2)));
        assert!(!l.switch_workspace(Relative(Next), Some(Selection::Column)));
        assert!(l.switch_workspace(Relative(Next), Some(Selection::Window)));
        assert_eq!(l.geometry(id(2)), Some(rect));
        let source = l.active_workspace_id();
        assert!(l.switch_workspace(Relative(Next), Some(Selection::Window)));
        assert_ne!(l.active_workspace_id(), source);
        assert_eq!(l.geometry(id(2)), Some(rect));
        assert!(l.switch_workspace(Relative(Prev), None));
        assert_eq!(l.focused_window(), Some(id(1)));
        l.update_limits(
            id(2),
            Limits {
                min: (700, 0).into(),
                ..Default::default()
            },
        );
        assert!(l.switch_workspace(Relative(Next), None));
        assert_eq!(l.geometry(id(2)).unwrap().size.w, 700.);
        l.toggle_floating();
        assert!(!l.floating_active());
        assert_eq!(l.geometry(id(2)).unwrap().size.h, 752.);
    }

    #[test]
    fn background_dialog_joins_its_parent_without_stealing_focus() {
        let id = WindowId::from_raw;
        let mut l = LayoutState::default();
        l.set_viewport((1200., 800.).into());
        l.insert_window(id(1), Limits::default());
        l.switch_workspace(Relative(Next), None);
        l.insert_window(id(2), Limits::default());
        l.insert_floating(id(3), Limits::default(), (320., 240.).into(), id(1));
        assert_eq!(l.focused_window(), Some(id(2)));
        assert!(l.geometry(id(3)).is_none());
        assert!(l.is_floating(id(3)));
        assert!(!l.is_floating(id(1)));
        let first = crate::output::OutputId("DP-1".into());
        l.bind_output(first.clone());
        l.bind_output(crate::output::OutputId("DP-2".into()));
        assert!(l.is_floating(id(3)));
        l.bind_output(first);
        l.switch_workspace(Relative(Prev), None);
        assert_eq!(l.focused_window(), Some(id(3)));
        assert_eq!(l.geometry(id(3)).unwrap().loc, (440., 280.).into());
        l.remove_window(id(3));
        assert_eq!(l.focused_window(), Some(id(1)));
    }

    #[test]
    fn floating_order_and_focus_are_repaired_when_either_layer_disappears() {
        let id = WindowId::from_raw;
        let mut l = LayoutState::default();
        l.set_viewport((1200., 800.).into());
        l.insert_window(id(1), Limits::default());
        for i in 2..=3 {
            l.insert_floating(id(i), Limits::default(), (400., 300.).into(), id(1));
        }
        assert!(l.cycle_floating());
        assert_eq!(l.focused_window(), Some(id(2)));
        assert!(l.focus_window(id(3)));
        let mut items = l.stack().floating_placements(-121.);
        let (top, rect) = items.next().unwrap();
        assert_eq!(top, id(3));
        assert_eq!(rect.loc.x + 121., 400.);
        drop(items);
        l.remove_window(id(3));
        assert_eq!(l.focused_window(), Some(id(2)));
        l.switch_layer();
        l.remove_window(id(1));
        assert_eq!(l.focused_window(), Some(id(2)));
        l.switch_workspace(Relative(Next), None);
        l.remove_window(id(2));
        assert!(!l.switch_workspace(Relative(Prev), None));
    }
}
