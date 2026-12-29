use super::{Column, LayoutState, Workspace};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Transfer {
    Focus,
    Window,
    Column,
}

impl Workspace {
    pub(super) fn find(&self, id: super::WindowId) -> Option<(usize, usize)> {
        self.columns.iter().enumerate().find_map(|(index, col)| {
            col.tiles
                .iter()
                .position(|tile| tile.id == id)
                .map(|row| (index, row))
        })
    }

    pub(super) fn remove_column(&mut self, index: usize) -> Column {
        let column = self.columns.remove(index);
        if index < self.focused_column || self.focused_column == self.columns.len() {
            self.focused_column = self.focused_column.saturating_sub(1);
        }
        column
    }

    fn extract(&mut self, transfer: Transfer) -> Option<Column> {
        let index = self.focused_column;
        let source = self.columns.get_mut(index)?;
        if transfer == Transfer::Column || source.tiles.len() == 1 {
            return Some(self.remove_column(index));
        }
        let mut tile = source.take_tile(source.focused);
        tile.weight = 1.;
        Some(Column::single(tile, source.width, source.full_width))
    }
}

impl LayoutState {
    pub(crate) fn switch_workspace(&mut self, down: bool, transfer: Transfer) -> bool {
        let next = if down {
            &mut self.below
        } else {
            &mut self.above
        };
        // The trailing empty workspace is implicit. Never manufacture a second
        // empty one or move the last column into a new copy of its own workspace.
        if next.is_empty()
            && (!down
                || self.workspace.columns.is_empty()
                || (self.workspace.columns.len() == 1
                    && (transfer == Transfer::Column
                        || (transfer == Transfer::Window
                            && self.workspace.columns[0].tiles.len() == 1))))
        {
            return false;
        }
        let moved = if transfer == Transfer::Focus {
            None
        } else {
            let Some(column) = self.workspace.extract(transfer) else {
                return false;
            };
            Some(column)
        };
        let old = std::mem::replace(&mut self.workspace, next.pop().unwrap_or_default());
        if !old.columns.is_empty() {
            if down {
                self.above.push(old);
            } else {
                self.below.push(old);
            }
        }
        // Hidden workspaces defer geometry and configures until reactivation.
        self.set_viewport(self.viewport);
        if let Some(column) = moved {
            self.insert_column(column);
        }
        true
    }

    pub(super) fn parked_mut(
        &mut self,
        id: super::WindowId,
    ) -> (&mut Vec<Workspace>, usize, usize, usize) {
        for stack in [&mut self.above, &mut self.below] {
            if let Some((index, (col, row))) = stack
                .iter()
                .enumerate()
                .find_map(|(i, w)| w.find(id).map(|p| (i, p)))
            {
                return (stack, index, col, row);
            }
        }
        unreachable!("mapped window must belong to a workspace")
    }
}

#[cfg(test)]
mod tests {
    use super::{LayoutState, Transfer::*};
    use crate::{
        layout::{Limits, Resize},
        window::WindowId,
    };

    #[test]
    fn empty_tail_is_unique_and_hidden_windows_can_exit_or_change_limits() {
        let mut l = LayoutState::default();
        let id = WindowId::from_raw;
        l.set_viewport((1200., 800.).into());
        assert!(!l.switch_workspace(true, Focus));
        for i in 1..=3 {
            l.insert_window(id(i), Default::default());
        }
        l.focus_window(id(2));
        assert!(l.switch_workspace(true, Focus));
        assert!(!l.switch_workspace(true, Focus));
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
        assert!(l.switch_workspace(false, Focus));
        assert_eq!(l.focused_window(), Some(id(2)));
        assert_eq!(l.geometry(id(2)).unwrap().size.w, 950.);
        assert_eq!(l.geometry(id(3)).unwrap().size.w, 688.);
        assert!(l.switch_workspace(true, Focus));
        l.remove_window(id(2));
        l.remove_window(id(3));
        assert!(!l.switch_workspace(false, Focus));
    }

    #[test]
    fn moving_one_row_or_the_whole_column_follows_the_selection() {
        let mut l = LayoutState::default();
        let id = WindowId::from_raw;
        l.set_viewport((1200., 800.).into());
        for i in 1..=3 {
            l.insert_window(id(i), Default::default());
        }
        l.consume_or_expel(false);
        l.resize_focused(Resize::SetWidth(400));
        assert!(l.switch_workspace(true, Column));
        assert!(l.ids().eq([id(2), id(3)]));
        assert_eq!(l.focused_window(), Some(id(3)));
        assert!(l.switch_workspace(false, Window));
        assert!(l.ids().eq([id(1), id(3)]));
        assert_eq!(l.geometry(id(3)).unwrap().size.w, 400.);
        assert!(l.switch_workspace(true, Focus));
        assert_eq!(l.focused_window(), Some(id(2)));
        assert_eq!(l.geometry(id(2)).unwrap().size.h, 752.);
        assert!(!l.switch_workspace(true, Window));
    }
}
