use super::{Scene, surfaces};
use smithay::{
    desktop::utils::with_surfaces_surface_tree,
    output::Output,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Physical, Point, Rectangle},
};

// These trees are displayed but never participate in window placement or hits.
pub(crate) struct Overlay {
    pub surface: WlSurface,
    position: Point<f64, Logical>,
    offset: Point<i32, Logical>,
    pub(super) dirty: bool,
}

impl Overlay {
    fn new(surface: WlSurface, position: Point<f64, Logical>) -> Self {
        Self {
            surface,
            position,
            offset: Point::default(),
            dirty: true,
        }
    }

    pub fn origin(&self, scale: f64) -> Point<i32, Physical> {
        (self.position + self.offset.to_f64()).to_physical_precise_round(scale)
    }

    fn move_to(&mut self, position: Point<f64, Logical>, scale: f64) -> bool {
        if self.position == position {
            return false;
        }
        let before = self.origin(scale);
        self.position = position;
        let changed = self.origin(scale) != before;
        self.dirty |= changed;
        changed
    }

    pub(super) fn leave(&self, output: &Output) {
        with_surfaces_surface_tree(&self.surface, |s, _| output.leave(s));
    }

    pub(super) fn sync(&mut self, output: &Output, bounds: Rectangle<i32, Physical>, scale: f64) {
        if std::mem::take(&mut self.dirty) {
            surfaces::sync_tree(&self.surface, self.origin(scale), scale, bounds, output);
        }
    }
}

impl Scene {
    pub fn drag_icon(&self) -> Option<&Overlay> {
        self.icon.as_ref()
    }

    pub(crate) fn cursor_surface(&self) -> Option<&WlSurface> {
        self.cursor.as_ref().map(|o| &o.surface)
    }

    pub fn overlay_surfaces(&self) -> impl Iterator<Item = &WlSurface> {
        self.cursor_surface()
            .into_iter()
            .chain(self.icon.iter().map(|o| &o.surface))
    }

    pub(super) fn overlays_mut(&mut self) -> impl Iterator<Item = &mut Overlay> {
        self.cursor.iter_mut().chain(&mut self.icon)
    }

    pub fn set_cursor_tree(&mut self, cursor: Option<(&WlSurface, Point<f64, Logical>)>) {
        let scale = self.scale();
        let output = self.outputs.active().map(|s| &s.output);
        if let Some(old) = &mut self.cursor {
            if let Some((root, position)) = cursor
                && &old.surface == root
            {
                old.move_to(position, scale);
                return;
            }
            if let Some(output) = output {
                old.leave(output);
            }
        }
        self.cursor = cursor.map(|(surface, position)| Overlay::new(surface.clone(), position));
    }

    pub fn start_icon(&mut self, surface: WlSurface, position: Point<f64, Logical>) {
        self.icon = Some(Overlay::new(surface, position));
    }

    pub fn move_icon(&mut self, position: Point<f64, Logical>) -> bool {
        let scale = self.scale();
        self.icon
            .as_mut()
            .is_some_and(|o| o.move_to(position, scale))
    }

    pub fn end_icon(&mut self) -> bool {
        let Some(icon) = self.icon.take() else {
            return false;
        };
        if let Some(output) = self.output() {
            icon.leave(output);
        }
        true
    }

    pub fn overlay_changed(
        &mut self,
        root: &WlSurface,
        delta: Option<Point<i32, Logical>>,
    ) -> bool {
        let Some(overlay) = self.overlays_mut().find(|o| &o.surface == root) else {
            return false;
        };
        if let Some(delta) = delta {
            overlay.offset.x = overlay.offset.x.saturating_add(delta.x);
            overlay.offset.y = overlay.offset.y.saturating_add(delta.y);
        }
        overlay.dirty = true;
        true
    }
}
