use super::{Column, FocusDirection, LayoutState, Tile};

fn adjacent(index: usize, len: usize, forward: bool) -> Option<usize> {
    if forward {
        (index + 1 < len).then_some(index + 1)
    } else {
        index.checked_sub(1)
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

impl LayoutState {
    pub(crate) fn move_focused(&mut self, direction: FocusDirection) -> bool {
        let view = self.view_x();
        let ws = &mut self.workspace;
        let index = ws.focused_column;
        let Some(column) = ws.columns.get_mut(index) else {
            return false;
        };
        match direction {
            FocusDirection::Left | FocusDirection::Right => {
                let right = direction == FocusDirection::Right;
                let Some(other) = adjacent(index, ws.columns.len(), right) else {
                    return false;
                };
                // The pair's total width is unchanged, so later columns stay put.
                let first = index.min(other);
                let x = ws.columns[first].x;
                ws.columns.swap(index, other);
                ws.columns[first].x = x;
                ws.columns[first + 1].x = x + ws.columns[first].resolved + self.area.gap;
                ws.focused_column = other;
                ws.screen_x = ws.columns[other].x - view;
                self.fit_active();
            }
            FocusDirection::Up | FocusDirection::Down => {
                let row = column.focused;
                let down = direction == FocusDirection::Down;
                let Some(other) = adjacent(row, column.tiles.len(), down) else {
                    return false;
                };
                column.tiles.swap(row, other);
                column.focused = other;
                column.arrange(self.area);
            }
        }
        true
    }

    pub(crate) fn consume_or_expel(&mut self, right: bool) -> bool {
        let view = self.view_x();
        let ws = &mut self.workspace;
        let index = ws.focused_column;
        let Some(source) = ws.columns.get_mut(index) else {
            return false;
        };
        let target = if source.tiles.len() == 1 {
            let Some(other) = adjacent(index, ws.columns.len(), right) else {
                return false;
            };
            let tile = ws.columns.remove(index).tiles.remove(0);
            // Removing the source shifts a right-hand neighbor into its slot.
            let target = index.min(other);
            let column = &mut ws.columns[target];
            column.focused = column.tiles.len();
            column.tiles.push(tile);
            target
        } else {
            let mut tile = source.take_tile(source.focused);
            tile.weight = 1.;
            source.arrange(self.area);
            let column = Column {
                tiles: vec![tile],
                focused: 0,
                width: source.width,
                full_width: source.full_width,
                manual_height: None,
                x: 0.,
                resolved: 0.,
            };
            let target = index + usize::from(right);
            ws.columns.insert(target, column);
            target
        };
        ws.focused_column = target;
        ws.columns[target].arrange(self.area);
        self.position_from(index.min(target));
        self.workspace.screen_x = self.workspace.columns[target].x - view;
        self.fit_active();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{FocusDirection::*, LayoutState};
    use crate::layout::{Limits, Resize};
    use crate::window::WindowId;

    fn layout(count: u64) -> LayoutState {
        let mut layout = LayoutState::default();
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
            for direction in [Left, Right, Up, Down] {
                assert!(!l.move_focused(direction));
            }
            assert!(!l.consume_or_expel(false));
            assert!(!l.consume_or_expel(true));
            assert_eq!(l.focused_window(), focused);
            assert_eq!(focused.and_then(|id| l.geometry(id)), before);
        }
    }

    #[test]
    fn column_swap_preserves_both_selections_and_moves_the_whole_stack() {
        let id = WindowId::from_raw;
        let mut l = layout(4);
        assert!(l.consume_or_expel(false));
        l.focus_window(id(2));
        assert!(l.consume_or_expel(false));
        l.resize_focused(Resize::SetWidth(400));
        let original = l.geometry(id(4)).unwrap();
        assert!(l.move_focused(Right));
        assert!(!l.move_focused(Right));
        assert!(l.ids().eq([3, 4, 1, 2].map(id)));
        assert_eq!(l.focused_window(), Some(id(2)));
        assert_eq!(l.geometry(id(4)).unwrap().loc.x, 0.);
        assert_eq!(l.geometry(id(2)).unwrap().loc.x, original.size.w + 16.);
        assert_eq!(l.focus_direction(Left), Some(id(4)));
        assert_eq!(l.focus_direction(Right), Some(id(2)));
        assert!(l.move_focused(Left));
        assert_eq!(l.geometry(id(4)), Some(original));
    }

    #[test]
    fn row_swap_moves_manual_height_with_the_focused_window() {
        let id = WindowId::from_raw;
        let mut l = layout(2);
        assert!(l.consume_or_expel(false));
        l.resize_focused(Resize::SetHeight(200));
        let original = l.geometry(id(2)).unwrap();
        assert!(l.move_focused(Up));
        assert!(!l.move_focused(Up));
        assert_eq!(l.focused_window(), Some(id(2)));
        assert_eq!(l.geometry(id(2)).unwrap().size.h, 200.);
        assert_eq!(l.geometry(id(1)).unwrap().loc.y, 240.);
        assert!(l.move_focused(Down));
        assert_eq!(l.geometry(id(2)), Some(original));
    }

    #[test]
    fn consuming_right_appends_and_expelling_left_releases_width_constraints() {
        let id = WindowId::from_raw;
        let mut l = layout(4);
        l.focus_window(id(3));
        assert!(l.consume_or_expel(false));
        l.resize_focused(Resize::SetHeight(200));
        l.update_limits(
            id(1),
            Limits {
                min: (720, 0).into(),
                ..Default::default()
            },
        );
        l.focus_window(id(1));
        assert!(l.consume_or_expel(true));
        assert!(l.ids().eq([2, 3, 1, 4].map(id)));
        assert_eq!(l.focused_window(), Some(id(1)));
        assert_eq!(l.geometry(id(3)).unwrap().size.h, 200.);
        assert_eq!(l.geometry(id(4)).unwrap().loc.x, 736.);
        assert!(l.consume_or_expel(false));
        assert_eq!(l.focused_window(), Some(id(1)));
        assert_eq!(l.geometry(id(1)).unwrap().loc.x, 0.);
        assert_eq!(l.geometry(id(2)).unwrap().size.w, 568.);
        assert_eq!(l.geometry(id(4)).unwrap().loc.x, 1320.);
        assert_eq!(l.focus_direction(Right), Some(id(3)));
        assert_eq!(l.geometry(id(3)).unwrap().size.h, 200.);
    }

    #[test]
    fn expelled_column_inherits_width_but_rejoining_does_not_restore_manual_height() {
        let id = WindowId::from_raw;
        let mut l = layout(2);
        assert!(l.consume_or_expel(false));
        l.resize_focused(Resize::SetWidth(400));
        l.resize_focused(Resize::FullWidth(None));
        l.resize_focused(Resize::SetHeight(200));
        assert!(l.consume_or_expel(true));
        assert_eq!(l.focused_window(), Some(id(2)));
        assert_eq!(l.geometry(id(2)).unwrap().size.w, 1152.);
        l.resize_focused(Resize::FullWidth(None));
        assert_eq!(l.geometry(id(2)).unwrap().size.w, 400.);
        assert_eq!(l.geometry(id(1)).unwrap().size.w, 1152.);
        assert!(l.consume_or_expel(false));
        assert_eq!(l.geometry(id(2)).unwrap().size.h, 368.);
    }

    #[test]
    fn splitting_weighted_rows_gives_both_singletons_a_fresh_start() {
        let id = WindowId::from_raw;
        let mut l = layout(3);
        assert!(l.consume_or_expel(false));
        l.focus_window(id(1));
        assert!(l.consume_or_expel(true));
        l.resize_focused(Resize::SetHeight(200));
        l.focus_window(id(3));
        l.resize_focused(Resize::SetHeight(300));
        l.remove_window(id(3));
        assert_eq!(l.focused_window(), Some(id(1)));
        assert_ne!(l.geometry(id(1)).unwrap().size.h, 368.);
        assert!(l.consume_or_expel(true));
        assert!(l.consume_or_expel(false));
        assert_eq!(l.geometry(id(1)).unwrap().size.h, 368.);
    }
}
