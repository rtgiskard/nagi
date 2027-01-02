use super::{Column, LayoutState, Selection, Step, Tile};

impl Step {
    pub(crate) fn adjacent(self, index: usize, len: usize, wrap: bool) -> Option<usize> {
        if len < 2 {
            return None;
        }
        match self {
            Self::Prev if index > 0 => Some(index - 1),
            Self::Next if index + 1 < len => Some(index + 1),
            Self::Prev => wrap.then_some(len - 1),
            Self::Next => wrap.then_some(0),
        }
    }
}

impl Column {
    pub(super) fn take_tile(&mut self, row: usize) -> Tile {
        let tile = self.tiles.remove(row);
        if row < self.focused || self.focused == self.tiles.len() {
            self.focused = self.focused.saturating_sub(1);
        }
        if self.manual_height.is_some_and(|(id, _)| id == tile.id) {
            self.manual_height = None;
        }
        if let [remaining] = self.tiles.as_mut_slice() {
            remaining.weight = 1.;
        }
        tile
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MoveTarget {
    Column(usize),
    Window { index: usize, tabs: bool },
}

pub(crate) enum ColumnEdit {
    Display(super::ColumnDisplay),
    Consume(usize),
    Expel(Step),
    Expand((super::Resize, Option<f64>)),
}

impl LayoutState {
    pub(crate) fn column_edit(
        &self,
        operation: crate::operation::ColumnOperation,
    ) -> Option<ColumnEdit> {
        use crate::operation::ColumnOperation::*;
        let ws = self.workspace();
        let col = ws.columns.get(ws.focused_column)?;
        match operation {
            SetDisplay(display) => {
                let target = display.unwrap_or(match col.display {
                    super::ColumnDisplay::Normal => super::ColumnDisplay::Tabbed,
                    super::ColumnDisplay::Tabbed => super::ColumnDisplay::Normal,
                });
                (target != col.display).then_some(ColumnEdit::Display(target))
            }
            ConsumeOrExpel(step) => {
                if col.tiles.len() > 1 {
                    Some(ColumnEdit::Expel(step))
                } else {
                    Some(ColumnEdit::Consume(step.adjacent(
                        ws.focused_column,
                        ws.columns.len(),
                        false,
                    )?))
                }
            }
            Expand => self.expansion().map(ColumnEdit::Expand),
        }
    }

    pub(crate) fn apply_column_edit(&mut self, edit: ColumnEdit) -> Option<(usize, Option<usize>)> {
        let index = self.active_column();
        let area = self.area();
        let (target, other, view) = match edit {
            ColumnEdit::Display(display) => {
                let column = &mut self.workspace_mut().columns[index];
                column.display = display;
                column.arrange_heights(area);
                return Some((index, None));
            }
            ColumnEdit::Expand(expansion) => {
                return self.apply_expansion(expansion).then_some((index, None));
            }
            ColumnEdit::Consume(neighbor) => {
                let view = self.view_x();
                let ws = self.workspace_mut();
                let tile = ws.columns.remove(index).tiles.remove(0);
                // A right-hand neighbor shifts into the removed column's slot.
                let target = index.min(neighbor);
                let column = &mut ws.columns[target];
                column.focused = column.tiles.len();
                column.tiles.push(tile);
                (target, None, view)
            }
            ColumnEdit::Expel(step) => {
                let view = self.view_x();
                let ws = self.workspace_mut();
                let source = &mut ws.columns[index];
                let mut tile = source.take_tile(source.focused);
                tile.weight = 1.;
                source.arrange(area);
                let column = Column::single(tile, source.width, source.full_width, source.display);
                let right = matches!(step, Step::Next);
                let target = index + usize::from(right);
                ws.columns.insert(target, column);
                (target, Some(index + usize::from(!right)), view)
            }
        };
        let ws = self.workspace_mut();
        ws.focused_column = target;
        ws.columns[target].arrange(area);
        self.position_from(index.min(target));
        let x = self.workspace().columns[target].x;
        self.workspace_mut().screen_x = x - view;
        self.fit_active();
        Some((target, other))
    }

    pub(crate) fn move_target(&self, selection: Selection, step: Step) -> Option<MoveTarget> {
        let ws = self.workspace();
        let col = ws.columns.get(ws.focused_column)?;
        match selection {
            Selection::Column => Some(MoveTarget::Column(step.adjacent(
                ws.focused_column,
                ws.columns.len(),
                false,
            )?)),
            Selection::Window => Some(MoveTarget::Window {
                index: step.adjacent(col.focused, col.tiles.len(), false)?,
                tabs: col.display == super::ColumnDisplay::Tabbed,
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn move_focused(&mut self, selection: Selection, step: Step) -> bool {
        if self.floating_active() {
            return false;
        }
        let Some(target) = self.move_target(selection, step) else {
            return false;
        };
        self.apply_move(target);
        true
    }

    pub(crate) fn apply_move(&mut self, target: MoveTarget) {
        let view = self.view_x();
        let area = self.area();
        let ws = self.workspace_mut();
        let index = ws.focused_column;
        match target {
            MoveTarget::Column(other) => {
                // The pair's total width is unchanged, so later columns stay put.
                let first = index.min(other);
                let x = ws.columns[first].x;
                ws.columns.swap(index, other);
                ws.columns[first].x = x;
                ws.columns[first + 1].x = x + ws.columns[first].occupied_width + area.column_gap;
                ws.focused_column = other;
                ws.screen_x = ws.columns[other].x - view;
                self.fit_active();
            }
            MoveTarget::Window { index: other, tabs } => {
                let column = &mut ws.columns[index];
                column.tiles.swap(column.focused, other);
                column.focused = other;
                if !tabs {
                    column.arrange_heights(area);
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn consume_or_expel(&mut self, step: Step) -> bool {
        self.column_edit(crate::operation::ColumnOperation::ConsumeOrExpel(step))
            .and_then(|edit| self.apply_column_edit(edit))
            .is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::Step::{Next, Prev};
    use super::{LayoutState, Selection, Step};
    use crate::layout::{Limits, Resize};
    use crate::window::WindowId;

    fn layout(count: u64) -> LayoutState {
        let mut layout = LayoutState::centered_fixture();
        layout.set_viewport((1200., 800.).into());
        for n in 1..=count {
            layout.insert_window(WindowId::from_raw(n), Limits::default());
        }
        layout
    }

    #[test]
    fn missing_neighbors_do_not_change_focus_or_geometry() {
        for count in [0, 1] {
            let mut l = layout(count);
            let focused = l.focused_window();
            let before = focused.and_then(|id| l.geometry(id));
            for (selection, step) in [
                (Selection::Column, Prev),
                (Selection::Column, Next),
                (Selection::Window, Prev),
                (Selection::Window, Next),
            ] {
                assert!(!l.move_focused(selection, step));
            }
            assert!(!l.consume_or_expel(Step::Prev));
            assert!(!l.consume_or_expel(Step::Next));
            assert_eq!(l.focused_window(), focused);
            assert_eq!(focused.and_then(|id| l.geometry(id)), before);
        }
    }

    #[test]
    fn column_swap_preserves_both_selections_and_moves_the_whole_stack() {
        let id = WindowId::from_raw;
        let mut l = layout(4);
        assert!(l.consume_or_expel(Step::Prev));
        l.focus_window(id(2));
        assert!(l.consume_or_expel(Step::Prev));
        l.resize_focused(Resize::width_px(400));
        let original = l.geometry(id(4)).unwrap();
        assert!(l.move_focused(Selection::Column, Next));
        assert!(!l.move_focused(Selection::Column, Next));
        assert!(l.ids().eq([3, 4, 1, 2].map(id)));
        assert_eq!(l.focused_window(), Some(id(2)));
        assert_eq!(l.geometry(id(4)).unwrap().loc.x, 0.);
        assert_eq!(l.geometry(id(2)).unwrap().loc.x, original.size.w + 16.);
        assert_eq!(
            l.focus_member(
                crate::layout::Selection::Column,
                crate::layout::Step::Prev,
                false
            ),
            Some(id(4))
        );
        assert_eq!(
            l.focus_member(
                crate::layout::Selection::Column,
                crate::layout::Step::Next,
                false
            ),
            Some(id(2))
        );
        assert!(l.move_focused(Selection::Column, Prev));
        assert_eq!(l.geometry(id(4)), Some(original));
    }

    #[test]
    fn row_swap_moves_manual_height_with_the_focused_window() {
        let id = WindowId::from_raw;
        let mut l = layout(2);
        assert!(l.consume_or_expel(Step::Prev));
        l.resize_focused(Resize::height_px(200));
        let original = l.geometry(id(2)).unwrap();
        assert!(l.move_focused(crate::layout::Selection::Window, crate::layout::Step::Prev));
        assert!(!l.move_focused(crate::layout::Selection::Window, crate::layout::Step::Prev));
        assert_eq!(l.focused_window(), Some(id(2)));
        assert_eq!(l.geometry(id(2)).unwrap().size.h, 200.);
        assert_eq!(l.geometry(id(1)).unwrap().loc.y, 240.);
        assert!(l.move_focused(crate::layout::Selection::Window, crate::layout::Step::Next));
        assert_eq!(l.geometry(id(2)), Some(original));
    }

    #[test]
    fn consuming_right_appends_and_expelling_left_releases_width_constraints() {
        let id = WindowId::from_raw;
        let mut l = layout(4);
        l.focus_window(id(3));
        assert!(l.consume_or_expel(Step::Prev));
        l.resize_focused(Resize::height_px(200));
        l.update_limits(
            id(1),
            Limits {
                min: (720, 0).into(),
                ..Default::default()
            },
        );
        l.focus_window(id(1));
        assert!(l.consume_or_expel(Step::Next));
        assert!(l.ids().eq([2, 3, 1, 4].map(id)));
        assert_eq!(l.focused_window(), Some(id(1)));
        assert_eq!(l.geometry(id(3)).unwrap().size.h, 200.);
        assert_eq!(l.geometry(id(4)).unwrap().loc.x, 736.);
        assert!(l.consume_or_expel(Step::Prev));
        assert_eq!(l.focused_window(), Some(id(1)));
        assert_eq!(l.geometry(id(1)).unwrap().loc.x, 0.);
        assert_eq!(l.geometry(id(2)).unwrap().size.w, 568.);
        assert_eq!(l.geometry(id(4)).unwrap().loc.x, 1320.);
        assert_eq!(
            l.focus_member(
                crate::layout::Selection::Column,
                crate::layout::Step::Next,
                false
            ),
            Some(id(3))
        );
        assert_eq!(l.geometry(id(3)).unwrap().size.h, 200.);
    }

    #[test]
    fn expelled_column_inherits_width_but_rejoining_does_not_restore_manual_height() {
        let id = WindowId::from_raw;
        let mut l = layout(2);
        assert!(l.consume_or_expel(Step::Prev));
        l.resize_focused(Resize::width_px(400));
        l.resize_focused(Resize::FullWidth(crate::operation::DesiredState::Toggle));
        l.resize_focused(Resize::height_px(200));
        assert!(l.consume_or_expel(Step::Next));
        assert_eq!(l.focused_window(), Some(id(2)));
        assert_eq!(l.geometry(id(2)).unwrap().size.w, 1152.);
        l.resize_focused(Resize::FullWidth(crate::operation::DesiredState::Toggle));
        assert_eq!(l.geometry(id(2)).unwrap().size.w, 400.);
        assert_eq!(l.geometry(id(1)).unwrap().size.w, 1152.);
        assert!(l.consume_or_expel(Step::Prev));
        assert_eq!(l.geometry(id(2)).unwrap().size.h, 368.);
    }

    #[test]
    fn splitting_weighted_rows_gives_both_singletons_a_fresh_start() {
        let id = WindowId::from_raw;
        let mut l = layout(3);
        assert!(l.consume_or_expel(Step::Prev));
        l.focus_window(id(1));
        assert!(l.consume_or_expel(Step::Next));
        l.resize_focused(Resize::height_px(200));
        l.focus_window(id(3));
        l.resize_focused(Resize::height_px(300));
        l.remove_window(id(3));
        assert_eq!(l.focused_window(), Some(id(1)));
        assert_ne!(l.geometry(id(1)).unwrap().size.h, 368.);
        assert!(l.consume_or_expel(Step::Next));
        assert!(l.consume_or_expel(Step::Prev));
        assert_eq!(l.geometry(id(1)).unwrap().size.h, 368.);
    }
}
