use crate::config::layout::CenterFocusedColumn;

use super::{LayoutState, Resize};

impl LayoutState {
    fn centered(&self) -> bool {
        self.options.center_focused_column == CenterFocusedColumn::Always
            || (self.options.always_center_single_column && self.workspace.columns.len() == 1)
    }

    fn margin(&self) -> f64 {
        (self.viewport.w - self.area.width) * 0.5
    }

    // Keep the target relative to the active column. Inserting or removing
    // preceding columns then changes neither the anchor nor a live scroll offset.
    pub fn view_x(&self) -> f64 {
        self.workspace
            .columns
            .get(self.active_column())
            .map_or(0., |col| col.x - self.workspace.screen_x)
    }

    pub(crate) fn center_column(&mut self) -> bool {
        let Some(col) = self.workspace.columns.get(self.active_column()) else {
            return false;
        };
        let x = ((self.viewport.w - col.resolved) / 2.).max(0.);
        if self.workspace.screen_x == x {
            return false;
        }
        self.workspace.screen_x = x;
        true
    }

    pub(super) fn fit_active(&mut self) {
        let Some(col) = self.workspace.columns.get(self.active_column()) else {
            self.workspace.screen_x = 0.;
            return;
        };
        if self.centered() || col.resolved >= self.area.width {
            self.center_column();
        } else {
            let margin = self.margin();
            self.workspace.screen_x = self
                .workspace
                .screen_x
                .clamp(margin, margin + (self.area.width - col.resolved));
        }
    }

    pub(super) fn select_column(&mut self, index: usize) {
        let previous = self.active_column();
        if previous == index {
            return;
        }
        let columns = &self.workspace.columns;
        let neighbor = if previous < index {
            index - 1
        } else {
            index + 1
        };
        let pair = columns[index].resolved + self.area.gap + columns[neighbor].resolved;
        self.workspace.screen_x = columns[index].x - self.view_x();
        self.workspace.focused_column = index;
        if self.options.center_focused_column == CenterFocusedColumn::OnOverflow
            && pair > self.area.width
        {
            self.center_column();
        } else {
            self.fit_active();
        }
    }

    pub(crate) fn expand_column(&mut self) -> bool {
        let index = self.active_column();
        let cols = &self.workspace.columns;
        let Some(active) = cols.get(index) else {
            return false;
        };
        if active.full_width || active.resolved >= self.area.width {
            return false;
        }
        if self.centered() {
            return self.resize_focused(Resize::FullWidth(Some(true)));
        }

        // Only fully visible neighbors reserve space. Use the destination,
        // not an intermediate sample from a focus animation.
        let left = self.view_x() + self.margin();
        let right = left + self.area.width;
        let (start, end) = self.horizontal_column_range(left - 1e-7, right);
        let last = cols[start..end].partition_point(|c| c.x + c.resolved <= right + 1e-7) + start;
        if !(start..last).contains(&index) {
            return false;
        }
        if last == start + 1 {
            return self.resize_focused(Resize::FullWidth(Some(true)));
        }
        let used = cols[last - 1].x + cols[last - 1].resolved - cols[start].x;
        let target = (active.resolved + self.area.width - used).floor();
        if target <= active.resolved {
            return false;
        }
        let x = active.x - cols[start].x + self.margin();
        if !self.resize_focused(Resize::SetWidth(target as i32)) {
            return false;
        }
        self.workspace.screen_x = x;
        self.fit_active();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{layout::FocusDirection, window::WindowId};

    fn pair(mode: CenterFocusedColumn) -> LayoutState {
        let mut l = LayoutState::default();
        l.options.center_focused_column = mode;
        l.set_viewport((1200., 800.).into());
        for n in [1, 2] {
            l.insert_window(WindowId::from_raw(n), Default::default());
        }
        l
    }

    #[test]
    fn focus_only_scrolls_when_needed_and_preserves_the_anchor_on_close() {
        let mut l = pair(CenterFocusedColumn::Never);
        assert_eq!(l.view_x(), -24.);
        l.focus_direction(FocusDirection::Left);
        assert_eq!(l.view_x(), -24.);
        l.focus_direction(FocusDirection::Right);
        assert!(l.center_column());
        let id = WindowId::from_raw(2);
        let x = l.geometry(id).unwrap().loc.x - l.view_x();
        assert_eq!(x, 316.);
        l.remove_window(WindowId::from_raw(1));
        assert_eq!(l.geometry(id).unwrap().loc.x - l.view_x(), x);
    }

    #[test]
    fn overflow_centers_only_when_the_incoming_pair_does_not_fit() {
        let mut l = pair(CenterFocusedColumn::OnOverflow);
        assert_eq!(l.view_x(), -24.);
        l.resize_focused(Resize::SetWidth(600));
        l.focus_direction(FocusDirection::Left);
        assert_eq!(l.view_x(), -316.);
        l.focus_direction(FocusDirection::Right);
        assert_eq!(l.view_x(), 284.);
        l.resize_focused(Resize::SetWidth(1500));
        assert_eq!(l.view_x(), 584.);
    }

    #[test]
    fn expansion_preserves_visible_neighbors_and_is_reversible_when_alone() {
        let mut l = pair(CenterFocusedColumn::Never);
        l.resize_focused(Resize::SetWidth(300));
        assert!(l.expand_column());
        assert_eq!(l.geometry(WindowId::from_raw(2)).unwrap().size.w, 568.);
        assert!(!l.expand_column());
        l.options.always_center_single_column = true;
        l.remove_window(WindowId::from_raw(1));
        assert_eq!(l.view_x(), -316.);
        assert!(l.expand_column());
        assert_eq!(l.view_x(), -24.);
        l.resize_focused(Resize::FullWidth(None));
        assert_eq!(l.view_x(), -316.);
    }
}
