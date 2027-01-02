use super::{Column, Floating, LayoutState, Limits, Tile, WindowId, Workspace};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Selection {
    Window,
    Column,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WorkspaceTarget {
    Relative(super::Step),
    Index(std::num::NonZeroUsize),
}

pub(super) enum Slot {
    Tiled(usize, usize),
    Floating(usize),
}

pub(super) enum Moved {
    Column(Column),
    Floating(Floating),
}

impl Workspace {
    pub(super) fn find(&self, id: WindowId) -> Option<Slot> {
        if let Some(index) = self.floating.iter().rposition(|f| f.tile.id == id) {
            return Some(Slot::Floating(index));
        }
        self.columns.iter().enumerate().find_map(|(index, col)| {
            col.tiles
                .iter()
                .position(|tile| tile.id == id)
                .map(|row| Slot::Tiled(index, row))
        })
    }

    pub(super) fn empty(&self) -> bool {
        self.columns.is_empty() && self.floating.is_empty()
    }

    pub(super) fn set_limits(&mut self, slot: &Slot, limits: Limits) {
        match *slot {
            Slot::Tiled(col, row) => self.columns[col].tiles[row].limits = limits,
            Slot::Floating(i) => self.floating[i].tile.limits = limits,
        }
    }

    fn remove_column(&mut self, index: usize) -> Column {
        let column = self.columns.remove(index);
        if index < self.focused_column || self.focused_column == self.columns.len() {
            self.focused_column = self.focused_column.saturating_sub(1);
        }
        if self.columns.is_empty() {
            self.floating_active = !self.floating.is_empty();
        }
        column
    }

    pub(super) fn take_float(&mut self, index: usize) -> Floating {
        let item = self.floating.remove(index);
        if self.floating.is_empty() {
            self.floating_active = false;
        }
        item
    }

    pub(super) fn take_row(&mut self, index: usize, row: usize) -> (Tile, bool) {
        let col = &mut self.columns[index];
        let tile = col.take_tile(row);
        let empty = col.tiles.is_empty();
        if empty {
            self.remove_column(index);
        }
        (tile, empty)
    }

    pub(super) fn extract(&mut self, transfer: Selection) -> Option<Moved> {
        if self.floating_active {
            return (transfer == Selection::Window)
                .then(|| Moved::Floating(self.take_float(self.floating.len() - 1)));
        }
        let index = self.focused_column;
        let row = self.columns.get(index)?.focused;
        if transfer == Selection::Column {
            return Some(Moved::Column(self.remove_column(index)));
        }
        Some(self.extract_window(Slot::Tiled(index, row)))
    }

    pub(super) fn extract_window(&mut self, slot: Slot) -> Moved {
        let (index, row) = match slot {
            Slot::Floating(i) => return Moved::Floating(self.take_float(i)),
            Slot::Tiled(index, row) => (index, row),
        };
        let source = &mut self.columns[index];
        if source.tiles.len() == 1 {
            return Moved::Column(self.remove_column(index));
        }
        let mut tile = source.take_tile(row);
        tile.weight = 1.;
        Moved::Column(Column::single(
            tile,
            source.width,
            source.full_width,
            source.display,
        ))
    }
}

impl LayoutState {
    pub(crate) fn move_workspace(&mut self, step: super::Step) -> bool {
        // Keep the active workspace in place and move its neighbor past it.
        if self.workspace().empty() {
            return false;
        }
        let stack = self.stack_mut();
        let (from, to) = match step {
            super::Step::Next => (&mut stack.below, &mut stack.above),
            super::Step::Prev => (&mut stack.above, &mut stack.below),
        };
        let Some(neighbor) = from.pop() else {
            return false;
        };
        to.push(neighbor);
        true
    }

    // Stacks store only occupied workspaces. Once an empty first workspace
    // becomes active it supplies the leading slot itself, even at startup.
    pub(super) fn leading_empty(&self) -> bool {
        self.stack().leading_empty(self.empty_above_first)
    }

    pub(super) fn workspace_index(&self) -> usize {
        self.above().len() + 1 + usize::from(self.leading_empty())
    }

    pub(crate) fn switch_workspace(
        &mut self,
        target: WorkspaceTarget,
        transfer: Option<Selection>,
    ) -> bool {
        self.navigate_workspace(target, transfer).is_some()
    }

    // Measure before extraction: moving the last tile removes the source row.
    pub(crate) fn navigate_workspace(
        &mut self,
        target: WorkspaceTarget,
        transfer: Option<Selection>,
    ) -> Option<isize> {
        let apply = self.plan_workspace(target, transfer)?;
        Some(apply(self))
    }

    pub(crate) fn plan_workspace(
        &self,
        target: WorkspaceTarget,
        transfer: Option<Selection>,
    ) -> Option<impl FnOnce(&mut Self) -> isize + use<>> {
        if transfer.is_some()
            && (self.workspace().empty()
                || (transfer == Some(Selection::Column) && self.floating_active()))
        {
            return None;
        }
        let (down, end, distance) = match target {
            WorkspaceTarget::Relative(super::Step::Prev) => (false, self.above().len(), -1),
            WorkspaceTarget::Relative(super::Step::Next) => (true, self.below().len(), 1),
            WorkspaceTarget::Index(index) => {
                let current = self.workspace_index();
                let tail = current + self.below().len() + 1;
                let destination = index.get();
                if destination == current || destination > tail {
                    return None;
                }
                let (down, end) = if destination < current {
                    (false, destination - usize::from(self.leading_empty()))
                } else {
                    (true, tail - destination)
                };
                (down, end, destination as isize - current as isize)
            }
        };
        if end == 0 {
            if !down && !self.leading_empty() {
                return None;
            }
            // Only the leading empty slot can jump past occupied workspaces to the tail.
            if down
                && self.workspace().empty()
                && !(self.empty_above_first && self.above().is_empty() && !self.below().is_empty())
            {
                return None;
            }
        }
        Some(move |layout: &mut Self| {
            let moved = transfer.map(|selection| {
                layout
                    .workspace_mut()
                    .extract(selection)
                    .expect("validated selection")
            });
            layout.enter_workspace(down, end, moved.is_some());
            match moved {
                Some(Moved::Column(column)) => layout.insert_column(column),
                Some(Moved::Floating(item)) => layout.workspace_mut().raise_float(item),
                None => {}
            }
            distance
        })
    }

    fn enter_workspace(&mut self, down: bool, end: usize, transferring: bool) {
        // A leading slot becomes a real workspace on entry. Park its ID again
        // when leaving it empty, but not when moving the last window out of
        // the first occupied workspace (the leading slot already exists then).
        let park_leading = down && !transferring && self.empty_above_first && !self.leading_empty();
        let stack = self.stack_mut();
        let (workspace, next, previous) = if down {
            (&mut stack.workspace, &mut stack.below, &mut stack.above)
        } else {
            (&mut stack.workspace, &mut stack.above, &mut stack.below)
        };
        if park_leading {
            stack.leading_id = workspace.id;
        }
        // Move intervening workspaces straight to the opposite stack. Only
        // the destination needs its deferred geometry changes applied.
        let mut crossing = next.drain(end.saturating_sub(1)..);
        let destination = if end == 0 {
            let mut empty = Workspace::default();
            if !down {
                std::mem::swap(&mut empty.id, &mut stack.leading_id);
            }
            empty
        } else {
            crossing.next().unwrap()
        };
        let mut source = std::mem::replace(workspace, destination);
        if !source.empty() {
            if transferring {
                source.deferred = Some(Default::default());
            }
            previous.push(source);
        }
        previous.extend(crossing.rev());
        if let Some(deferred) = workspace.deferred.take() {
            if let Some(preview) = deferred.into_inner() {
                *workspace = *preview;
            } else {
                self.reflow_workspace();
            }
        }
    }

    pub(crate) fn focus_hidden_window(&mut self, id: WindowId) -> bool {
        let Some((down, index, slot)) = self.find_hidden(id) else {
            return false;
        };
        self.enter_workspace(down, index + 1, false);
        self.focus_slot(slot);
        true
    }

    fn find_hidden(&self, id: WindowId) -> Option<(bool, usize, Slot)> {
        for (down, stack) in [(false, self.above()), (true, self.below())] {
            for (index, ws) in stack.iter().enumerate().rev() {
                if let Some(slot) = ws.find(id) {
                    return Some((down, index, slot));
                }
            }
        }
        None
    }

    pub(super) fn edit_hidden<R>(
        &mut self,
        id: WindowId,
        edit: impl FnOnce(&mut Workspace, Slot) -> R,
    ) -> R {
        let (down, index, slot) = self
            .find_hidden(id)
            .expect("mapped window must belong to a workspace");
        let stack = if down {
            self.below_mut()
        } else {
            self.above_mut()
        };
        let result = edit(&mut stack[index], slot);
        if stack[index].empty() {
            stack.remove(index);
        } else {
            stack[index].deferred = Some(Default::default());
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::{LayoutState, Selection::*, WorkspaceTarget::*};
    use crate::layout::Step::{Next, Prev};
    use crate::{
        layout::{Limits, Resize},
        window::WindowId,
    };

    #[test]
    fn transferring_the_last_window_preserves_navigation_direction() {
        let mut layout = LayoutState::centered_fixture();
        layout.set_viewport((1000., 800.).into());
        layout.insert_window(WindowId::from_raw(1), Default::default());
        assert!(layout.switch_workspace(Relative(Next), None));
        layout.insert_window(WindowId::from_raw(2), Default::default());
        assert!(layout.switch_workspace(Relative(Prev), None));
        let before = layout.workspace_index();
        assert_eq!(
            layout.navigate_workspace(Relative(Next), Some(Window)),
            Some(1)
        );
        assert_eq!(layout.workspace_index(), before);
    }

    #[test]
    fn empty_tail_is_unique_and_hidden_windows_can_exit_or_change_limits() {
        let mut l = LayoutState::centered_fixture();
        let id = WindowId::from_raw;
        l.set_viewport((1200., 800.).into());
        assert!(!l.switch_workspace(Relative(Next), None));
        for i in 1..=3 {
            l.insert_window(id(i), Default::default());
        }
        l.focus_window(id(2));
        assert!(l.switch_workspace(Relative(Next), None));
        assert!(!l.switch_workspace(Relative(Next), None));
        assert!(!l.focus_window(id(1)));
        assert!(l.geometry(id(2)).is_none());
        l.remove_window(id(1));
        l.update_limits(
            id(2),
            Limits {
                min: (950, 0).into(),
                ..Default::default()
            },
        );
        l.set_viewport((1440., 900.).into());
        assert!(l.switch_workspace(Relative(Prev), None));
        assert_eq!(l.focused_window(), Some(id(2)));
        assert_eq!(l.geometry(id(2)).unwrap().size.w, 950.);
        assert_eq!(l.geometry(id(3)).unwrap().size.w, 688.);
        assert!(l.switch_workspace(Relative(Next), None));
        l.remove_window(id(2));
        l.remove_window(id(3));
        assert!(!l.switch_workspace(Relative(Prev), None));
    }

    #[test]
    fn jumping_across_workspaces_preserves_order_and_drops_the_empty_tail() {
        let mut l = LayoutState::centered_fixture();
        let id = WindowId::from_raw;
        l.set_viewport((1200., 800.).into());
        for n in 1..=4 {
            l.insert_window(id(n), Limits::default());
            assert!(l.switch_workspace(Relative(Next), None));
        }
        l.remove_window(id(2));
        assert!(!l.focus_hidden_window(id(2)));
        assert_eq!(l.focused_window(), None);
        assert!(!l.switch_workspace(Relative(Next), None));

        assert!(l.focus_hidden_window(id(1)));
        assert_eq!(l.focused_window(), Some(id(1)));
        assert!(
            l.workspaces()
                .map(|ws| ws.selected())
                .eq([1, 3, 4].map(|n| Some(id(n))))
        );
        assert!(l.focus_hidden_window(id(4)));
        assert!(l.switch_workspace(Relative(Prev), None));
        assert_eq!(l.focused_window(), Some(id(3)));
        assert!(l.switch_workspace(Relative(Next), None));
        assert_eq!(l.focused_window(), Some(id(4)));
        assert!(l.switch_workspace(Relative(Next), None));
        assert_eq!(l.focused_window(), None);
        assert!(!l.switch_workspace(Relative(Next), None));
    }

    #[test]
    fn jumping_selects_a_parked_row_or_float_without_losing_other_selections() {
        let mut l = LayoutState::centered_fixture();
        let id = WindowId::from_raw;
        l.set_viewport((1200., 800.).into());
        l.insert_window(id(1), Limits::default());
        l.insert_window(id(2), Limits::default());
        assert!(l.consume_or_expel(crate::layout::Step::Prev));
        for n in [3, 4] {
            l.insert_floating(id(n), Limits::default(), (300., 200.).into(), id(2));
        }
        assert!(l.switch_workspace(Relative(Next), None));
        l.insert_window(id(5), Limits::default());
        l.insert_window(id(6), Limits::default());
        l.set_viewport((1440., 900.).into());

        assert!(l.focus_hidden_window(id(1)));
        let row = l.focused_view().unwrap();
        assert_eq!(row.id, id(1));
        assert_eq!(row.tile, Some((1, 1)));
        assert_eq!(row.target.unwrap().size.w, 688.);
        assert!(l.switch_workspace(Relative(Next), None));
        assert_eq!(l.focused_window(), Some(id(6)));
        assert!(l.focus_hidden_window(id(3)));
        assert_eq!(l.stack().floating_placements(0.).next().unwrap().0, id(3));
        assert!(l.switch_layer());
        assert_eq!(l.focused_window(), Some(id(1)));
    }

    #[test]
    fn returning_to_a_workspace_applies_current_reservations_to_both_layers() {
        let mut l = LayoutState::centered_fixture();
        let id = WindowId::from_raw;
        l.set_viewport((1200., 800.).into());
        l.insert_window(id(1), Limits::default());
        l.insert_floating(id(2), Limits::default(), (1100., 780.).into(), id(1));
        assert!(l.switch_workspace(Relative(Next), None));
        let area = crate::layout::Rectangle::new((90., 40.).into(), (1000., 700.).into());
        l.set_work_area(area);
        l.insert_window(id(3), Limits::default());
        let target = l.focused_view().unwrap().target.unwrap();
        assert_eq!(target.loc, (356., 64.).into());
        assert_eq!(target.size, (468., 652.).into());
        assert!(l.switch_workspace(Relative(Prev), None));
        assert_eq!(l.focused_window(), Some(id(2)));
        assert_eq!(l.focused_view().unwrap().target, Some(area));
        assert!(l.switch_layer());
        assert_eq!(l.focused_view().unwrap().target, Some(target));
    }

    #[test]
    fn moving_one_row_or_the_whole_column_follows_the_selection() {
        let mut l = LayoutState::centered_fixture();
        let id = WindowId::from_raw;
        l.set_viewport((1200., 800.).into());
        for i in 1..=3 {
            l.insert_window(id(i), Default::default());
        }
        l.consume_or_expel(crate::layout::Step::Prev);
        l.resize_focused(Resize::width_px(400));
        assert!(l.switch_workspace(Relative(Next), Some(Column)));
        assert!(l.ids().eq([id(2), id(3)]));
        assert_eq!(l.focused_window(), Some(id(3)));
        assert!(l.switch_workspace(Relative(Prev), Some(Window)));
        assert!(l.ids().eq([id(1), id(3)]));
        assert_eq!(l.geometry(id(3)).unwrap().size.w, 400.);
        assert!(l.switch_workspace(Relative(Next), None));
        assert_eq!(l.focused_window(), Some(id(2)));
        assert_eq!(l.geometry(id(2)).unwrap().size.h, 752.);
        let source = l.active_workspace_id();
        assert_eq!(l.navigate_workspace(Relative(Next), Some(Window)), Some(1));
        assert_ne!(l.active_workspace_id(), source);
        assert!(l.workspaces().all(|ws| ws.id != source));
        assert_eq!(l.focused_window(), Some(id(2)));
    }

    #[test]
    fn moving_the_last_column_uses_the_destination_before_renumbering() {
        let mut l = LayoutState::default();
        let id = WindowId::from_raw;
        let index = |n| Index(std::num::NonZeroUsize::new(n).unwrap());
        l.set_viewport((1200., 800.).into());
        for n in 1..=3 {
            l.insert_window(id(n), Limits::default());
            assert!(l.switch_workspace(Relative(Next), None));
        }
        assert!(l.switch_workspace(index(1), None));
        l.insert_window(id(4), Limits::default());
        assert!(l.consume_or_expel(crate::layout::Step::Prev));
        assert!(!l.switch_workspace(index(5), Some(Column)));
        assert!(l.switch_workspace(index(4), Some(Column)));
        assert!(
            l.workspaces()
                .map(|ws| ws.selected())
                .eq([2, 3, 4].map(|n| Some(id(n))))
        );
        assert!(l.ids().eq([id(1), id(4)]));
        let source = l.active_workspace_id();
        assert_eq!(l.navigate_workspace(index(4), Some(Column)), Some(1));
        assert!(l.workspaces().all(|ws| ws.id != source));
        assert!(l.ids().eq([id(1), id(4)]));
        assert_eq!(l.focused_window(), Some(id(4)));
        assert!(l.switch_workspace(index(1), Some(Window)));
        assert!(l.ids().eq([id(2), id(4)]));
        assert!(l.switch_workspace(index(3), None));
        assert_eq!(l.focused_window(), Some(id(1)));
        assert!(l.switch_workspace(index(1), None));
        assert!(l.switch_workspace(index(3), Some(Column)));
        assert!(l.ids().eq([id(1), id(4)]));
    }

    #[test]
    fn workspace_identity_follows_reorders_and_the_leading_slot() {
        let mut l = LayoutState {
            empty_above_first: true,
            ..Default::default()
        };
        let active = |l: &LayoutState| l.workspaces().find(|ws| ws.active).unwrap().id;
        let first = active(&l);
        l.insert_window(WindowId::from_raw(1), Limits::default());
        let leading = l.workspaces().next().unwrap().id;
        assert_ne!(leading, first);
        assert!(l.switch_workspace(Relative(Prev), None));
        assert_eq!(active(&l), leading);
        assert!(l.switch_workspace(Relative(Next), None));
        assert_eq!(l.workspaces().next().unwrap().id, leading);
        assert!(l.switch_workspace(Relative(Next), None));
        let second = active(&l);
        l.insert_window(WindowId::from_raw(2), Limits::default());
        assert!(l.move_workspace(Prev));
        assert!(l.workspaces().map(|ws| ws.id).eq([leading, second, first]));
        assert!(l.switch_workspace(Relative(Next), Some(Window)));
        assert!(l.workspaces().map(|ws| ws.id).eq([leading, first]));
    }

    #[test]
    fn leading_slot_tracks_activation_transfers_and_last_close() {
        let mut l = LayoutState {
            empty_above_first: true,
            ..Default::default()
        };
        let id = WindowId::from_raw;
        let index = |n| Index(std::num::NonZeroUsize::new(n).unwrap());
        assert!(!l.switch_workspace(Relative(Prev), None));
        assert_eq!(l.workspaces().count(), 1);
        l.insert_window(id(1), Limits::default());
        let leading = l.workspaces().next().unwrap().id;
        assert_eq!(l.navigate_workspace(index(1), Some(Window)), Some(-1));
        assert_eq!(l.active_workspace_id(), leading);
        assert_eq!(l.workspaces().count(), 2);
        l.insert_window(id(2), Limits::default());
        assert!(l.switch_workspace(Relative(Prev), Some(Column)));
        assert!(
            l.workspaces()
                .map(|ws| ws.selected())
                .eq([None, Some(id(2)), Some(id(1))])
        );
        assert!(!l.move_workspace(Prev));
        assert!(l.switch_workspace(index(4), None));
        assert!(!l.switch_workspace(Relative(Next), None));
        assert!(l.switch_workspace(index(1), None));
        assert!(!l.switch_workspace(Relative(Prev), None));
        assert!(l.focus_hidden_window(id(1)));
        assert!(l.switch_workspace(index(1), Some(Window)));
        assert!(l.switch_workspace(index(3), None));
        assert_eq!(l.focused_window(), Some(id(2)));
        l.remove_window(id(1));
        l.remove_window(id(2));
        assert_eq!(l.workspaces().count(), 1);
        assert!(!l.switch_workspace(Relative(Prev), None));
    }

    #[test]
    fn splitting_a_stack_into_the_leading_slot_keeps_the_source_below() {
        let mut l = LayoutState {
            empty_above_first: true,
            ..Default::default()
        };
        let id = WindowId::from_raw;
        for n in 1..=2 {
            l.insert_window(id(n), Limits::default());
        }
        assert!(l.consume_or_expel(crate::layout::Step::Prev));
        let leading = l.workspaces().next().unwrap().id;
        assert_eq!(l.navigate_workspace(Relative(Prev), Some(Column)), Some(-1));
        assert_eq!(l.active_workspace_id(), leading);
        assert!(l.ids().eq([id(1), id(2)]));
        assert!(l.switch_workspace(Relative(Prev), Some(Window)));
        assert_eq!(l.focused_window(), Some(id(2)));
        assert!(l.switch_workspace(Relative(Next), None));
        assert_eq!(l.focused_window(), Some(id(1)));
        assert!(l.switch_workspace(Relative(Prev), Some(Window)));
        assert_eq!(l.workspaces().count(), 2);
        assert!(l.switch_workspace(Relative(Prev), None));
        assert!(l.switch_workspace(Index(3.try_into().unwrap()), None));
        assert_eq!(l.workspaces().find(|ws| ws.active).unwrap().index, 3);
    }

    #[test]
    fn reordering_keeps_selection_and_skips_the_empty_tail() {
        let mut l = LayoutState::default();
        let id = WindowId::from_raw;
        for n in 1..=3 {
            l.insert_window(id(n), Limits::default());
            l.switch_workspace(Relative(Next), None);
        }
        assert!(!l.move_workspace(Prev));
        assert!(l.switch_workspace(Relative(Prev), None));
        assert!(!l.move_workspace(Next));
        assert!(l.move_workspace(Prev));
        assert!(l.move_workspace(Prev));
        assert!(!l.move_workspace(Prev));
        assert!(l.move_workspace(Next));
        assert_eq!(l.focused_window(), Some(id(3)));
        assert!(
            l.workspaces()
                .map(|ws| ws.selected())
                .eq([1, 3, 2].map(|n| Some(id(n))))
        );
        assert!(l.switch_workspace(Relative(Next), None));
        assert_eq!(l.focused_window(), Some(id(2)));
    }

    #[test]
    fn indexed_workspace_jumps_cover_boundaries_and_order() {
        let mut l = LayoutState::centered_fixture();
        let id = WindowId::from_raw;
        l.set_viewport((1200., 800.).into());
        for n in 1..=4 {
            l.insert_window(id(n), Limits::default());
            assert!(l.switch_workspace(Relative(Next), None));
        }

        let index = |n| Index(std::num::NonZeroUsize::new(n).unwrap());
        assert!(!l.switch_workspace(index(5), None));
        assert!(!l.switch_workspace(index(6), None));
        assert!(l.switch_workspace(index(2), None));
        assert_eq!(l.focused_window(), Some(id(2)));
        assert!(
            l.workspaces()
                .map(|ws| ws.selected())
                .eq([1, 2, 3, 4].map(|n| Some(id(n))))
        );
        assert!(!l.switch_workspace(index(6), None));
        assert_eq!(l.focused_window(), Some(id(2)));
        assert!(l.switch_workspace(index(5), None));
        assert_eq!(l.focused_window(), None);
        assert!(l.switch_workspace(index(2), None));
        l.remove_window(id(2));
        assert!(!l.switch_workspace(index(5), None));
        assert!(l.switch_workspace(index(4), None));
        let focus = l.focused_view().unwrap();
        assert_eq!(focus.id, id(4));
        assert!(
            l.workspaces()
                .map(|ws| ws.selected())
                .eq([1, 3, 4].map(|n| Some(id(n))))
        );
    }
}
