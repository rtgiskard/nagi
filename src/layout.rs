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
        if self.find_window(id).is_some() {
            return;
        }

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

    pub fn focused_in_direction(&self, direction: FocusDirection) -> Option<WindowId> {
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
        self.workspace.columns[target.0]
            .windows
            .get(target_index)
            .copied()
    }

    pub fn new_window_size(&self) -> Option<Size<f64, Logical>> {
        let width = self.viewport.w * 0.5;
        let height = self.viewport.h - self.margin * 2.0;
        (width > 0.0 && height > 0.0).then(|| (width, height).into())
    }

    pub fn placements(&self) -> impl Iterator<Item = (WindowId, Rectangle<f64, Logical>)> + '_ {
        let size = self.new_window_size();
        self.workspace
            .columns
            .iter()
            .enumerate()
            .flat_map(move |(index, column)| {
                let offset = index as f64 - self.workspace.focused_column as f64;
                let rows = column.windows.len() as f64;
                let geometry = size.map(|size| {
                    let x = (self.viewport.w - size.w) * 0.5 + offset * (size.w + self.gap);
                    let height = (size.h - self.gap * (rows - 1.0)) / rows;
                    (x, size.w, height)
                });
                column.windows.iter().enumerate().map(move |(row, &id)| {
                    // A missing output must not unmap an otherwise mapped surface.
                    let rect = geometry.map_or_else(Rectangle::default, |(x, width, height)| {
                        let y = self.margin + row as f64 * (height + self.gap);
                        Rectangle::new((x, y).into(), (width, height).into())
                    });
                    (id, rect)
                })
            })
    }

    #[cfg(test)]
    fn geometry(&self, id: WindowId) -> Option<Rectangle<f64, Logical>> {
        self.placements()
            .find(|(key, _)| *key == id)
            .map(|(_, rect)| rect)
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
    fn directional_focus_preserves_column_or_row_semantics() {
        let mut layout = layout();
        assert_eq!(
            layout.focused_in_direction(FocusDirection::Left),
            Some(WindowId::from_raw(2))
        );
        assert!(layout.focus_window(WindowId::from_raw(2)));
        assert_eq!(
            layout.focused_in_direction(FocusDirection::Left),
            Some(WindowId::from_raw(1))
        );
        assert!(layout.focus_window(WindowId::from_raw(1)));
        assert_eq!(layout.focused_in_direction(FocusDirection::Up), None);
    }

    #[test]
    fn moving_focus_recenters_and_removing_a_preceding_column_keeps_it_centered() {
        let mut layout = layout();
        let center = layout.geometry(WindowId::from_raw(3)).unwrap();
        let left = layout.focused_in_direction(FocusDirection::Left).unwrap();
        assert!(layout.focus_window(left));
        assert_eq!(layout.geometry(left), Some(center));
        assert!(layout.geometry(WindowId::from_raw(3)).unwrap().loc.x > center.loc.x);
        layout.remove_window(WindowId::from_raw(1));
        assert_eq!(layout.focused_window(), Some(left));
        assert_eq!(layout.geometry(left), Some(center));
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
        assert_eq!(layout.focused_in_direction(FocusDirection::Right), None);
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
