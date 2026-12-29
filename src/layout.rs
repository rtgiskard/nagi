use smithay::utils::{Logical, Rectangle, Size};

use crate::window::WindowId;

const DEFAULT_GAP: f64 = 16.0;
const DEFAULT_MARGIN: f64 = 24.0;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FocusDirection {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Limits {
    pub min: Size<i32, Logical>,
    pub max: Size<i32, Logical>,
}

#[derive(Clone, Copy, Debug)]
enum Width {
    Proportion(f64),
    Fixed(f64),
}

impl Width {
    fn initial(limits: Limits) -> Self {
        if limits.min.w > 0 && limits.min.w == limits.max.w {
            Self::Fixed(limits.min.w.into())
        } else {
            Self::Proportion(0.5)
        }
    }

    fn resolve(self, area: Area) -> f64 {
        match self {
            Self::Fixed(w) => w,
            Self::Proportion(p) => ((area.width + area.gap) * p - area.gap).max(1.),
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Area {
    width: f64,
    height: f64,
    top: f64,
    gap: f64,
}

impl Area {
    fn new(size: Size<f64, Logical>) -> Self {
        let height = (size.h - 2. * DEFAULT_MARGIN)
            .max(size.h / 2.)
            .max(1.)
            .min(size.h);
        Self {
            width: (size.w - 2. * DEFAULT_MARGIN).max(size.w / 2.),
            height,
            top: (size.h - height) / 2.,
            gap: DEFAULT_GAP.min(size.w / 4.),
        }
    }
}

#[derive(Clone, Debug)]
struct Tile {
    id: WindowId,
    limits: Limits,
    weight: f64,
    y: f64,
    height: f64,
}

impl Tile {
    fn new(id: WindowId, limits: Limits) -> Self {
        Self {
            id,
            limits,
            weight: 1.,
            y: 0.,
            height: 0.,
        }
    }
}

#[derive(Clone, Debug)]
struct Column {
    tiles: Vec<Tile>,
    focused: usize,
    width: Width,
    x: f64,
    resolved: f64,
}

fn bounded(value: f64, min: i32, max: i32) -> f64 {
    let upper = if max > 0 {
        f64::from(max)
    } else {
        f64::INFINITY
    };
    value.min(upper).max(f64::from(min.max(1)))
}

impl Column {
    fn arrange(&mut self, area: Area) {
        if let [tile] = self.tiles.as_mut_slice() {
            let limits = tile.limits;
            self.resolved = bounded(self.width.resolve(area), limits.min.w, limits.max.w);
            tile.y = area.top;
            tile.height = bounded(area.height, limits.min.h, limits.max.h);
            return;
        }
        let mut min = 1;
        let mut max = 0;
        for tile in &self.tiles {
            min = min.max(tile.limits.min.w);
            let limit = tile.limits.max.w;
            if limit > 0 && (max == 0 || limit < max) {
                max = limit;
            }
        }
        self.resolved = bounded(self.width.resolve(area), min, max);
        let count = self.tiles.len();
        let gap = DEFAULT_GAP.min(area.height / count as f64);
        let mut left = area.height - gap * (count - 1) as f64;
        let mut weight = 0.;
        for tile in &mut self.tiles {
            tile.height = 0.;
            weight += tile.weight;
        }
        // Resolve the binding side first: minimums reduce the remaining share,
        // maximums increase it. A zero height denotes an unassigned tile.
        for _ in 0..count {
            let unit = left / weight;
            let mut total = 0.;
            for t in &self.tiles {
                if t.height == 0. {
                    total += bounded(unit * t.weight, t.limits.min.h, t.limits.max.h);
                }
            }
            let mut changed = false;
            let constrain_min = total >= left;
            for t in &mut self.tiles {
                if t.height != 0. {
                    continue;
                }
                let share = unit * t.weight;
                let h = bounded(share, t.limits.min.h, t.limits.max.h);
                if (constrain_min && h > share) || (!constrain_min && h < share) {
                    t.height = h;
                    left -= h;
                    weight -= t.weight;
                    changed = true;
                }
            }
            if !changed {
                for t in &mut self.tiles {
                    if t.height == 0. {
                        t.height = unit * t.weight;
                    }
                }
                break;
            }
        }
        let mut y = area.top;
        let mut remainder = 0.;
        for t in &mut self.tiles {
            t.y = y;
            let exact = t.height + remainder;
            t.height = bounded(exact.round(), t.limits.min.h, t.limits.max.h);
            remainder = exact - t.height;
            y += t.height + gap;
        }
    }

    fn rect(&self, row: usize) -> Rectangle<f64, Logical> {
        let t = &self.tiles[row];
        Rectangle::new((self.x, t.y).into(), (self.resolved, t.height).into())
    }
}

#[derive(Clone, Debug, Default)]
struct Workspace {
    columns: Vec<Column>,
    focused_column: usize,
}

/// Pure window placement state. It deliberately knows window identities, not
/// Smithay objects, so layout behavior can be tested without a Wayland server.
#[derive(Clone, Debug, Default)]
pub struct LayoutState {
    viewport: Size<f64, Logical>,
    area: Area,
    workspace: Workspace,
}

impl LayoutState {
    pub fn set_viewport(&mut self, viewport: Size<f64, Logical>) {
        self.viewport = viewport;
        self.area = Area::new(viewport);
        for col in &mut self.workspace.columns {
            col.arrange(self.area);
        }
        self.position_from(0);
    }

    fn position_from(&mut self, first: usize) {
        let columns = &mut self.workspace.columns;
        let mut x = if first == 0 {
            0.
        } else {
            let prev = &columns[first - 1];
            prev.x + prev.resolved + self.area.gap
        };
        for col in &mut columns[first..] {
            col.x = x;
            x += col.resolved + self.area.gap;
        }
    }

    pub fn insert_window(&mut self, id: WindowId, limits: Limits) {
        debug_assert!(self.find_window(id).is_none());
        let mut column = Column {
            tiles: vec![Tile::new(id, limits)],
            focused: 0,
            width: Width::initial(limits),
            x: 0.,
            resolved: 0.,
        };
        column.arrange(self.area);
        let ws = &mut self.workspace;
        let index = (ws.focused_column + 1).min(ws.columns.len());
        ws.columns.insert(index, column);
        ws.focused_column = index;
        self.position_from(index);
    }

    pub fn update_limits(&mut self, id: WindowId, limits: Limits) -> usize {
        let (index, row) = self.find_window(id).expect("mapped window");
        let col = &mut self.workspace.columns[index];
        col.tiles[row].limits = limits;
        let old = col.resolved;
        col.arrange(self.area);
        if old != col.resolved {
            self.position_from(index + 1);
        }
        index
    }

    pub fn remove_window(&mut self, id: WindowId) -> bool {
        let Some((column_index, window_index)) = self.find_window(id) else {
            return false;
        };

        let column = &mut self.workspace.columns[column_index];
        column.tiles.remove(window_index);
        if column.tiles.is_empty() {
            self.workspace.columns.remove(column_index);
            if self.workspace.columns.is_empty() {
                self.workspace.focused_column = 0;
            } else if self.workspace.focused_column >= self.workspace.columns.len() {
                self.workspace.focused_column = self.workspace.columns.len() - 1;
            } else if column_index < self.workspace.focused_column {
                self.workspace.focused_column -= 1;
            }
        } else {
            if window_index < column.focused || column.focused == column.tiles.len() {
                column.focused -= 1;
            }
            column.arrange(self.area);
        }
        self.position_from(column_index);
        true
    }

    pub fn focused_window(&self) -> Option<WindowId> {
        let column = self.workspace.columns.get(self.workspace.focused_column)?;
        Some(column.tiles[column.focused].id)
    }

    pub fn focus_window(&mut self, id: WindowId) -> bool {
        let Some((column_index, window_index)) = self.find_window(id) else {
            return false;
        };
        self.workspace.focused_column = column_index;
        self.workspace.columns[column_index].focused = window_index;
        true
    }

    pub fn focus_direction(&mut self, direction: FocusDirection) -> Option<WindowId> {
        let column_index = self.workspace.focused_column;
        let window_index = self.workspace.columns.get(column_index)?.focused;
        let target = match direction {
            FocusDirection::Left => column_index.checked_sub(1).map(|index| (index, None)),
            FocusDirection::Right => (column_index + 1 < self.workspace.columns.len())
                .then_some((column_index + 1, None)),
            FocusDirection::Up => window_index
                .checked_sub(1)
                .map(|index| (column_index, Some(index))),
            FocusDirection::Down => (window_index + 1
                < self.workspace.columns[column_index].tiles.len())
            .then_some((column_index, Some(window_index + 1))),
        }?;

        let target_index = target
            .1
            .unwrap_or_else(|| self.workspace.columns[target.0].focused);
        self.workspace.focused_column = target.0;
        self.workspace.columns[target.0].focused = target_index;
        self.focused_window()
    }

    pub fn new_window_size(&self, limits: Limits) -> Option<Size<i32, Logical>> {
        self.request_size(
            (
                bounded(
                    Width::initial(limits).resolve(self.area),
                    limits.min.w,
                    limits.max.w,
                ),
                bounded(self.area.height, limits.min.h, limits.max.h),
            )
                .into(),
        )
    }

    fn request_size(&self, size: Size<f64, Logical>) -> Option<Size<i32, Logical>> {
        (self.viewport.w > 0. && self.viewport.h > 0.)
            .then(|| (size.w.floor().max(1.) as i32, size.h.round().max(1.) as i32).into())
    }

    pub fn view_x(&self) -> f64 {
        let Some(col) = self.workspace.columns.get(self.workspace.focused_column) else {
            return 0.;
        };
        col.x - ((self.viewport.w - col.resolved) * 0.5).max(0.)
    }

    pub fn ids(&self) -> impl Iterator<Item = WindowId> + '_ {
        self.workspace
            .columns
            .iter()
            .flat_map(|c| c.tiles.iter().map(|t| t.id))
    }

    pub fn sizes(
        &self,
        column: Option<usize>,
    ) -> impl Iterator<Item = (WindowId, Option<Size<i32, Logical>>)> + '_ {
        let cols = &self.workspace.columns;
        let slice = match column {
            Some(index) => &cols[index..=index],
            None => &cols[..],
        };
        slice.iter().flat_map(move |c| {
            c.tiles
                .iter()
                .map(move |t| (t.id, self.request_size((c.resolved, t.height).into())))
        })
    }

    pub fn placements_in_columns(
        &self,
        first: usize,
        last: usize,
    ) -> impl Iterator<Item = (WindowId, Rectangle<f64, Logical>)> + '_ {
        let focused = self.focused_window();
        let columns = &self.workspace.columns;
        let active = self.workspace.focused_column;
        let first = first.min(columns.len());
        let last = last.min(columns.len()).max(first);
        let positions = move |index: usize, row: usize| {
            (columns[index].tiles[row].id, columns[index].rect(row))
        };
        let front = (first..last)
            .contains(&active)
            .then(|| positions(active, columns[active].focused));
        front
            .into_iter()
            .chain((first..last).rev().flat_map(move |i| {
                columns[i]
                    .tiles
                    .iter()
                    .enumerate()
                    .rev()
                    .filter(move |(_, tile)| Some(tile.id) != focused)
                    .map(move |(row, _)| positions(i, row))
            }))
    }

    pub fn horizontal_column_range(&self, min_x: f64, max_x: f64) -> (usize, usize) {
        let cols = &self.workspace.columns;
        let first = cols.partition_point(|c| c.x < min_x);
        (
            first,
            first + cols[first..].partition_point(|c| c.x <= max_x),
        )
    }

    pub(crate) fn geometry(&self, id: WindowId) -> Option<Rectangle<f64, Logical>> {
        let (index, row) = self.find_window(id)?;
        Some(self.workspace.columns[index].rect(row))
    }

    fn find_window(&self, id: WindowId) -> Option<(usize, usize)> {
        self.workspace
            .columns
            .iter()
            .enumerate()
            .find_map(|(column_index, column)| {
                column
                    .tiles
                    .iter()
                    .position(|tile| tile.id == id)
                    .map(|window_index| (column_index, window_index))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{FocusDirection, LayoutState};
    use crate::window::WindowId;

    fn layout() -> LayoutState {
        let mut layout = LayoutState::default();
        layout.set_viewport((1200.0, 800.0).into());
        for id in 1..=3 {
            layout.insert_window(WindowId::from_raw(id), Default::default());
        }
        layout
    }

    #[test]
    fn new_windows_are_columns_and_focused() {
        let layout = layout();
        assert_eq!(layout.focused_window(), Some(WindowId::from_raw(3)));
        let first = layout
            .geometry(WindowId::from_raw(1))
            .expect("first geometry");
        let focused = layout
            .geometry(WindowId::from_raw(3))
            .expect("focused geometry");
        assert!(focused.loc.x > first.loc.x);
        assert_eq!(
            2. * focused.size.w + super::DEFAULT_GAP + 2. * super::DEFAULT_MARGIN,
            1200.
        );
    }

    #[test]
    fn geometry_follows_rows_even_outside_the_focused_column() {
        let mut layout = layout();
        let lower = WindowId::from_raw(4);
        let col = &mut layout.workspace.columns[1];
        col.tiles.push(super::Tile::new(lower, Default::default()));
        col.arrange(layout.area);
        let tile = layout.geometry(lower).unwrap();
        assert_eq!(tile.loc, (584., 408.).into());
        assert_eq!(tile.size, (568., 368.).into());
        assert_eq!(
            layout.placements_in_columns(1, 2).next(),
            Some((lower, tile))
        );
    }

    #[test]
    fn small_outputs_keep_the_focused_tile_in_view() {
        let mut layout = layout();
        for height in [48., 24., 1.] {
            layout.set_viewport((120., height).into());
            let tile = layout.geometry(layout.focused_window().unwrap()).unwrap();
            assert!(tile.size.h > 0. && tile.loc.y + tile.size.h <= height);
            let (first, last) =
                layout.horizontal_column_range(layout.view_x(), layout.view_x() + 120.);
            assert!(
                layout
                    .placements_in_columns(first, last)
                    .any(|(id, _)| Some(id) == layout.focused_window())
            );
        }
    }
    #[test]
    fn directional_focus_preserves_column_or_row_semantics() {
        let mut layout = layout();
        assert_eq!(
            layout.focus_direction(FocusDirection::Left),
            Some(WindowId::from_raw(2))
        );
        assert_eq!(layout.focused_window(), Some(WindowId::from_raw(2)));
        assert_eq!(
            layout.focus_direction(FocusDirection::Left),
            Some(WindowId::from_raw(1))
        );
        assert_eq!(layout.focused_window(), Some(WindowId::from_raw(1)));
        assert_eq!(layout.focus_direction(FocusDirection::Up), None);
    }

    #[test]
    fn moving_focus_recenters_and_removing_a_preceding_column_keeps_it_centered() {
        let mut layout = layout();
        let last = WindowId::from_raw(3);
        let original = layout.geometry(last).unwrap();
        let center = original.loc.x - layout.view_x();
        let left = layout.focus_direction(FocusDirection::Left).unwrap();
        assert_eq!(layout.geometry(last), Some(original));
        assert_eq!(layout.placements_in_columns(0, 3).next().unwrap().0, left);
        assert_eq!(
            layout.geometry(left).unwrap().loc.x - layout.view_x(),
            center
        );
        layout.remove_window(WindowId::from_raw(1));
        assert_eq!(layout.focused_window(), Some(left));
        assert_eq!(
            layout.geometry(left).unwrap().loc.x - layout.view_x(),
            center
        );
    }

    #[test]
    fn unmapped_windows_cannot_take_focus_and_can_remap() {
        let mut layout = layout();
        for id in 1..=3 {
            layout.remove_window(WindowId::from_raw(id));
        }
        let id = WindowId::from_raw(1);
        assert!(!layout.focus_window(id));
        assert_eq!(layout.focused_window(), None);
        assert_eq!(layout.focus_direction(FocusDirection::Right), None);
        layout.insert_window(id, Default::default());
        assert_eq!(layout.focused_window(), Some(id));
        assert_eq!(
            layout.geometry(id).unwrap().size.to_i32_round(),
            layout.new_window_size(Default::default()).unwrap()
        );
    }
    #[test]
    fn insert_beside_focus_and_preserve_fixed_width_across_resize() {
        let mut l = layout();
        let id = WindowId::from_raw;
        l.focus_window(id(1));
        l.insert_window(
            id(4),
            super::Limits {
                min: (400, 0).into(),
                max: (400, 0).into(),
            },
        );
        assert!(l.ids().eq([1, 4, 2, 3].map(id)));
        l.set_viewport((1920., 1080.).into());
        assert_eq!(l.geometry(id(4)).unwrap().size.w, 400.);
        assert_eq!(l.geometry(id(1)).unwrap().size.w, 928.);
        let x = l.geometry(id(2)).unwrap().loc.x;
        assert_eq!(x, 1360.);
        assert_eq!(l.horizontal_column_range(x, x), (2, 3));
        l.update_limits(
            id(4),
            super::Limits {
                min: (2000, 0).into(),
                ..Default::default()
            },
        );
        assert_eq!(l.view_x(), l.geometry(id(4)).unwrap().loc.x);
        assert_eq!(l.geometry(id(2)).unwrap().loc.x, x + 1600.);
    }

    #[test]
    fn constrained_weighted_rows_keep_selection_when_predecessor_leaves() {
        let mut l = layout();
        let id = WindowId::from_raw;
        let col = &mut l.workspace.columns[2];
        col.tiles[0].limits.min.h = 360;
        col.tiles.push(super::Tile::new(id(4), Default::default()));
        col.tiles.push(super::Tile::new(id(5), Default::default()));
        col.tiles[1].weight = 2.;
        col.arrange(l.area);
        assert_eq!(l.geometry(id(4)).unwrap().size.h, 240.);
        assert_eq!(l.geometry(id(5)).unwrap().size.h, 120.);
        l.focus_window(id(4));
        l.remove_window(id(3));
        assert_eq!(l.focused_window(), Some(id(4)));
        assert_eq!(l.geometry(id(4)).unwrap().loc.y, 24.);
    }

    #[test]
    fn removing_a_window_repairs_the_focused_column() {
        let mut layout = layout();
        assert!(layout.remove_window(WindowId::from_raw(3)));
        assert_eq!(layout.focused_window(), Some(WindowId::from_raw(2)));
        assert!(layout.geometry(WindowId::from_raw(3)).is_none());
    }
}
