use crate::config::layout::CenterFocusedColumn;

use super::{Area, LayoutState, Logical, Rectangle, Resize, Workspace};

impl Workspace {
    fn center(&mut self, area: Area, bounds: Rectangle<f64, Logical>) -> bool {
        let Some(col) = self.columns.get(self.focused_column) else {
            return false;
        };
        let x = (area.left + (area.width - col.occupied_width) / 2.).clamp(
            bounds.loc.x,
            bounds.loc.x + (bounds.size.w - col.occupied_width).max(0.),
        );
        if self.screen_x == x {
            return false;
        }
        self.screen_x = x;
        true
    }

    pub(super) fn fit(&mut self, area: Area, bounds: Rectangle<f64, Logical>, centered: bool) {
        let Some(col) = self.columns.get(self.focused_column) else {
            self.screen_x = 0.;
            return;
        };
        if centered || col.occupied_width >= area.width {
            self.center(area, bounds);
        } else {
            self.screen_x = self
                .screen_x
                .clamp(area.left, area.left + (area.width - col.occupied_width));
        }
    }
}

impl LayoutState {
    pub(super) fn centered(&self, ws: &Workspace) -> bool {
        self.options.center_focused_column == CenterFocusedColumn::Always
            || (self.options.always_center_single_column && ws.columns.len() == 1)
    }

    // Keep the target relative to the active column. Inserting or removing
    // preceding columns then changes neither the anchor nor a live scroll offset.
    pub fn view_x(&self) -> f64 {
        self.workspace().view_x()
    }

    pub(crate) fn center_column(&mut self) -> bool {
        let stack = self.stack_mut();
        stack.workspace.center(stack.area, stack.work_area)
    }

    pub(super) fn fit_active(&mut self) {
        let centered = self.centered(self.workspace());
        let stack = self.stack_mut();
        stack.workspace.fit(stack.area, stack.work_area, centered);
    }

    pub(super) fn select_column(&mut self, index: usize) {
        let previous = self.active_column();
        if previous == index {
            return;
        }
        let columns = &self.workspace().columns;
        let neighbor = if previous < index {
            index - 1
        } else {
            index + 1
        };
        let area = self.area();
        let pair =
            columns[index].occupied_width + area.column_gap + columns[neighbor].occupied_width;
        let screen_x = columns[index].x - self.view_x();
        let ws = self.workspace_mut();
        ws.screen_x = screen_x;
        ws.focused_column = index;
        if self.options.center_focused_column == CenterFocusedColumn::OnOverflow
            && pair > self.area().width
        {
            self.center_column();
        } else {
            self.fit_active();
        }
    }

    #[cfg(test)]
    fn expand_column(&mut self) -> bool {
        self.expansion()
            .is_some_and(|plan| self.apply_expansion(plan))
    }

    pub(super) fn expansion(&self) -> Option<(Resize, Option<f64>)> {
        let index = self.active_column();
        let cols = &self.workspace().columns;
        let active = cols.get(index)?;
        if active.full_width || active.occupied_width >= self.area().width {
            return None;
        }
        let full = (Resize::FullWidth(crate::operation::DesiredState::On), None);
        if self.centered(self.workspace()) {
            return Some(full);
        }

        // Only fully visible neighbors reserve space. Use the destination,
        // not an intermediate sample from a focus animation.
        let area = self.area();
        let left = self.view_x() + area.left;
        let right = left + area.width;
        let (start, end) = self.stack().horizontal_column_range(left - 1e-7, right);
        let last =
            cols[start..end].partition_point(|c| c.x + c.occupied_width <= right + 1e-7) + start;
        if !(start..last).contains(&index) {
            return None;
        }
        if last == start + 1 {
            return Some(full);
        }
        let used = cols[last - 1].x + cols[last - 1].occupied_width - cols[start].x;
        let target = area
            .grid
            .fitting_request(active.occupied_width + area.width - used);
        if target <= f64::from(active.requested_width)
            || area.grid.extent(target) <= active.occupied_width
        {
            return None;
        }
        let x = active.x - cols[start].x + self.area().left;
        Some((Resize::width_px(target as i32), Some(x)))
    }

