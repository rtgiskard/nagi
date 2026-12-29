use super::{Column, Floating, LayoutState, Limits, Tile, WindowId, Workspace};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Transfer {
    Focus,
    Window,
    Column,
}

pub(super) enum Slot {
    Tiled(usize, usize),
    Floating(usize),
}

enum Moved {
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

    fn empty(&self) -> bool {
        self.columns.is_empty() && self.floating.is_empty()
    }

    fn can_split(&self, transfer: Transfer) -> bool {
        match transfer {
            Transfer::Focus => !self.empty(),
            Transfer::Column => {
                !self.floating_active && (self.columns.len() > 1 || !self.floating.is_empty())
            }
            Transfer::Window => {
                self.columns.len() + self.floating.len() > 1
                    || self.columns.first().is_some_and(|c| c.tiles.len() > 1)
            }
        }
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

    fn extract(&mut self, transfer: Transfer) -> Option<Moved> {
        if self.floating_active {
            return (transfer == Transfer::Window)
                .then(|| Moved::Floating(self.take_float(self.floating.len() - 1)));
        }
        let index = self.focused_column;
        let source = self.columns.get_mut(index)?;
        if transfer == Transfer::Column || source.tiles.len() == 1 {
            return Some(Moved::Column(self.remove_column(index)));
        }
        let mut tile = source.take_tile(source.focused);
        tile.weight = 1.;
        Some(Moved::Column(Column::single(
            tile,
            source.width,
            source.full_width,
        )))
    }
}

impl LayoutState {
    pub(crate) fn switch_workspace(&mut self, down: bool, transfer: Transfer) -> bool {
        let next = if down {
            &mut self.below
        } else {
            &mut self.above
        };
        // The trailing empty workspace is implicit. Splitting off the entire
        // workspace would leave its contents and position unchanged.
        if next.is_empty() && (!down || !self.workspace.can_split(transfer)) {
            return false;
        }
        let moved = if transfer == Transfer::Focus {
            None
        } else {
            let Some(item) = self.workspace.extract(transfer) else {
                return false;
            };
            Some(item)
        };
        let old = std::mem::replace(&mut self.workspace, next.pop().unwrap_or_default());
        if !old.empty() {
            if down {
                self.above.push(old);
            } else {
                self.below.push(old);
            }
        }
        // Hidden workspaces defer geometry and configures until reactivation.
        self.reflow_workspace();
        match moved {
            Some(Moved::Column(column)) => self.insert_column(column),
            Some(Moved::Floating(item)) => self.workspace.raise_float(item),
            None => {}
        }
        true
    }

    pub(super) fn edit_hidden(&mut self, id: WindowId, edit: impl FnOnce(&mut Workspace, Slot)) {
        for stack in [&mut self.above, &mut self.below] {
            for (index, ws) in stack.iter_mut().enumerate().rev() {
                if let Some(slot) = ws.find(id) {
                    edit(ws, slot);
                    if ws.empty() {
                        stack.remove(index);
                    }
                    return;
                }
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
    fn returning_to_a_workspace_applies_current_reservations_to_both_layers() {
        let mut l = LayoutState::default();
        let id = WindowId::from_raw;
        l.set_viewport((1200., 800.).into());
        l.insert_window(id(1), Limits::default());
        l.insert_floating(id(2), Limits::default(), (1100., 780.).into(), id(1));
        assert!(l.switch_workspace(true, Focus));
        let area = crate::layout::Rectangle::new((90., 40.).into(), (1000., 700.).into());
        l.set_work_area(area);
        l.insert_window(id(3), Limits::default());
        let target = l.focused_view().unwrap().target.unwrap();
        assert_eq!(target.loc, (356., 64.).into());
        assert_eq!(target.size, (468., 652.).into());
        assert!(l.switch_workspace(false, Focus));
        assert_eq!(l.focused_window(), Some(id(2)));
        assert_eq!(l.focused_view().unwrap().target, Some(area));
        assert!(l.switch_layer());
        assert_eq!(l.focused_view().unwrap().target, Some(target));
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
