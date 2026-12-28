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

#[derive(Clone, Debug, Default)]
struct Column {
    windows: Vec<WindowId>,
    focused: usize,
}

#[derive(Clone, Debug, Default)]
struct Workspace {
    columns: Vec<Column>,
    focused_column: usize,
}

/// Pure window placement state. It deliberately knows window identities, not
/// Smithay objects, so layout behavior can be tested without a Wayland server.
#[derive(Clone, Debug)]
pub struct LayoutState {
    viewport: Size<f64, Logical>,
    gap: f64,
    margin: f64,
    workspace: Workspace,
}

impl Default for LayoutState {
    fn default() -> Self {
        Self {
            viewport: (0.0, 0.0).into(),
            gap: DEFAULT_GAP,
            margin: DEFAULT_MARGIN,
            workspace: Workspace::default(),
        }
    }
}

impl LayoutState {
    pub fn set_viewport(&mut self, viewport: Size<f64, Logical>) {
        self.viewport = viewport;
    }

    pub fn insert_window(&mut self, id: WindowId) {
        debug_assert!(self.find_window(id).is_none(), "window already mapped");

        self.workspace.columns.push(Column {
            windows: vec![id],
            focused: 0,
        });
        self.workspace.focused_column = self.workspace.columns.len() - 1;
    }

    pub fn remove_window(&mut self, id: WindowId) -> bool {
        let Some((column_index, window_index)) = self.find_window(id) else {
            return false;
        };

        let column = &mut self.workspace.columns[column_index];
        column.windows.remove(window_index);
        if column.windows.is_empty() {
            self.workspace.columns.remove(column_index);
            if self.workspace.columns.is_empty() {
                self.workspace.focused_column = 0;
            } else if self.workspace.focused_column >= self.workspace.columns.len() {
                self.workspace.focused_column = self.workspace.columns.len() - 1;
            } else if column_index < self.workspace.focused_column {
                self.workspace.focused_column -= 1;
            }
        } else if column.focused >= column.windows.len() {
            column.focused = column.windows.len() - 1;
        }
        true
    }

    pub fn focused_window(&self) -> Option<WindowId> {
        let column = self.workspace.columns.get(self.workspace.focused_column)?;
        column.windows.get(column.focused).copied()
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
                < self.workspace.columns[column_index].windows.len())
            .then_some((column_index, Some(window_index + 1))),
        }?;

        let target_index = target
            .1
            .unwrap_or_else(|| self.workspace.columns[target.0].focused);
        self.workspace.focused_column = target.0;
        self.workspace.columns[target.0].focused = target_index;
        self.focused_window()
    }

    pub fn new_window_size(&self) -> Option<Size<f64, Logical>> {
        let width = self.viewport.w * 0.5;
        // Keep a usable tile when even the margins would fill the output.
        let height = (self.viewport.h - self.margin * 2.0).max(self.viewport.h * 0.5);
        (width > 0.0 && height > 0.0).then(|| (width, height).into())
    }

    pub fn view_x(&self) -> f64 {
        let width = self.viewport.w * 0.5;
        self.workspace.focused_column as f64 * (width + self.gap) - (self.viewport.w - width) * 0.5
    }

    pub fn ids(&self) -> impl Iterator<Item = WindowId> + '_ {
        self.workspace
            .columns
            .iter()
            .flat_map(|column| column.windows.iter().copied())
    }

    fn tile(
        &self,
        index: usize,
        row: usize,
        size: Option<Size<f64, Logical>>,
    ) -> Rectangle<f64, Logical> {
        let Some(size) = size else {
            return Rectangle::default();
        };
        let rows = self.workspace.columns[index].windows.len() as f64;
        let x = index as f64 * (size.w + self.gap);
        let height = (size.h - self.gap * (rows - 1.0)) / rows;
        let y = (self.viewport.h - size.h) * 0.5 + row as f64 * (height + self.gap);
        Rectangle::new((x, y).into(), (size.w, height).into())
    }

    pub fn placements_in_columns(
        &self,
        first: usize,
        last: usize,
    ) -> impl Iterator<Item = (WindowId, Rectangle<f64, Logical>)> + '_ {
        let size = self.new_window_size();
        let focused = self.focused_window();
        let columns = &self.workspace.columns;
        let active = self.workspace.focused_column;
        let first = first.min(columns.len());
        let last = last.min(columns.len()).max(first);
        let positions = move |index: usize, row: usize| {
            (columns[index].windows[row], self.tile(index, row, size))
        };
        let front = (first..last)
            .contains(&active)
            .then(|| positions(active, columns[active].focused));
        front
            .into_iter()
            .chain((first..last).rev().flat_map(move |i| {
                columns[i]
                    .windows
                    .iter()
                    .enumerate()
                    .rev()
                    .filter(move |(_, id)| Some(**id) != focused)
                    .map(move |(row, _)| positions(i, row))
            }))
    }

    pub fn horizontal_column_range(&self, min_x: f64, max_x: f64) -> (usize, usize) {
        let Some(size) = self.new_window_size() else {
            return (0, 0);
        };
        let stride = size.w + self.gap;
        if max_x < 0.0 {
            return (0, 0);
        }
        let first = (min_x / stride).ceil() as usize;
        let last = ((max_x / stride).floor() as usize + 1).min(self.workspace.columns.len());
        (first.min(last), last)
    }

    pub(crate) fn geometry(&self, id: WindowId) -> Option<Rectangle<f64, Logical>> {
        let (index, row) = self.find_window(id)?;
        Some(self.tile(index, row, self.new_window_size()))
    }

    fn find_window(&self, id: WindowId) -> Option<(usize, usize)> {
        self.workspace
            .columns
            .iter()
            .enumerate()
            .find_map(|(column_index, column)| {
                column
                    .windows
                    .iter()
                    .position(|window| *window == id)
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
            layout.insert_window(WindowId::from_raw(id));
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
        assert_eq!(focused.size.w, 600.0);
    }

    #[test]
    fn geometry_follows_rows_even_outside_the_focused_column() {
        let mut layout = layout();
        let lower = WindowId::from_raw(4);
        layout.workspace.columns[1].windows.push(lower);
        let tile = layout.geometry(lower).unwrap();
        assert_eq!(tile.loc, (616., 408.).into());
        assert_eq!(tile.size, (600., 368.).into());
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
        layout.insert_window(id);
        assert_eq!(layout.focused_window(), Some(id));
        assert_eq!(
            layout.geometry(id).unwrap().size,
            layout.new_window_size().unwrap()
        );
    }
    #[test]
    fn removing_a_window_repairs_the_focused_column() {
        let mut layout = layout();
        assert!(layout.remove_window(WindowId::from_raw(3)));
        assert_eq!(layout.focused_window(), Some(WindowId::from_raw(2)));
        assert!(layout.geometry(WindowId::from_raw(3)).is_none());
    }
}