    pub(super) fn apply_expansion(&mut self, (resize, anchor): (Resize, Option<f64>)) -> bool {
        if !self.resize_focused(resize) {
            return false;
        }
        if let Some(x) = anchor {
            self.workspace_mut().screen_x = x;
            self.fit_active();
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::window::WindowId;

    fn pair(mode: CenterFocusedColumn) -> LayoutState {
        let mut l = LayoutState::centered_fixture();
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
        l.focus_member(
            crate::layout::Selection::Column,
            crate::layout::Step::Prev,
            false,
        );
        assert_eq!(l.view_x(), -24.);
        l.focus_member(
            crate::layout::Selection::Column,
            crate::layout::Step::Next,
            false,
        );
        assert!(l.center_column());
        let id = WindowId::from_raw(2);
        let x = l.geometry(id).unwrap().loc.x - l.view_x();
        assert_eq!(x, 316.);
        l.remove_window(WindowId::from_raw(1));
        assert_eq!(l.geometry(id).unwrap().loc.x - l.view_x(), x);
    }

    #[test]
    fn asymmetric_side_panels_bound_scrolling_and_neighbor_expansion() {
        let mut l = pair(CenterFocusedColumn::Never);
        l.set_work_area(crate::layout::Rectangle::new(
            (80., 30.).into(),
            (1080., 730.).into(),
        ));
        l.focus_member(
            crate::layout::Selection::Column,
            crate::layout::Step::Prev,
            false,
        );
        assert_eq!(l.view_x(), -104.);
        l.focus_member(
            crate::layout::Selection::Column,
            crate::layout::Step::Next,
            false,
        );
        assert_eq!(l.view_x(), -104.);
        l.resize_focused(Resize::width_px(300));
        assert!(l.expand_column());
        let target = l.focused_view().unwrap().target.unwrap();
        assert_eq!(target.loc.x, 628.);
        assert_eq!(target.size.w, 508.);
        l.resize_focused(Resize::width_px(1500));
        assert_eq!(l.focused_view().unwrap().target.unwrap().loc.x, 80.);
    }

    #[test]
    fn overflow_centers_only_when_the_incoming_pair_does_not_fit() {
        let mut l = pair(CenterFocusedColumn::OnOverflow);
        assert_eq!(l.view_x(), -24.);
        l.resize_focused(Resize::width_px(600));
        l.focus_member(
            crate::layout::Selection::Column,
            crate::layout::Step::Prev,
            false,
        );
        assert_eq!(l.view_x(), -316.);
        l.focus_member(
            crate::layout::Selection::Column,
            crate::layout::Step::Next,
            false,
        );
        assert_eq!(l.view_x(), 284.);
        l.resize_focused(Resize::width_px(1500));
        assert_eq!(l.view_x(), 584.);
    }

    #[test]
    fn expansion_uses_the_last_available_physical_pixel() {
        let mut l = LayoutState::default();
        l.options.center_focused_column = CenterFocusedColumn::Never;
        let size = (1536., 800.).into();
        l.set_output_geometry(size, Rectangle::from_size(size), 1.25);
        let id = WindowId::from_raw;
        for (n, width) in [(1, 312.), (2, 1200.)] {
            l.options.default_column_width = Some(crate::layout::Width::Fixed(width));
            l.insert_window(id(n), Default::default());
        }
        assert!(l.expand_column());
        assert_eq!(l.target_size(id(2)).unwrap().w, 1201);
        let rect = l.focused_view().unwrap().target.unwrap();
        assert_eq!(((rect.loc.x + rect.size.w) * 1.25).round(), 1920. - 13.);
        assert!(!l.expand_column());
    }

    #[test]
    fn expansion_preserves_visible_neighbors_and_is_reversible_when_alone() {
        let mut l = pair(CenterFocusedColumn::Never);
        l.resize_focused(Resize::width_px(300));
        assert!(l.expand_column());
        assert_eq!(l.geometry(WindowId::from_raw(2)).unwrap().size.w, 568.);
        assert!(!l.expand_column());
        l.options.always_center_single_column = true;
        l.remove_window(WindowId::from_raw(1));
        assert_eq!(l.view_x(), -316.);
        assert!(l.expand_column());
        assert_eq!(l.view_x(), -24.);
        l.resize_focused(Resize::FullWidth(crate::operation::DesiredState::Toggle));
        assert_eq!(l.view_x(), -316.);
    }
}
