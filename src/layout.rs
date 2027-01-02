mod catalog;
pub(crate) use catalog::{TabGroup, WindowView, WorkspaceView};
mod floating;
mod interactive;
pub(crate) use interactive::{Drag, Edges};
mod layers;
mod movement;
pub(crate) use movement::MoveTarget;
mod outputs;
pub(crate) use outputs::OutputItem;
mod overview;
pub(crate) use overview::DropTarget;
mod sizing;
mod view;
mod workspaces;
use floating::Floating;
use workspaces::Slot;
pub(crate) use workspaces::{Selection, WorkspaceTarget};

pub(crate) const MAX_PIXELS: i32 = 100_000;
pub(crate) const MAX_WIDTH_PERCENT: i32 = 1_000;
pub(crate) const MAX_HEIGHT_PERCENT: i32 = 100;

pub(crate) use sizing::{Resize, ResizeChange};

use smithay::utils::{Logical, Rectangle, Size};

use crate::{output::OutputId, window::WindowId};

pub(crate) enum Reflow {
    Column(usize),
    Floating,
}

pub(crate) enum Removal {
    Hidden { removed: Option<WorkspaceId> },
    Current { resize_column: Option<usize> },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FocusDirection {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Step {
    Prev,
    Next,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Limits {
    pub min: Size<i32, Logical>,
    pub max: Size<i32, Logical>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Width {
    Proportion(f64),
    Fixed(f64),
}

impl Width {
    fn initial(limits: Limits, default: Option<Self>) -> Option<Self> {
        if limits.min.w > 0 && limits.min.w == limits.max.w {
            Some(Self::Fixed(limits.min.w.into()))
        } else {
            default
        }
    }

    fn resolve(self, area: Area) -> f64 {
        self.pixels(area.width, area.column_gap)
    }

    fn pixels(self, length: f64, gap: f64) -> f64 {
        match self {
            Self::Fixed(px) => px,
            Self::Proportion(p) => {
                let product = (length + gap) * p;
                let value = (product - gap).max(1.);
                // Avoid flooring a mathematically integral request one pixel short.
                if (value - value.round()).abs() <= 4. * f64::EPSILON * product {
                    value.round()
                } else {
                    value
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct PixelGrid {
    scale: f64,
}

impl Default for PixelGrid {
    fn default() -> Self {
        Self { scale: 1. }
    }
}

impl PixelGrid {
    fn align(self, length: f64) -> f64 {
        (length * self.scale).round() / self.scale
    }

    // The next integer configure can skip a pixel. Keep the largest request
    // whose rounded extent fits, leaving any unusable remainder at the edge.
    fn fitting_request(self, room: f64) -> f64 {
        let pixels = (room * self.scale).round();
        ((pixels + 0.5) / self.scale).ceil() - 1.
    }

    fn extent(self, length: f64) -> f64 {
        if length == 0. {
            0.
        } else {
            (length * self.scale).round().max(1.) / self.scale
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Area {
    grid: PixelGrid,
    width: f64,
    height: f64,
    left: f64,
    top: f64,
    column_gap: f64,
    row_gap: f64,
}

impl Area {
    fn new(
        work_area: Rectangle<f64, Logical>,
        options: &crate::config::layout::LayoutConfig,
        grid: PixelGrid,
    ) -> Self {
        let gap = grid.extent(options.gaps.into());
        let struts = &options.struts;
        // On small outputs shrink opposite margins together, keeping at least
        // half the span for tiles and preserving asymmetric reservations.
        let inset = |span: f64, start: u16, end: u16| {
            let near = f64::from(start) + gap;
            let total = near + f64::from(end) + gap;
            let available = (span - total).max(span / 2.).max(1.).min(span);
            let offset = if total > 0. {
                (span - available) * near / total
            } else {
                0.
            };
            (offset, available)
        };
        let (left, width) = inset(work_area.size.w, struts.left, struts.right);
        let (top, height) = inset(work_area.size.h, struts.top, struts.bottom);
        Self {
            grid,
            width,
            height,
            left: work_area.loc.x + left,
            top: work_area.loc.y + top,
            column_gap: gap.min(work_area.size.w / 4.),
            row_gap: gap,
        }
    }
}

#[derive(Clone, Debug)]
struct Tile {
    id: WindowId,
    limits: Limits,
    mapped_width: i32,
    weight: f64,
    y: f64,
    requested_height: i32,
    occupied_height: f64,
}

impl Tile {
    fn initial_width(&self, default: Option<Width>) -> Width {
        Width::initial(self.limits, default).unwrap_or(Width::Fixed(self.mapped_width.into()))
    }

    fn new(id: WindowId, limits: Limits, mapped_width: i32) -> Self {
        Self {
            id,
            limits,
            mapped_width,
            weight: 1.,
            y: 0.,
            requested_height: 0,
            occupied_height: 0.,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ColumnDisplay {
    #[default]
    Normal,
    Tabbed,
}

impl std::str::FromStr for ColumnDisplay {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "normal" => Ok(Self::Normal),
            "tabbed" => Ok(Self::Tabbed),
            _ => Err("expected normal or tabbed"),
        }
    }
}

#[derive(Clone, Debug)]
struct Column {
    display: ColumnDisplay,
    tiles: Vec<Tile>,
    focused: usize,
    width: Width,
    full_width: bool,
    manual_height: Option<(WindowId, Width)>,
    x: f64,
    requested_width: i32,
    occupied_width: f64,
}

// Relative pixel changes start from the integer size requested from the client.
fn request_width(width: f64) -> i32 {
    width.floor().max(1.) as i32
}

fn request_height(height: f64) -> i32 {
    height.round().max(1.) as i32
}

fn float_request(size: Size<f64, Logical>) -> Size<i32, Logical> {
    (request_width(size.w), request_height(size.h)).into()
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
    // A pixel-aligned extent may round down to a different logical size. Never
    // derive a configure or a relative resize from the occupied rectangle.
    fn requested_size(&self, tile: &Tile) -> Size<i32, Logical> {
        (self.requested_width, tile.requested_height).into()
    }

    fn single(tile: Tile, width: Width, full_width: bool, display: ColumnDisplay) -> Self {
        Self {
            display,
            tiles: vec![tile],
            focused: 0,
            width,
            full_width,
            manual_height: None,
            x: 0.,
            requested_width: 0,
            occupied_width: 0.,
        }
    }

    fn has_tabs(&self) -> bool {
        self.display == ColumnDisplay::Tabbed && self.tiles.len() > 1
    }

    fn visible_rows(&self) -> std::ops::Range<usize> {
        match self.display {
            ColumnDisplay::Normal => 0..self.tiles.len(),
            ColumnDisplay::Tabbed => self.focused..self.focused + 1,
        }
    }

    fn rect(&self, row: usize, area: Area) -> Rectangle<f64, Logical> {
        let t = &self.tiles[row];
        // A stack of minimum heights can exceed the display. Keep its selected
        // row visible without redistributing sizes or issuing new configures.
        let selected = &self.tiles[self.focused];
        let bottom = selected.y - area.top + selected.occupied_height;
        let shift = (bottom - area.grid.align(area.height))
            .max(0.)
            .min(selected.y - area.top);
        Rectangle::new(
            (self.x, t.y - shift).into(),
            (self.occupied_width, t.occupied_height).into(),
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct WorkspaceId(pub u64);

impl Default for WorkspaceId {
    fn default() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Clone, Debug, Default)]
struct Workspace {
    id: WorkspaceId,
    floating: Vec<Floating>,
    floating_active: bool,
    columns: Vec<Column>,
    focused_column: usize,
    screen_x: f64,
    // Only stale hidden workspaces need a separate projection. Compute it once
    // if actually shown, and use it for activation or discard on invalidation.
    deferred: Option<std::sync::OnceLock<Box<Workspace>>>,
}

impl Workspace {
    fn view_x(&self) -> f64 {
        self.columns
            .get(self.focused_column)
            .map_or(0., |col| col.x - self.screen_x)
    }

    fn reflow(&mut self, area: Area, work_area: Rectangle<f64, Logical>, centered: bool) {
        for item in &mut self.floating {
            item.reflow(work_area);
        }
        for col in &mut self.columns {
            col.arrange(area);
        }
        self.position_from(0, area.column_gap);
        self.fit(area, work_area, centered);
    }

    fn position_from(&mut self, first: usize, gap: f64) {
        let mut x = if first == 0 {
            0.
        } else {
            let prev = &self.columns[first - 1];
            prev.x + prev.occupied_width + gap
        };
        for col in &mut self.columns[first..] {
            col.x = x;
            x += col.occupied_width + gap;
        }
    }

    fn placements_in_columns(
        &self,
        area: Area,
        first: usize,
        last: usize,
    ) -> impl Iterator<Item = (WindowId, Rectangle<f64, Logical>, Option<usize>)> + '_ {
        let columns = &self.columns;
        let active = self.focused_column;
        let first = first.min(columns.len());
        let last = last.min(columns.len()).max(first);
        let positions = move |index: usize, row: usize| {
            let col = &columns[index];
            let tabs = col.has_tabs().then_some(index);
            (col.tiles[row].id, col.rect(row, area), tabs)
        };
        let front = (first..last)
            .contains(&active)
            .then(|| positions(active, columns[active].focused));
        front
            .into_iter()
            .chain((first..last).rev().flat_map(move |i| {
                columns[i]
                    .visible_rows()
                    .rev()
                    .filter(move |&row| i != active || row != columns[i].focused)
                    .map(move |row| positions(i, row))
            }))
    }

    fn selection(&self) -> Option<WindowId> {
        if self.floating_active {
            self.floating.last().map(|item| item.tile.id)
        } else {
            self.selected_tile()
        }
    }

    fn selected_tile(&self) -> Option<WindowId> {
        let column = self.columns.get(self.focused_column)?;
        Some(column.tiles[column.focused].id)
    }
}

/// State owned by one output: its geometry and the complete workspace stack.
#[derive(Clone, Debug, Default)]
pub(crate) struct WorkspaceStack {
    viewport: Size<f64, Logical>,
    work_area: Rectangle<f64, Logical>,
    area: Area,
    workspace: Workspace,
    leading_id: WorkspaceId,
    above: Vec<Workspace>,
    below: Vec<Workspace>,
}

impl WorkspaceStack {
    pub(crate) fn is_empty(&self) -> bool {
        self.workspace.columns.is_empty()
            && self.workspace.floating.is_empty()
            && self.above.is_empty()
            && self.below.is_empty()
    }

    pub(crate) fn view_x(&self) -> f64 {
        self.workspace.view_x()
    }

    // Snap the shared screen anchor before subtracting it from a column's
    // logical position. Reconstructing it later can move a half-pixel tie.
    pub(crate) fn projected_view_x(&self, scroll: f64) -> f64 {
        let ws = &self.workspace;
        let Some(column) = ws.columns.get(ws.focused_column) else {
            return scroll;
        };
        let scale = self.area.grid.scale;
        let screen = crate::output::pixel_position(ws.screen_x - scroll, scale);
        column.x - screen / scale
    }

    pub(crate) fn work_area(&self) -> Rectangle<f64, Logical> {
        self.work_area
    }

    pub(crate) fn focused_window(&self) -> Option<WindowId> {
        self.workspace.selection()
    }

    pub(crate) fn ids(&self) -> impl Iterator<Item = WindowId> + '_ {
        self.workspace
            .columns
            .iter()
            .flat_map(|c| c.tiles.iter().map(|t| t.id))
    }

    pub(crate) fn floating_placements(
        &self,
        view: f64,
    ) -> impl Iterator<Item = (WindowId, Rectangle<f64, Logical>)> + '_ {
        self.workspace.floating.iter().rev().map(move |item| {
            let mut rect = item.rect;
            rect.loc.x += view;
            (item.tile.id, rect)
        })
    }

    pub(crate) fn placements_in_columns(
        &self,
        first: usize,
        last: usize,
    ) -> impl Iterator<Item = (WindowId, Rectangle<f64, Logical>)> + '_ {
        self.projected_tiles(first, last)
            .map(|(id, rect, _)| (id, rect))
    }

    pub(crate) fn projected_tiles(
        &self,
        first: usize,
        last: usize,
    ) -> impl Iterator<Item = (WindowId, Rectangle<f64, Logical>, Option<usize>)> + '_ {
        self.workspace.placements_in_columns(self.area, first, last)
    }

    pub(crate) fn horizontal_column_range(&self, min_x: f64, max_x: f64) -> (usize, usize) {
        let cols = &self.workspace.columns;
        let first = cols.partition_point(|c| c.x < min_x);
        (
            first,
            first + cols[first..].partition_point(|c| c.x <= max_x),
        )
    }

    fn projected_slot(&self, id: WindowId) -> Option<Slot> {
        let slot = self.workspace.find(id)?;
        if let Slot::Tiled(index, row) = slot
            && !self.workspace.columns[index].visible_rows().contains(&row)
        {
            return None;
        }
        Some(slot)
    }

    pub(crate) fn projected_anchor(
        &self,
        id: WindowId,
        view: f64,
    ) -> Option<smithay::utils::Point<f64, Logical>> {
        Some(match self.projected_slot(id)? {
            Slot::Tiled(index, row) => self.workspace.columns[index].rect(row, self.area).loc,
            Slot::Floating(i) => {
                let mut loc = self.workspace.floating[i].rect.loc;
                loc.x += view;
                loc
            }
        })
    }

    pub(crate) fn focus_visible(&self, id: WindowId, tabs_only: bool) -> bool {
        match self.projected_slot(id) {
            Some(Slot::Tiled(index, _)) => !tabs_only || self.workspace.columns[index].has_tabs(),
            Some(Slot::Floating(_)) => !tabs_only,
            None => false,
        }
    }
}

/// Pure window placement state. It deliberately knows window identities, not
/// Smithay objects, so layout behavior can be tested without a Wayland server.
#[derive(Clone, Debug, Default)]
pub struct LayoutState {
    pub(crate) options: crate::config::layout::LayoutConfig,
    pub(crate) empty_above_first: bool,
    default_stack: WorkspaceStack,
    stacks: std::collections::HashMap<OutputId, WorkspaceStack>,
    active_output: Option<OutputId>,
}

impl LayoutState {
    pub(crate) fn stack_for_output(&self, id: &OutputId) -> Option<&WorkspaceStack> {
        self.stacks.get(id)
    }

    pub(crate) fn stack(&self) -> &WorkspaceStack {
        self.active_output
            .as_ref()
            .and_then(|id| self.stacks.get(id))
            .unwrap_or(&self.default_stack)
    }
    fn stack_mut(&mut self) -> &mut WorkspaceStack {
        self.stack_and_options().0
    }

    fn stack_and_options(&mut self) -> (&mut WorkspaceStack, &crate::config::layout::LayoutConfig) {
        let stack = match &self.active_output {
            Some(id) => self.stacks.get_mut(id).expect("bound output stack"),
            None => &mut self.default_stack,
        };
        (stack, &self.options)
    }

    fn workspace(&self) -> &Workspace {
        &self.stack().workspace
    }
    fn workspace_mut(&mut self) -> &mut Workspace {
        &mut self.stack_mut().workspace
    }
    fn above(&self) -> &[Workspace] {
        &self.stack().above
    }
    fn above_mut(&mut self) -> &mut Vec<Workspace> {
        &mut self.stack_mut().above
    }
    fn below(&self) -> &[Workspace] {
        &self.stack().below
    }
    fn below_mut(&mut self) -> &mut Vec<Workspace> {
        &mut self.stack_mut().below
    }
    fn area(&self) -> Area {
        self.stack().area
    }
    fn viewport(&self) -> Size<f64, Logical> {
        self.stack().viewport
    }

    #[cfg(test)]
    pub fn set_viewport(&mut self, viewport: Size<f64, Logical>) {
        self.set_output_geometry(viewport, Rectangle::from_size(viewport), 1.);
    }

    /// Only changes to the tiling area or view alignment affect existing stacks.
    /// Presets, defaults and animation parameters apply on their next use.
    pub(crate) fn reload_options(&mut self, options: crate::config::layout::LayoutConfig) -> bool {
        let old = std::mem::replace(&mut self.options, options);
        if old.gaps == self.options.gaps
            && old.struts == self.options.struts
            && old.center_focused_column == self.options.center_focused_column
            && old.always_center_single_column == self.options.always_center_single_column
        {
            return false;
        }
        let center_always = self.options.center_focused_column
            == crate::config::layout::CenterFocusedColumn::Always;
        let center_single = self.options.always_center_single_column;
        let centered = |workspace: &Workspace| {
            center_always || (center_single && workspace.columns.len() == 1)
        };
        for stack in std::iter::once(&mut self.default_stack).chain(self.stacks.values_mut()) {
            stack.area = Area::new(stack.work_area, &self.options, stack.area.grid);
            for workspace in stack.above.iter_mut().chain(&mut stack.below) {
                workspace.deferred = Some(Default::default());
            }
            let center = centered(&stack.workspace);
            stack.workspace.reflow(stack.area, stack.work_area, center);
        }
        true
    }

    pub(crate) fn set_output_geometry(
        &mut self,
        viewport: Size<f64, Logical>,
        area: Rectangle<f64, Logical>,
        scale: f64,
    ) -> bool {
        let changed = self.viewport() != viewport;
        self.stack_mut().viewport = viewport;
        if area == self.work_area() && scale == self.area().grid.scale {
            return changed;
        }
        let computed_area = Area::new(area, &self.options, PixelGrid { scale });
        let stack = self.stack_mut();
        stack.work_area = area;
        stack.area = computed_area;
        for ws in stack.above.iter_mut().chain(&mut stack.below) {
            ws.deferred = Some(Default::default());
        }
        self.reflow_workspace();
        true
    }

    pub(crate) fn work_area(&self) -> Rectangle<f64, Logical> {
        self.stack().work_area
    }

    #[cfg(test)]
    pub fn set_work_area(&mut self, area: Rectangle<f64, Logical>) -> bool {
        self.set_output_geometry(self.viewport(), area, self.area().grid.scale)
    }

    fn reflow_workspace(&mut self) {
        let centered = self.centered(self.workspace());
        let stack = self.stack_mut();
        stack
            .workspace
            .reflow(stack.area, stack.work_area, centered);
    }

    fn position_from(&mut self, first: usize) {
        let gap = self.area().column_gap;
        self.workspace_mut().position_from(first, gap);
    }

    #[cfg(test)]
    pub fn insert_window(&mut self, id: WindowId, limits: Limits) {
        self.insert_mapped_window(id, limits, 128);
    }

    pub(crate) fn insert_mapped_window(&mut self, id: WindowId, limits: Limits, mapped_width: i32) {
        debug_assert!(self.workspace().find(id).is_none());
        let tile = Tile::new(id, limits, mapped_width);
        let width = tile.initial_width(self.options.default_column_width);
        self.insert_column(Column::single(
            tile,
            width,
            false,
            self.options.default_column_display,
        ));
    }

    fn insert_column(&mut self, mut column: Column) {
        column.arrange(self.area());
        let ws = self.workspace_mut();
        let index = (ws.focused_column + 1).min(ws.columns.len());
        ws.floating_active = false;
        ws.columns.insert(index, column);
        self.position_from(index);
        if index == 0 {
            self.fit_active();
        } else {
            self.select_column(index);
        }
    }

    pub(crate) fn update_limits(&mut self, id: WindowId, limits: Limits) -> Option<Reflow> {
        let Some(slot) = self.workspace().find(id) else {
            self.edit_hidden(id, |ws, slot| ws.set_limits(&slot, limits));
            return None;
        };
        self.workspace_mut().set_limits(&slot, limits);
        let index = match slot {
            Slot::Floating(i) => {
                let work_area = self.work_area();
                self.workspace_mut().floating[i].reflow(work_area);
                return Some(Reflow::Floating);
            }
            Slot::Tiled(index, _) => index,
        };
        let area = self.area();
        let col = &mut self.workspace_mut().columns[index];
        let old = col.occupied_width;
        col.arrange(area);
        if old != col.occupied_width {
            self.position_from(index + 1);
            self.fit_active();
        }
        Some(Reflow::Column(index))
    }

    pub(crate) fn remove_window(&mut self, id: WindowId) -> Removal {
        let resize_column = match self.workspace().find(id) {
            Some(Slot::Floating(i)) => {
                self.workspace_mut().take_float(i);
                None
            }
            Some(Slot::Tiled(index, row)) => {
                let (_, empty) = self.workspace_mut().take_row(index, row);
                self.reflow_after_removal(index, empty)
            }
            None => {
                let removed = self.edit_hidden(id, |ws, slot| {
                    match slot {
                        Slot::Floating(i) => {
                            ws.take_float(i);
                        }
                        Slot::Tiled(index, row) => {
                            ws.take_row(index, row);
                        }
                    }
                    ws.empty().then_some(ws.id)
                });
                return Removal::Hidden { removed };
            }
        };
        Removal::Current { resize_column }
    }

    fn reflow_after_removal(&mut self, column_index: usize, empty: bool) -> Option<usize> {
        if !empty {
            let area = self.area();
            self.workspace_mut().columns[column_index].arrange(area);
        }
        self.position_from(column_index);
        self.fit_active();
        (!empty).then_some(column_index)
    }

    pub fn active_column(&self) -> usize {
        self.workspace().focused_column
    }

    pub fn active_width(&self) -> Option<i32> {
        self.workspace()
            .columns
            .get(self.active_column())
            .map(|col| col.requested_width)
    }

    #[cfg(test)]
    pub(crate) fn set_column_display(&mut self, display: Option<ColumnDisplay>) -> bool {
        self.column_edit(crate::operation::ColumnOperation::SetDisplay(display))
            .and_then(|edit| self.apply_column_edit(edit))
            .is_some()
    }

    pub fn focused_window(&self) -> Option<WindowId> {
        self.workspace().selection()
    }

    pub fn focus_window(&mut self, id: WindowId) -> bool {
        let Some(slot) = self.workspace().find(id) else {
            return false;
        };
        self.focus_slot(slot);
        true
    }

    fn focus_slot(&mut self, slot: Slot) {
        match slot {
            Slot::Floating(index) => {
                let ws = self.workspace_mut();
                ws.floating[index..].rotate_left(1);
                ws.floating_active = true;
            }
            Slot::Tiled(column_index, window_index) => {
                self.workspace_mut().floating_active = false;
                self.select_column(column_index);
                self.workspace_mut().columns[column_index].focused = window_index;
            }
        }
    }

    pub fn focus_member(
        &mut self,
        selection: Selection,
        step: Step,
        wrap: bool,
    ) -> Option<WindowId> {
        if self.floating_active() {
            return None;
        }
        let index = self.workspace().focused_column;
        match selection {
            Selection::Column => {
                let next = step.adjacent(index, self.workspace().columns.len(), wrap)?;
                self.select_column(next);
            }
            Selection::Window => {
                let col = self.workspace_mut().columns.get_mut(index)?;
                col.focused = step.adjacent(col.focused, col.tiles.len(), wrap)?;
            }
        }
        self.focused_window()
    }

    pub fn new_window_size(&self, limits: Limits) -> Option<Size<i32, Logical>> {
        let default = self.options.default_column_width;
        if !self.has_viewport() {
            return None;
        }
        let area = self.area();
        // A zero dimension in xdg_toplevel.configure leaves that axis to the client.
        let width = Width::initial(limits, default).map_or(0, |width| {
            request_width(bounded(width.resolve(area), limits.min.w, limits.max.w))
        });
        let height = request_height(bounded(area.height, limits.min.h, limits.max.h));
        Some((width, height).into())
    }

    pub(crate) fn cover_size(&self) -> Option<Size<i32, Logical>> {
        self.has_viewport().then(|| self.viewport().to_i32_ceil())
    }

    pub(crate) fn target_size(&self, id: WindowId) -> Option<Size<i32, Logical>> {
        if !self.has_viewport() {
            return None;
        }
        let ws = self.workspace();
        match ws.find(id)? {
            Slot::Tiled(index, row) => {
                let col = &ws.columns[index];
                Some(col.requested_size(&col.tiles[row]))
            }
            Slot::Floating(index) => Some(float_request(ws.floating[index].rect.size)),
        }
    }

    fn has_viewport(&self) -> bool {
        self.viewport().w > 0. && self.viewport().h > 0.
    }

    #[cfg(test)]
    fn ids(&self) -> impl Iterator<Item = WindowId> + '_ {
        self.stack().ids()
    }

    pub fn sizes(
        &self,
        column: Option<usize>,
    ) -> impl Iterator<Item = (WindowId, Option<Size<i32, Logical>>, bool)> + '_ {
        let ready = self.has_viewport();
        let cols = &self.workspace().columns;
        let slice = match column {
            Some(index) => &cols[index..=index],
            None => &cols[..],
        };
        slice
            .iter()
            .flat_map(move |c| {
                c.tiles
                    .iter()
                    .map(move |t| (t.id, ready.then(|| c.requested_size(t)), false))
            })
            .chain(
                self.workspace()
                    .floating
                    .iter()
                    .take(if column.is_none() {
                        self.workspace().floating.len()
                    } else {
                        0
                    })
                    .map(move |item| {
                        (
                            item.tile.id,
                            ready.then(|| float_request(item.rect.size)),
                            true,
                        )
                    }),
            )
    }

    pub(crate) fn geometry(&self, id: WindowId) -> Option<Rectangle<f64, Logical>> {
        match self.workspace().find(id)? {
            Slot::Tiled(index, row) => Some(self.workspace().columns[index].rect(row, self.area())),
            Slot::Floating(i) => Some(self.workspace().floating[i].rect),
        }
    }
}

#[cfg(test)]
impl LayoutState {
    // Fixed inputs for pixel-exact geometry tests, independent of desktop preferences.
    pub(crate) fn centered_fixture() -> Self {
        use crate::config::layout::{CenterFocusedColumn, Struts};
        let mut layout = Self::default();
        layout.options.gaps = 16;
        layout.options.default_column_width = Some(Width::Proportion(0.5));
        layout.options.struts = Struts {
            top: 8,
            bottom: 8,
            left: 8,
            right: 8,
        };
        layout.options.center_focused_column = CenterFocusedColumn::Always;
        layout
    }
}

#[cfg(test)]
mod tests {
    use super::LayoutState;
    use crate::{output::OutputId, window::WindowId};

    fn layout() -> LayoutState {
        let mut layout = LayoutState::centered_fixture();
        layout.set_viewport((1200.0, 800.0).into());
        for id in 1..=3 {
            layout.insert_window(WindowId::from_raw(id), Default::default());
        }
        layout
    }

    #[test]
    fn gaps_follow_the_output_before_sizing_and_after_reload() {
        let mut l = LayoutState::default();
        l.options.default_column_width = Some(super::Width::Proportion(0.5));
        let size = (1200., 800.).into();
        let bounds = super::Rectangle::from_size(size);
        let id = WindowId::from_raw;
        l.set_output_geometry(size, bounds, 1.);
        l.insert_window(id(1), Default::default());
        l.insert_window(id(2), Default::default());
        for (scale, gap, width) in [(1.25, 3., 588), (1., 2., 589), (1.25, 3., 588)] {
            assert!(l.set_output_geometry(size, bounds, scale));
            assert_eq!(l.target_size(id(1)).unwrap().w, width);
            let a = l.geometry(id(1)).unwrap();
            let b = l.geometry(id(2)).unwrap();
            assert_eq!(
                ((b.loc.x - a.loc.x) * scale).round(),
                (f64::from(width) * scale).round() + gap
            );
        }
        l.set_output_geometry(size, bounds, 0.25);
        for (gaps, pixels) in [(1, 1.), (0, 0.)] {
            let mut options = l.options.clone();
            options.gaps = gaps;
            l.reload_options(options);
            let a = l.geometry(id(1)).unwrap();
            assert_eq!((a.loc.y - 2.) * 0.25, pixels);
        }
    }

    #[test]
    fn fractional_strides_match_integer_client_requests() {
        let mut l = LayoutState::default();
        l.options.default_column_width = Some(super::Width::Fixed(401.));
        let size = (1600., 810.).into();
        l.set_output_geometry(size, super::Rectangle::from_size(size), 1.5);
        let id = WindowId::from_raw;
        for n in 1..=3 {
            l.insert_window(id(n), Default::default());
        }
        for n in 1..=2 {
            let a = l.geometry(id(n)).unwrap();
            let b = l.geometry(id(n + 1)).unwrap();
            assert_eq!(l.target_size(id(n)).unwrap().w, 401);
            assert_eq!((b.loc.x * 1.5).round() - (a.loc.x * 1.5).round(), 602. + 3.);
        }
        assert!(l.consume_or_expel(crate::layout::Step::Prev));
        let a = l.geometry(id(2)).unwrap();
        let b = l.geometry(id(3)).unwrap();
        assert_eq!((b.loc.y * 1.5).round() - (a.loc.y * 1.5).round(), 599. + 3.);
    }

    #[test]
    fn fractional_rows_share_the_budget_without_scrolling_on_focus() {
        let mut l = LayoutState::default();
        let size = (1200., 812.).into();
        l.set_output_geometry(size, super::Rectangle::from_size(size), 1.5);
        let id = WindowId::from_raw;
        for n in 1..=4 {
            l.insert_window(id(n), Default::default());
            if n > 1 {
                assert!(l.consume_or_expel(crate::layout::Step::Prev));
            }
        }
        // 802 logical pixels: four requests for 199 would overflow by 2 pixels.
        for selected in [1, 4] {
            l.focus_window(id(selected));
            let mut y = 6;
            for n in 1..=4 {
                let rect = l
                    .geometry(id(n))
                    .unwrap()
                    .to_physical_precise_round::<_, i32>(1.5);
                assert_eq!(rect.loc.y, y);
                let height = l.target_size(id(n)).unwrap().h;
                assert_eq!(rect.size.h, (f64::from(height) * 1.5).round() as i32);
                y += rect.size.h + 3;
            }
            assert_eq!(y - 3, 1209);
        }
    }

    #[test]
    fn rounded_maxima_do_not_overcommit_the_row_budget() {
        let mut l = LayoutState::default();
        // 1793 physical pixels for six rows. Each maximum occupies 299.
        let size = (1200., 1823. / 1.5).into();
        l.set_output_geometry(size, super::Rectangle::from_size(size), 1.5);
        let id = WindowId::from_raw;
        for n in 1..=6 {
            let limits = super::Limits {
                max: (0, 199).into(),
                ..Default::default()
            };
            l.insert_window(id(n), limits);
            if n > 1 {
                assert!(l.consume_or_expel(crate::layout::Step::Prev));
            }
        }
        let first = l.geometry(id(1)).unwrap();
        let last = l.geometry(id(6)).unwrap();
        assert_eq!(first.loc.y, 4.);
        assert_eq!(((last.loc.y + last.size.h) * 1.5).round(), 1813.);
    }

    #[test]
    fn reloading_gaps_reflows_existing_geometry() {
        let mut layout = layout();
        let before = layout.geometry(WindowId::from_raw(1)).unwrap();
        let mut options = layout.options.clone();
        options.gaps += 8;
        layout.reload_options(options);
        let after = layout.geometry(WindowId::from_raw(1)).unwrap();
        assert_ne!(before, after);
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
            2. * focused.size.w + layout.area().column_gap,
            layout.area().width
        );
    }

    #[test]
    fn asymmetric_margins_follow_the_usable_area_but_do_not_shrink_maximization() {
        let mut l = LayoutState::centered_fixture();
        l.options.gaps = 2;
        l.options.struts = crate::config::layout::Struts {
            top: 2,
            bottom: 4,
            left: 8,
            right: 28,
        };
        let bounds = super::Rectangle::new((40.5, 30.25).into(), (1040., 810.).into());
        l.set_work_area(bounds);
        let id = WindowId::from_raw;
        l.insert_window(id(1), Default::default());
        let target = l.focused_view().unwrap().target.unwrap();
        assert_eq!(target.loc, (301., 34.25).into());
        assert_eq!(target.size, (499., 800.).into());
        l.insert_window(id(2), Default::default());
        l.consume_or_expel(crate::layout::Step::Prev);
        l.resize_focused(super::Resize::FullWidth(crate::operation::DesiredState::On));
        let target = l.focused_view().unwrap().target.unwrap();
        assert_eq!(target.loc, (50.5, 435.25).into());
        assert_eq!(target.size, (1000., 399.).into());
        assert_eq!(l.work_area(), bounds);
    }

    #[test]
    fn extreme_insets_leave_space_for_tiles_and_zero_gaps_share_edges() {
        let mut l = LayoutState::centered_fixture();
        l.options.gaps = u16::MAX;
        l.set_viewport((80., 60.).into());
        l.insert_window(WindowId::from_raw(1), Default::default());
        l.resize_focused(super::Resize::FullWidth(crate::operation::DesiredState::On));
        let target = l.focused_view().unwrap().target.unwrap();
        assert_eq!(target.loc, (20., 15.).into());
        assert_eq!(target.size, (40., 30.).into());

        l.options.gaps = 0;
        l.set_viewport((1017., 700.).into());
        l.resize_focused(super::Resize::ColumnWidth(
            crate::layout::ResizeChange::Reset,
        ));
        l.insert_window(WindowId::from_raw(2), Default::default());
        let a = l.geometry(WindowId::from_raw(1)).unwrap();
        let b = l.geometry(WindowId::from_raw(2)).unwrap();
        assert_eq!(a.loc.x + a.size.w, b.loc.x);
        assert!(l.consume_or_expel(crate::layout::Step::Prev));
        let a = l.geometry(WindowId::from_raw(1)).unwrap();
        let b = l.geometry(WindowId::from_raw(2)).unwrap();
        assert_eq!(a.loc.y + a.size.h, b.loc.y);
    }

    #[test]
    fn fractional_reservations_shift_placements_but_not_fullscreen() {
        let mut l = layout();
        let viewport = (1200.5, 800.25).into();
        l.set_viewport(viewport);
        let full = l.focused_view().unwrap().target;
        let mut area = super::Rectangle::new((80.25, 40.5).into(), (1080.5, 736.75).into());
        assert!(l.set_work_area(area));
        assert!(!l.set_work_area(area));
        assert_eq!(l.cover_size(), Some((1201, 801).into()));
        assert_eq!(
            l.new_window_size(Default::default()),
            Some((508, 689).into())
        );

        let (id, mut rect) = l.stack().placements_in_columns(0, 3).next().unwrap();
        assert_eq!(l.target_size(id), Some((508, 689).into()));
        assert_eq!(l.stack().projected_anchor(id, l.view_x()), Some(rect.loc));
        rect.loc.x -= l.view_x();
        assert_eq!(rect.loc, (366.5, 64.5).into());
        assert_eq!(rect.size, (508., 689.).into());
        assert_eq!(l.focused_view().unwrap().target, Some(rect));
        let corner = l.resize_corner((600., 400.).into()).unwrap();
        assert!(corner.left && corner.top);

        area.loc = (0., 0.).into();
        assert!(l.set_work_area(area));
        let shifted = l.focused_view().unwrap().target.unwrap();
        assert_eq!(shifted.loc, (286.25, 24.).into());
        l.set_viewport(viewport);
        assert_eq!(l.focused_view().unwrap().target, full);
    }

    #[test]
    fn geometry_follows_rows_even_outside_the_focused_column() {
        let mut layout = layout();
        let lower = WindowId::from_raw(4);
        let area = layout.area();
        let col = &mut layout.workspace_mut().columns[1];
        col.tiles
            .push(super::Tile::new(lower, Default::default(), 128));
        col.arrange(area);
        let tile = layout.geometry(lower).unwrap();
        assert_eq!(tile.loc, (584., 408.).into());
        assert_eq!(tile.size, (568., 368.).into());
        assert_eq!(
            layout.stack().placements_in_columns(1, 2).next(),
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
            let (first, last) = layout
                .stack()
                .horizontal_column_range(layout.view_x(), layout.view_x() + 120.);
            assert!(
                layout
                    .stack()
                    .placements_in_columns(first, last)
                    .any(|(id, _)| Some(id) == layout.focused_window())
            );
        }
    }
    #[test]
    fn directional_focus_preserves_column_or_row_semantics() {
        let mut layout = layout();
        assert_eq!(
            layout.focus_member(
                crate::layout::Selection::Column,
                crate::layout::Step::Prev,
                false
            ),
            Some(WindowId::from_raw(2))
        );
        assert_eq!(layout.focused_window(), Some(WindowId::from_raw(2)));
        assert_eq!(
            layout.focus_member(
                crate::layout::Selection::Column,
                crate::layout::Step::Prev,
                false
            ),
            Some(WindowId::from_raw(1))
        );
        assert_eq!(layout.focused_window(), Some(WindowId::from_raw(1)));
        assert_eq!(
            layout.focus_member(
                crate::layout::Selection::Window,
                crate::layout::Step::Prev,
                false
            ),
            None
        );
    }

    #[test]
    fn tab_selection_controls_projection_without_losing_normal_row_sizes() {
        use super::{ColumnDisplay::*, Resize};
        let mut l = layout();
        let id = WindowId::from_raw;
        assert!(l.consume_or_expel(crate::layout::Step::Prev));
        assert!(l.resize_focused(Resize::height_px(180)));
        let old = l.geometry(id(3));
        assert!(l.set_column_display(Some(Tabbed)));
        assert!(!l.set_column_display(Some(Tabbed)));
        assert!(!l.resize_focused(Resize::WindowHeight(crate::layout::ResizeChange::Reset)));
        assert!(
            l.begin_drag(Some(super::Edges {
                bottom: true,
                ..Default::default()
            }))
            .is_none()
        );
        assert_eq!(l.geometry(id(3)).unwrap().size.h, 752.);
        assert_eq!(l.stack().projected_anchor(id(2), l.view_x()), None);
        assert!(l.focus_window(id(2)));
        assert!(l.focus_window(id(1)));
        assert!(
            l.stack()
                .placements_in_columns(0, 2)
                .map(|(id, _)| id)
                .eq([id(1), id(2)])
        );
        assert!(l.focus_window(id(3)));
        assert!(l.set_column_display(Some(Normal)));
        assert_eq!(l.geometry(id(3)), old);
    }

    #[test]
    fn removing_a_selected_tab_reveals_its_neighbor() {
        let mut l = LayoutState::default();
        l.options.default_column_display = super::ColumnDisplay::Tabbed;
        l.set_viewport((1200., 800.).into());
        let id = WindowId::from_raw;
        for n in 1..=3 {
            l.insert_window(id(n), Default::default());
            if n > 1 {
                assert!(l.consume_or_expel(crate::layout::Step::Prev));
            }
        }
        l.focus_window(id(2));
        l.remove_window(id(2));
        assert_eq!(l.focused_window(), Some(id(3)));
        assert!(
            l.stack()
                .placements_in_columns(0, 1)
                .map(|(id, _)| id)
                .eq([id(3)])
        );
        assert_eq!(
            l.workspaces()
                .next()
                .unwrap()
                .windows()
                .next()
                .unwrap()
                .target,
            None
        );
    }

    #[test]
    fn wrapping_stays_in_the_selected_stack() {
        let mut l = layout();
        let id = WindowId::from_raw;
        assert_eq!(
            l.focus_member(
                crate::layout::Selection::Window,
                crate::layout::Step::Next,
                true
            ),
            None
        );
        assert!(l.consume_or_expel(crate::layout::Step::Prev));
        assert_eq!(
            l.focus_member(
                crate::layout::Selection::Window,
                crate::layout::Step::Next,
                false
            ),
            None
        );
        assert_eq!(
            l.focus_member(
                crate::layout::Selection::Window,
                crate::layout::Step::Next,
                true
            ),
            Some(id(2))
        );
        assert_eq!(
            l.focus_member(
                crate::layout::Selection::Window,
                crate::layout::Step::Prev,
                true
            ),
            Some(id(3))
        );
        l.toggle_floating();
        assert_eq!(
            l.focus_member(
                crate::layout::Selection::Window,
                crate::layout::Step::Prev,
                true
            ),
            None
        );
        assert_eq!(l.focused_window(), Some(id(3)));
    }

    #[test]
    fn moving_focus_recenters_and_removing_a_preceding_column_keeps_it_centered() {
        let mut layout = layout();
        let last = WindowId::from_raw(3);
        let original = layout.geometry(last).unwrap();
        let center = original.loc.x - layout.view_x();
        let left = layout
            .focus_member(
                crate::layout::Selection::Column,
                crate::layout::Step::Prev,
                false,
            )
            .unwrap();
        assert_eq!(layout.geometry(last), Some(original));
        assert_eq!(
            layout.stack().placements_in_columns(0, 3).next().unwrap().0,
            left
        );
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
        assert_eq!(
            layout.focus_member(
                crate::layout::Selection::Column,
                crate::layout::Step::Next,
                false
            ),
            None
        );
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
        assert_eq!(l.stack().horizontal_column_range(x, x), (2, 3));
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
        let area = l.area();
        let col = &mut l.workspace_mut().columns[2];
        col.tiles[0].limits.min.h = 360;
        col.tiles
            .push(super::Tile::new(id(4), Default::default(), 128));
        col.tiles
            .push(super::Tile::new(id(5), Default::default(), 128));
        col.tiles[1].weight = 2.;
        col.arrange(area);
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
        layout.remove_window(WindowId::from_raw(3));
        assert_eq!(layout.focused_window(), Some(WindowId::from_raw(2)));
        assert!(layout.geometry(WindowId::from_raw(3)).is_none());
    }

    #[test]
    fn first_output_binding_migrates_default_stack_and_later_outputs_are_independent() {
        let id = WindowId::from_raw;
        let output_a = OutputId(std::sync::Arc::from("DP-1"));
        let output_b = OutputId(std::sync::Arc::from("DP-2"));
        let mut layout = LayoutState::default();
        layout.insert_window(id(1), Default::default());
        layout.bind_output(output_a.clone());
        assert_eq!(layout.focused_window(), Some(id(1)));
        assert_eq!(layout.stacks.len(), 1);
        layout.bind_output(output_b.clone());
        assert_eq!(layout.focused_window(), None);
        layout.insert_window(id(2), Default::default());
        layout.bind_output(output_a.clone());
        assert_eq!(layout.focused_window(), Some(id(1)));
        layout.bind_output(output_b.clone());
        assert_eq!(layout.focused_window(), Some(id(2)));
        layout.remove_output(&output_b, Some(&output_a));
        assert_eq!(layout.focused_window(), Some(id(1)));
        assert!(layout.focus_hidden_window(id(2)));
        layout.remove_output(&output_a, None);
        layout.bind_output(OutputId(std::sync::Arc::from("HDMI-1")));
        assert_eq!(layout.focused_window(), Some(id(2)));
        assert!(layout.focus_hidden_window(id(1)));
    }

    #[test]
    fn removing_an_empty_output_does_not_displace_the_survivor() {
        let id = WindowId::from_raw;
        let output_a = OutputId(std::sync::Arc::from("DP-1"));
        let output_b = OutputId(std::sync::Arc::from("DP-2"));
        let mut layout = LayoutState::default();
        layout.bind_output(output_a.clone());
        layout.insert_window(id(1), Default::default());
        layout.ensure_output(output_b.clone());
        layout.bind_output(output_b.clone());
        assert!(layout.focused_window().is_none());
        layout.remove_output(&output_b, Some(&output_a));
        layout.bind_output(output_a.clone());
        assert_eq!(layout.focused_window(), Some(id(1)));
        layout.ensure_output(output_b.clone());
        layout.bind_output(output_b);
        assert!(layout.focused_window().is_none());
    }
}
