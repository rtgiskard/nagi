use super::{
    Area, Column, LayoutState, MAX_HEIGHT_PERCENT, MAX_PIXELS, MAX_WIDTH_PERCENT, PixelGrid, Tile,
    Width, bounded,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ResizeChange {
    Pixels(i32),
    Percent(i32),
    PixelsDelta(i32),
    PercentDelta(i32),
    Preset(bool),
    Reset,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Resize {
    ColumnWidth(ResizeChange),
    WindowHeight(ResizeChange),
    FullWidth(crate::operation::DesiredState),
}

impl Resize {
    pub(crate) fn valid(&self) -> bool {
        use ResizeChange::*;
        let valid = |change: &ResizeChange, percent: i32| match change {
            Pixels(v) => (1..=MAX_PIXELS).contains(v),
            PixelsDelta(v) => *v != 0 && v.checked_abs().is_some_and(|v| v <= MAX_PIXELS),
            Percent(v) => (1..=percent).contains(v),
            PercentDelta(v) => *v != 0 && v.checked_abs().is_some_and(|v| v <= percent),
            Preset(_) | Reset => true,
        };
        match self {
            Self::ColumnWidth(c) => valid(c, MAX_WIDTH_PERCENT),
            Self::WindowHeight(c) => valid(c, MAX_HEIGHT_PERCENT),
            Self::FullWidth(_) => true,
        }
    }

    pub(crate) fn width_px(px: i32) -> Self {
        Self::ColumnWidth(ResizeChange::Pixels(px))
    }

    pub(crate) fn height_px(px: i32) -> Self {
        Self::WindowHeight(ResizeChange::Pixels(px))
    }
}

impl Width {
    pub(super) fn fixed(px: i32) -> Self {
        Self::Fixed(px.clamp(1, MAX_PIXELS).into())
    }

    pub(super) fn adjusted_width(current: f64, delta: i32) -> Self {
        Self::fixed(super::request_width(current).saturating_add(delta))
    }

    pub(super) fn adjusted_height(current: f64, delta: i32) -> Self {
        Self::fixed(super::request_height(current).saturating_add(delta))
    }

    pub(super) fn percent(points: f64, max: f64) -> Self {
        Self::Proportion(points.clamp(0., max) / 100.)
    }

    pub(super) fn fraction(self, length: f64, gap: f64) -> f64 {
        match self {
            Self::Proportion(p) => p,
            Self::Fixed(px) => (px + gap) / (length + gap).max(1.),
        }
    }

    pub(super) fn preset(self, presets: &[Self], length: f64, gap: f64, forward: bool) -> Self {
        // Match intent first: distinct presets may resolve to the same pixels.
        if let Some(index) = presets.iter().position(|&size| size == self) {
            return if forward {
                presets[(index + 1) % presets.len()]
            } else {
                presets[(index + presets.len() - 1) % presets.len()]
            };
        }
        // A manually resized window or an automatic row can be one pixel off.
        let current = self.pixels(length, gap);
        let tolerance = if matches!(self, Self::Fixed(_)) {
            1.
        } else {
            0.
        };
        let mut sizes = presets.iter().copied();
        if forward {
            sizes
                .find(|p| p.pixels(length, gap) > current + tolerance)
                .unwrap_or(presets[0])
        } else {
            sizes
                .rfind(|p| p.pixels(length, gap) < current - tolerance)
                .unwrap_or(presets[presets.len() - 1])
        }
    }
}

impl LayoutState {
    pub(crate) fn accepts_resize(&self, change: Resize) -> bool {
        if self.floating_active() {
            return !matches!(change, Resize::FullWidth(_));
        }
        let ws = self.workspace();
        let Some(col) = ws.columns.get(ws.focused_column) else {
            return false;
        };
        match change {
            Resize::FullWidth(enable) => enable.enabled() != Some(col.full_width),
            Resize::WindowHeight(_) => col.display != super::ColumnDisplay::Tabbed,
            Resize::ColumnWidth(_) => true,
        }
    }

    pub(crate) fn resize_focused(&mut self, change: Resize) -> bool {
        let (stack, options) = self.stack_and_options();
        let index = stack.workspace.focused_column;
        let area = stack.area;
        let Some(col) = stack.workspace.columns.get_mut(index) else {
            return false;
        };
        let width = col.width_intent();
        use ResizeChange::*;
        let next = match change {
            Resize::ColumnWidth(PercentDelta(0)) | Resize::WindowHeight(PercentDelta(0)) => {
                return false;
            }
            Resize::FullWidth(enable) => {
                if enable.enabled() == Some(col.full_width) {
                    return false;
                }
                col.full_width = !col.full_width;
                None
            }
            Resize::ColumnWidth(Reset) => {
                Some(col.tiles[col.focused].initial_width(options.default_column_width))
            }
            Resize::ColumnWidth(PixelsDelta(delta)) => {
                Some(Width::fixed(col.requested_width.saturating_add(delta)))
            }
            Resize::WindowHeight(PixelsDelta(delta)) => {
                let size = Width::fixed(
                    col.tiles[col.focused]
                        .requested_height
                        .saturating_add(delta),
                );
                return col.set_height(area, Some(size));
            }
            Resize::ColumnWidth(Pixels(px)) => Some(Width::fixed(px)),
            Resize::ColumnWidth(Percent(p)) => {
                Some(Width::percent(p.into(), f64::from(MAX_WIDTH_PERCENT)))
            }
            Resize::ColumnWidth(PercentDelta(delta)) => {
                let points = width.fraction(area.width, area.column_gap) * 100.;
                if points >= f64::from(MAX_WIDTH_PERCENT) && delta > 0 {
                    return false;
                }
                Some(Width::percent(
                    points + f64::from(delta),
                    f64::from(MAX_WIDTH_PERCENT),
                ))
            }
            Resize::ColumnWidth(Preset(forward)) => Some(width.preset(
                &options.preset_column_widths,
                area.width,
                area.column_gap,
                forward,
            )),
            Resize::WindowHeight(Reset) => return col.set_height(area, None),
            Resize::WindowHeight(Pixels(px)) => {
                return col.set_height(area, Some(Width::fixed(px)));
            }
            Resize::WindowHeight(Percent(p)) => {
                return col.set_height(
                    area,
                    Some(Width::percent(p.into(), f64::from(MAX_HEIGHT_PERCENT))),
                );
            }
            Resize::WindowHeight(PercentDelta(delta)) => {
                let points = col.height_intent().fraction(area.height, col.row_gap(area)) * 100.;
                let size = Width::percent(points + f64::from(delta), f64::from(MAX_HEIGHT_PERCENT));
                return col.set_height(area, Some(size));
            }
            Resize::WindowHeight(Preset(forward)) => {
                let size = col.height_intent().preset(
                    &options.preset_window_heights,
                    area.height,
                    col.row_gap(area),
                    forward,
                );
                return col.set_height(area, Some(size));
            }
        };
        if let Some(size) = next {
            if !col.full_width && col.width == size {
                return false;
            }
            col.full_width = false;
            col.width = size;
        }
        let width = col.bound_width(col.width_intent().resolve(area));
        self.apply_width(index, width);
        true
    }

    fn apply_width(&mut self, index: usize, width: f64) {
        let grid = self.area().grid;
        let col = &mut self.workspace_mut().columns[index];
        if col.set_width(width, grid) {
            self.position_from(index + 1);
            self.fit_active();
        }
    }

    pub(super) fn drag_width(&mut self, px: i32) -> bool {
        let index = self.active_column();
        let area = self.area();
        let col = &mut self.workspace_mut().columns[index];
        let width = col.bound_width(Width::fixed(px).resolve(area));
        if super::request_width(width) == col.requested_width {
            return false;
        }
        col.full_width = false;
        col.width = Width::Fixed(width);
        self.apply_width(index, width);
        true
    }
}

impl Column {
    fn width_intent(&self) -> Width {
        if self.full_width {
            Width::Proportion(1.)
        } else {
            self.width
        }
    }

    fn height_intent(&self) -> Width {
        let tile = &self.tiles[self.focused];
        match self.manual_height {
            Some((id, size)) if tile.id == id => size,
            _ => Width::Fixed(tile.requested_height.into()),
        }
    }

    fn set_height(&mut self, area: Area, size: Option<Width>) -> bool {
        if self.display == super::ColumnDisplay::Tabbed {
            return false;
        }
        let row = self.focused;
        let id = self.tiles[row].id;
        if let Some(size) = size {
            if self.manual_height == Some((id, size)) {
                return false;
            }
            if self.manual_height.is_some_and(|(old, _)| old != id) {
                // Restore the previous manual row to the automatic pool. Use the
                // mean as unit weight so that a new row gets an ordinary share.
                let others = self.tiles.iter().filter(|t| t.id != id);
                let mean = others.map(|t| f64::from(t.requested_height)).sum::<f64>()
                    / (self.tiles.len() - 1) as f64;
                for tile in &mut self.tiles {
                    tile.weight = f64::from(tile.requested_height) / mean;
                }
            }
            self.manual_height = Some((id, size));
        } else if self.manual_height.is_some_and(|(old, _)| old == id) {
            self.manual_height = None;
        } else if self.tiles[row].weight == 1. {
            return false;
        }
        self.tiles[row].weight = 1.;
        self.arrange_heights(area);
        true
    }

    pub(super) fn arrange(&mut self, area: Area) {
        let width = self.bound_width(self.width_intent().resolve(area));
        self.set_width(width, area.grid);
        self.arrange_heights(area);
    }

    fn set_width(&mut self, width: f64, grid: PixelGrid) -> bool {
        self.requested_width = super::request_width(width);
        let span = grid.extent(self.requested_width.into());
        let changed = span != self.occupied_width;
        self.occupied_width = span;
        changed
    }

    fn bound_width(&self, width: f64) -> f64 {
        let (min, max) = self.width_limits();
        bounded(width, min, max)
    }

    pub(super) fn can_drag_width(&self) -> bool {
        let (min, max) = self.width_limits();
        max == 0 || max > min
    }

    fn width_limits(&self) -> (i32, i32) {
        let mut min = 1;
        let mut max = 0;
        for tile in &self.tiles {
            min = min.max(tile.limits.min.w);
            let limit = tile.limits.max.w;
            if limit > 0 && (max == 0 || limit < max) {
                max = limit;
            }
        }
        (min, max)
    }

    fn row_gap(&self, area: Area) -> f64 {
        area.row_gap.min(area.height / self.tiles.len() as f64)
    }

    fn row_space(&self, area: Area, gap: f64) -> f64 {
        area.grid
            .align(area.height - gap * (self.tiles.len() - 1) as f64)
    }

    fn row_room(&self, area: Area, gap: f64) -> f64 {
        let tile = &self.tiles[self.focused];
        let minimum: f64 = self
            .tiles
            .iter()
            .filter(|t| t.id != tile.id)
            .map(|t| area.grid.extent(t.min_height()))
            .sum();
        area.grid
            .fitting_request(self.row_space(area, gap) - minimum)
    }

    pub(super) fn can_drag_height(&self, area: Area) -> bool {
        let tile = &self.tiles[self.focused];
        self.display == super::ColumnDisplay::Normal
            && tile.bound_height(self.row_room(area, self.row_gap(area))) > tile.min_height()
    }

    pub(super) fn drag_height(&mut self, area: Area, px: i32) -> bool {
        let tile = &self.tiles[self.focused];
        let gap = self.row_gap(area);
        let target = Width::fixed(px).pixels(area.height, gap);
        let height = tile.bound_height(target.min(self.row_room(area, gap)));
        height != f64::from(tile.requested_height)
            && self.set_height(area, Some(Width::Fixed(height)))
    }

    pub(super) fn arrange_heights(&mut self, area: Area) {
        // Configure each tab for the same space. Changing selection then needs
        // no size negotiation, and the normal stack keeps its sizing intent.
        if self.display == super::ColumnDisplay::Tabbed {
            for tile in &mut self.tiles {
                tile.y = area.top;
                tile.resolve_height(area.height, area.grid);
            }
            return;
        }
        let gap = self.row_gap(area);
        if let [tile] = self.tiles.as_mut_slice() {
            let height = match self.manual_height {
                Some((_, size)) => size.pixels(area.height, gap).min(area.height),
                None => area.height,
            };
            tile.y = area.top;
            tile.resolve_height(height, area.grid);
            return;
        }

        let mut left = self.row_space(area, gap);
        let mut minimum = 0.;
        let mut weight = 0.;
        let mut manual = None;
        for tile in &mut self.tiles {
            if let Some((id, size)) = self.manual_height
                && tile.id == id
            {
                manual = Some((tile, size));
                continue;
            }
            // Until a request is chosen, the row occupies its minimum reservation.
            tile.requested_height = 0;
            tile.occupied_height = area.grid.extent(tile.min_height());
            minimum += tile.occupied_height;
            weight += tile.weight;
        }
        if let Some((tile, size)) = manual {
            // The user's target may consume spare space, never a sibling's minimum.
            let room = area.grid.fitting_request(left - minimum);
            tile.resolve_height(size.pixels(area.height, gap).min(room), area.grid);
            left -= tile.occupied_height;
        }
        let (unit, mut spare) = self.auto_height_unit(left, weight, area.grid);
        let mut y = area.top;
        let mut remainder = 0.;
        for tile in &mut self.tiles {
            tile.y = y;
            if tile.requested_height == 0 {
                // Carry the projected error, not just the logical rounding error.
                // Reserve all later minima before spending the last spare pixel.
                let exact = unit * tile.weight + remainder;
                let minimum = tile.occupied_height;
                let limit = area.grid.fitting_request(minimum + spare);
                tile.resolve_height(exact.min(limit), area.grid);
                remainder = exact - tile.occupied_height;
                spare -= tile.occupied_height - minimum;
            }
            y += tile.occupied_height + gap;
        }
    }

    // Zero height marks an unresolved row. If clamping all shares needs extra
    // room, only minimums are certain to bind; if it frees room, only maximums
    // are. Pin that side and redistribute until the remaining shares fit.
    fn auto_height_unit(&mut self, mut left: f64, mut weight: f64, grid: PixelGrid) -> (f64, f64) {
        while weight > 0. {
            let unit = left / weight;
            let mut deficit = 0.;
            let mut surplus = 0.;
            let mut minimum = 0.;
            for tile in self.tiles.iter().filter(|t| t.requested_height == 0) {
                let share = unit * tile.weight;
                let min = tile.occupied_height;
                minimum += min;
                deficit += (min - share).max(0.);
                surplus += (share - tile.max_span(grid)).max(0.);
            }
            if deficit == 0. && surplus == 0. {
                return (unit, left - minimum);
            }
            let bind_min = deficit >= surplus;
            weight = 0.;
            for tile in self.tiles.iter_mut().filter(|t| t.requested_height == 0) {
                let share = unit * tile.weight;
                if bind_min && tile.occupied_height > share {
                    tile.requested_height = tile.limits.min.h.max(1);
                } else if !bind_min && tile.max_span(grid) < share {
                    tile.resolve_height(tile.limits.max.h.into(), grid);
                } else {
                    weight += tile.weight;
                    continue;
                }
                left -= tile.occupied_height;
            }
        }
        (0., 0.)
    }
}

impl Tile {
    fn resolve_height(&mut self, height: f64, grid: PixelGrid) {
        self.requested_height = super::request_height(self.bound_height(height));
        self.occupied_height = grid.extent(self.requested_height.into());
    }

    fn max_span(&self, grid: PixelGrid) -> f64 {
        if self.limits.max.h > 0 {
            grid.extent(f64::from(self.limits.max.h).max(self.min_height()))
        } else {
            f64::INFINITY
        }
    }

    fn min_height(&self) -> f64 {
        f64::from(self.limits.min.h.max(1))
    }

    fn bound_height(&self, value: f64) -> f64 {
        bounded(value, self.limits.min.h, self.limits.max.h)
    }
}

#[cfg(test)]
mod tests {
    use super::{LayoutState, Resize::*, ResizeChange::*};
    use crate::layout::Limits;
    use crate::window::WindowId;

    fn stack(count: u64) -> LayoutState {
        use crate::layout::Width::Proportion;
        let mut layout = LayoutState::centered_fixture();
        let thirds = &[Proportion(1. / 3.), Proportion(0.5), Proportion(2. / 3.)];
        layout.options.preset_column_widths = std::borrow::Cow::Borrowed(thirds);
        layout.options.preset_window_heights = std::borrow::Cow::Borrowed(thirds);
        layout.set_viewport((1232., 800.).into());
        for n in 1..=count {
            layout.insert_window(WindowId::from_raw(n), Limits::default());
            if n > 1 {
                assert!(layout.consume_or_expel(crate::layout::Step::Prev));
            }
        }
        layout
    }

    fn heights(layout: &LayoutState) -> [f64; 3] {
        [1, 2, 3].map(|n| layout.geometry(WindowId::from_raw(n)).unwrap().size.h)
    }

    #[test]
    fn integral_percentages_and_oversized_fixed_widths_keep_their_direction() {
        let mut l = stack(1);
        l.resize_focused(ColumnWidth(Pixels(13000)));
        assert!(!l.resize_focused(ColumnWidth(PercentDelta(10))));
        assert_eq!(l.active_width(), Some(13000));
        l.set_viewport((1632., 800.).into());
        l.resize_focused(ColumnWidth(Percent(29)));
        assert_eq!(l.sizes(None).next().unwrap().1.unwrap().w, 448);
    }

    #[test]
    fn overflowing_minimums_keep_focused_rows_visible_without_resizing() {
        let mut l = stack(3);
        for (index, h) in [(1, 400), (2, 400), (3, 100)] {
            l.update_limits(
                WindowId::from_raw(index),
                Limits {
                    min: (0, h).into(),
                    ..Default::default()
                },
            );
        }
        let sizes = heights(&l);
        for index in [3, 2, 1, 3] {
            let id = WindowId::from_raw(index);
            l.focus_window(id);
            let rect = l.geometry(id).unwrap();
            assert!(rect.loc.y >= 24. && rect.loc.y + rect.size.h <= 776.);
            assert_eq!(heights(&l), sizes);
        }
    }

    #[test]
    fn mixed_presets_keep_their_order_across_equal_sizes_and_output_changes() {
        let mut l = stack(1);
        l.options.preset_column_widths = vec![
            super::Width::Fixed(584.),
            super::Width::Proportion(0.5),
            super::Width::Fixed(300.),
        ]
        .into();
        assert!(l.resize_focused(ColumnWidth(Preset(false))));
        assert_eq!(l.active_width(), Some(584));
        l.set_viewport((1632., 800.).into());
        assert_eq!(l.active_width(), Some(584));
        assert!(l.resize_focused(ColumnWidth(Preset(true))));
        assert_eq!(l.active_width(), Some(784));
        assert!(l.resize_focused(ColumnWidth(Preset(true))));
        assert_eq!(l.active_width(), Some(300));
        assert!(l.resize_focused(ColumnWidth(Preset(true))));
        assert_eq!(l.active_width(), Some(584));
    }

    #[test]
    fn presets_cycle_by_intent_even_at_a_client_limit() {
        let id = WindowId::from_raw;
        let mut l = stack(1);
        l.insert_window(id(2), Limits::default());
        l.focus_window(id(1));
        l.update_limits(
            id(1),
            Limits {
                max: (300, 0).into(),
                ..Default::default()
            },
        );
        assert!(l.resize_focused(ColumnWidth(Preset(true))));
        assert!(l.resize_focused(ColumnWidth(Preset(true))));
        assert_eq!(l.geometry(id(2)).unwrap().loc.x, 316.);
        l.update_limits(id(1), Limits::default());
        assert_eq!(l.geometry(id(2)).unwrap().loc.x, 400.);
        l.resize_focused(ColumnWidth(Preset(false)));
        assert_eq!(l.geometry(id(2)).unwrap().loc.x, 800.);
        assert_eq!(l.geometry(id(2)).unwrap().size.w, 584.);
    }

    #[test]
    fn full_width_restores_the_fixed_size_and_deltas_keep_proportion() {
        let mut l = stack(1);
        let id = l.focused_window().unwrap();
        l.resize_focused(ColumnWidth(Pixels(284)));
        l.resize_focused(FullWidth(crate::operation::DesiredState::Toggle));
        l.set_viewport((1632., 800.).into());
        assert_eq!(l.geometry(id).unwrap().size.w, 1584.);
        l.resize_focused(FullWidth(crate::operation::DesiredState::Toggle));
        assert_eq!(l.geometry(id).unwrap().size.w, 284.);
        l.resize_focused(ColumnWidth(PercentDelta(10)));
        l.set_viewport((1232., 800.).into());
        assert_eq!(l.geometry(id).unwrap().size.w, 329.);
        l.resize_focused(FullWidth(crate::operation::DesiredState::Toggle));
        l.resize_focused(ColumnWidth(PercentDelta(-10)));
        assert_eq!(l.geometry(id).unwrap().size.w, 1064.);
    }

    #[test]
    fn changing_the_manual_row_preserves_the_other_rows_ratio() {
        let mut l = stack(3);
        l.focus_window(WindowId::from_raw(2));
        l.resize_focused(WindowHeight(Pixels(360)));
        assert_eq!(heights(&l), [180., 360., 180.]);
        l.focus_window(WindowId::from_raw(3));
        l.resize_focused(WindowHeight(Pixels(120)));
        assert_eq!(heights(&l), [200., 400., 120.]);
        l.resize_focused(WindowHeight(Pixels(718)));
        assert_eq!(heights(&l), [1., 1., 718.]);
        l.resize_focused(WindowHeight(Pixels(120)));
        assert_eq!(heights(&l), [200., 400., 120.]);
        assert!(l.resize_focused(WindowHeight(Reset)));
        assert_eq!(heights(&l), [160., 320., 240.]);
        assert!(!l.resize_focused(WindowHeight(Reset)));
    }

    #[test]
    fn row_presets_survive_rounding_and_reserve_sibling_minimums() {
        let mut l = stack(3);
        l.set_viewport((1200., 801.5).into());
        assert_eq!(heights(&l), [241., 240., 241.]);
        l.resize_focused(WindowHeight(Preset(false)));
        assert_eq!(heights(&l), [113., 112., 497.]);
        l.update_limits(
            WindowId::from_raw(1),
            Limits {
                min: (0, 400).into(),
                ..Default::default()
            },
        );
        assert_eq!(heights(&l), [400., 1., 321.]);
        l.resize_focused(WindowHeight(Preset(false)));
        l.update_limits(WindowId::from_raw(1), Limits::default());
        l.set_viewport((1200., 1032.).into());
        assert_eq!(heights(&l), [234., 234., 484.]);
        l.resize_focused(WindowHeight(PercentDelta(10)));
        assert_eq!(heights(&l), [184., 184., 584.]);
    }

    #[test]
    fn automatic_rows_redistribute_only_binding_constraints() {
        let mut l = stack(3);
        let id = WindowId::from_raw;
        let mut min = Limits::default();
        min.min.h = 300;
        let mut max = Limits::default();
        max.max.h = 60;
        l.update_limits(id(1), min);
        l.update_limits(id(2), max);
        assert_eq!(heights(&l), [330., 60., 330.]);
        min.min.h = 500;
        max.max.h = 150;
        l.update_limits(id(1), min);
        l.update_limits(id(2), max);
        assert_eq!(heights(&l), [500., 110., 110.]);
        l.update_limits(id(3), min);
        assert_eq!(heights(&l), [500., 1., 500.]);
        l.update_limits(id(1), max);
        l.update_limits(id(3), max);
        assert_eq!(heights(&l), [150., 150., 150.]);
    }

    #[test]
    fn relative_pixels_start_from_the_client_size_on_both_layers() {
        for delta in [-1, 1] {
            for floating in [false, true] {
                let mut l = stack(1);
                l.set_viewport((1233., 801.).into());
                l.resize_focused(WindowHeight(Percent(50)));
                let id = l.focused_window().unwrap();
                if floating {
                    l.toggle_floating();
                }
                assert_eq!(l.geometry(id).unwrap().size, (584., 369.).into());
                assert_eq!(l.target_size(id), Some((584, 369).into()));
                for change in [
                    ColumnWidth(PixelsDelta(delta)),
                    WindowHeight(PixelsDelta(delta)),
                ] {
                    if floating {
                        assert!(l.resize_float(change));
                    } else {
                        assert!(l.resize_focused(change));
                    }
                }
                assert_eq!(l.target_size(id), Some((584 + delta, 369 + delta).into()));
            }
        }
    }

    #[test]
    fn relative_pixels_use_the_resolved_size_and_reset_restores_proportions() {
        let mut l = stack(2);
        let id = l.focused_window().unwrap();
        let initial = l.geometry(id).unwrap().size;
        assert!(l.resize_focused(WindowHeight(PixelsDelta(-64))));
        assert!(l.resize_focused(ColumnWidth(PixelsDelta(64))));
        assert_eq!(
            l.geometry(id).unwrap().size,
            (initial.w + 64., initial.h - 64.).into()
        );
        assert!(l.resize_focused(WindowHeight(Reset)));
        assert!(l.resize_focused(ColumnWidth(Reset)));
        assert_eq!(l.geometry(id).unwrap().size, initial);
        assert!(l.resize_focused(FullWidth(crate::operation::DesiredState::On)));
        assert!(!l.resize_focused(FullWidth(crate::operation::DesiredState::On)));
        assert!(l.resize_focused(FullWidth(crate::operation::DesiredState::Off)));
        assert_eq!(l.geometry(id).unwrap().size.w, initial.w);
    }

    #[test]
    fn empty_zero_and_saturated_changes_are_noops() {
        let mut l = stack(0);
        assert!(!l.resize_focused(FullWidth(crate::operation::DesiredState::Toggle)));
        let id = WindowId::from_raw(1);
        l.insert_window(id, Limits::default());
        assert!(!l.resize_focused(WindowHeight(PercentDelta(0))));
        assert!(!l.resize_focused(WindowHeight(Reset)));
        assert!(l.resize_focused(ColumnWidth(Percent(i32::MAX))));
        assert!(!l.resize_focused(ColumnWidth(PercentDelta(1))));
        assert!(l.resize_focused(WindowHeight(Percent(50))));
        assert_eq!(l.geometry(id).unwrap().size, (11984., 368.).into());
        assert!(l.resize_focused(WindowHeight(Pixels(i32::MIN))));
        assert!(!l.resize_focused(WindowHeight(Pixels(1))));
        assert_eq!(l.geometry(id).unwrap().size.h, 1.);
        l.resize_focused(WindowHeight(Reset));
        assert_eq!(l.geometry(id).unwrap().size.h, 752.);
    }
}
