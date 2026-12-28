mod surfaces;
pub(crate) use surfaces::SurfaceMapping;

use crate::{
    layout::LayoutState,
    window::{WindowGeometry, WindowId, WindowRegistry},
};
use smithay::{
    desktop::Window,
    output::Output,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Physical, Point, Rectangle},
};

use std::time::{Duration, Instant};

#[derive(Clone, PartialEq)]
pub(crate) struct Hit {
    pub window: WindowId,
    pub surface: WlSurface,
    pub mapping: SurfaceMapping,
    pub event_offset: Point<f64, Logical>,
}

// Store displacement from the layout target, not an absolute workspace
// position. Removing a preceding column then shifts both anchors together.
struct Scroll {
    start: Instant,
    from: f64,
    offset: f64,
}

impl Scroll {
    const DURATION: Duration = Duration::from_millis(160);

    fn sample(&mut self, at: Instant) -> bool {
        let t = at
            .saturating_duration_since(self.start)
            .div_duration_f64(Self::DURATION)
            .min(1.0);
        self.offset = self.from * (1.0 - t).powi(3);
        t < 1.0
    }
}

#[derive(Default)]
pub(crate) struct Scene {
    pub layout: LayoutState,
    pub windows: WindowRegistry,
    output: Option<Output>,
    bounds: Option<Rectangle<i32, Physical>>,
    scale: f64,
    period: Duration,
    overlap_dirty: bool,
    local_changes: bool,
    projection_dirty: bool,
    geometry_epoch: u64,
    // Last composition, front to back. Store only IDs and coordinates, never
    // client buffers. Both vectors are bounded by the peak number in view.
    visible: Vec<Projection>,
    departed: Vec<WindowId>,
    scroll: Option<Scroll>,
}

pub(crate) struct Placement<'a> {
    pub window: &'a Window,
    pub origin: Point<i32, Physical>,
}

struct Projection {
    id: WindowId,
    origin: Point<i32, Physical>,
    bounds: Rectangle<i32, Physical>,
}

impl Projection {
    fn hit(&self, window: &Window, position: Point<f64, Logical>, scale: f64) -> Option<Hit> {
        let point = position.to_physical(scale);
        if !self.bounds.to_f64().contains(point) {
            return None;
        }
        surfaces::find(window, self.origin, scale, |surface, states, area, dst| {
            if !area.to_f64().contains(point) {
                return None;
            }
            let mapping = SurfaceMapping::new(area, dst, scale);
            let local = mapping.local(position);
            surfaces::accepts(states, local).then(|| Hit {
                window: self.id,
                surface: surface.clone(),
                mapping,
                event_offset: position - local,
            })
        })
    }
}

impl WindowGeometry {
    fn root(&self, anchor: Point<f64, Logical>, view: f64) -> Point<f64, Logical> {
        anchor - Point::from((view, 0.0)) - self.visual.loc.to_f64()
    }

    fn project(
        &self,
        id: WindowId,
        anchor: Point<f64, Logical>,
        view: f64,
        scale: f64,
        horizontal: (f64, f64),
    ) -> Option<Projection> {
        let (min, max) = horizontal;
        let root = self.root(anchor, view);
        let slack = 1.5 / scale;
        let left = root.x + f64::from(self.bounds.loc.x);
        if left + f64::from(self.bounds.size.w) + slack < min || left - slack > max {
            return None;
        }
        let origin = root.to_physical_precise_round(scale);
        let mut bounds = self.bounds.to_physical_precise_up(scale);
        bounds.loc += origin;
        // A popup has its own rounded origin before child offsets are applied.
        if scale.fract() != 0. {
            bounds.loc -= Point::from((1, 1));
            bounds.size.w += 2;
            bounds.size.h += 2;
        }
        Some(Projection { id, origin, bounds })
    }
}

impl Scene {
    pub fn view_x(&self) -> f64 {
        self.layout.view_x() + self.scroll.as_ref().map_or(0.0, |scroll| scroll.offset)
    }

    pub fn scroll_from(&mut self, view: f64) {
        let offset = view - self.layout.view_x();
        self.scroll = (offset != 0.0 && self.output.is_some()).then(|| Scroll {
            start: Instant::now(),
            from: offset,
            offset,
        });
    }

    pub fn snap_to_target(&mut self) {
        self.scroll = None;
    }

    pub fn scrolling(&self) -> bool {
        self.scroll.is_some()
    }

    pub fn advance(&mut self) -> bool {
        let Some(scroll) = &mut self.scroll else {
            return false;
        };
        if !scroll.sample(Instant::now() + self.period) {
            self.scroll = None;
        }
        self.invalidate_layout();
        true
    }

    pub fn geometry_epoch(&self) -> u64 {
        self.geometry_epoch
    }

    pub fn invalidate_layout(&mut self) {
        self.geometry_epoch = self.geometry_epoch.wrapping_add(1);
        self.overlap_dirty = true;
        self.projection_dirty = true;
    }

    pub fn invalidate_window(&mut self, old: Option<WindowGeometry>, new: Option<WindowGeometry>) {
        self.geometry_epoch = self.geometry_epoch.wrapping_add(1);
        self.local_changes = true;
        // Internal movement affects grabs and output membership even if the
        // cached root projection is still valid.
        self.projection_dirty |= old != new;
    }

    pub fn period(&self) -> Duration {
        self.period
    }

    pub fn set_output(&mut self, output: &Output) {
        self.scale = output.current_scale().fractional_scale();
        let mode = output.current_mode().expect("configured output");
        self.scroll = None;
        self.period = if mode.refresh > 0 {
            Duration::from_secs_f64(1000. / f64::from(mode.refresh))
        } else {
            Duration::from_micros(16_667)
        };
        let size = output.current_transform().transform_size(mode.size);
        self.bounds = Some(Rectangle::from_size(size));
        self.output = Some(output.clone());
        self.layout
            .set_viewport(size.to_f64().to_logical(self.scale));
    }

    pub fn scale(&self) -> f64 {
        self.scale
    }

    pub fn bounds(&self) -> Option<Rectangle<i32, Logical>> {
        Some(Rectangle::from_size(
            self.bounds?
                .size
                .to_f64()
                .to_logical(self.scale)
                .to_i32_ceil(),
        ))
    }

    pub fn output(&self) -> Option<&Output> {
        self.output.as_ref()
    }

    pub fn physical_size(&self) -> Option<smithay::utils::Size<i32, Physical>> {
        Some(self.bounds?.size)
    }

    pub fn visible_ids(&self) -> impl Iterator<Item = WindowId> {
        self.visible.iter().map(|p| p.id)
    }

    pub fn windows(&self) -> impl Iterator<Item = &Window> {
        self.layout.ids().map(|id| self.windows.get(id))
    }

    pub fn feedback_windows(&self, include_departed: bool) -> impl Iterator<Item = &Window> {
        let departed = if include_departed {
            self.departed.as_slice()
        } else {
            &[]
        };
        self.visible_ids()
            .chain(departed.iter().copied())
            .map(|id| self.windows.get(id))
    }

    // An implicit grab keeps its original recipient even after it scrolls
    // out of view. Only fall back to layout when no current projection exists.
    pub fn surface_mapping(&self, surface: &WlSurface) -> Option<SurfaceMapping> {
        self.output.as_ref()?;
        let id = self.windows.owner(surface)?;
        let cached = (!self.projection_dirty)
            .then(|| self.visible.iter().find(|p| p.id == id))
            .flatten();
        let origin = match cached {
            Some(p) => p.origin,
            None => {
                let anchor = self.layout.geometry(id)?.loc;
                self.windows
                    .projected_window(id)
                    .geometry
                    .root(anchor, self.view_x())
                    .to_physical_precise_round(self.scale)
            }
        };
        surfaces::find(
            self.windows.get(id),
            origin,
            self.scale,
            |s, _, area, dst| (s == surface).then(|| SurfaceMapping::new(area, dst, self.scale)),
        )
    }

    pub fn render_candidates(&mut self) -> impl Iterator<Item = Placement<'_>> {
        self.departed.clear();
        if std::mem::take(&mut self.projection_dirty) {
            for item in self.visible.drain(..) {
                self.windows.rendered(item.id).set(false);
                self.departed.push(item.id);
            }
            let view = self.view_x();
            let bounds = self.bounds.expect("configured output");
            let width = f64::from(bounds.size.w) / self.scale;
            for (id, rect) in self.layout.placements() {
                let entry = self.windows.projected_window(id);
                let candidate = entry
                    .geometry
                    .project(id, rect.loc, view, self.scale, (0.0, width))
                    .filter(|item| bounds.overlaps(item.bounds));
                if let Some(item) = candidate {
                    entry.rendered.set(true);
                    self.visible.push(item);
                }
            }
            self.departed.retain(|&id| !self.windows.rendered(id).get());
        }
        self.visible.iter().map(|item| Placement {
            window: self.windows.get(item.id),
            origin: item.origin,
        })
    }

    pub fn hit(&self, position: Point<f64, Logical>) -> Option<Hit> {
        if !self
            .bounds?
            .to_f64()
            .contains(position.to_physical(self.scale))
        {
            return None;
        }
        if !self.projection_dirty {
            return self
                .visible
                .iter()
                .find_map(|item| item.hit(self.windows.get(item.id), position, self.scale));
        }
        // Input can precede the next render. Query the new positions lazily
        // without changing the previous frame's callback eligibility.
        let view = self.view_x();
        self.layout.placements().find_map(|(id, rect)| {
            let entry = self.windows.projected_window(id);
            entry
                .geometry
                .project(id, rect.loc, view, self.scale, (position.x, position.x))?
                .hit(entry.window, position, self.scale)
        })
    }

    pub fn sync_outputs(&mut self) {
        let all = std::mem::take(&mut self.overlap_dirty);
        let local_changes = std::mem::take(&mut self.local_changes);
        if !all && !local_changes {
            return;
        }
        let (Some(output), Some(bounds)) = (&self.output, self.bounds) else {
            return;
        };
        let view = self.view_x();
        for (id, rect) in self.layout.placements() {
            if !self.windows.take_overlap(id) && !all {
                continue;
            }
            let entry = self.windows.projected_window(id);
            let root = entry.geometry.root(rect.loc, view);
            surfaces::sync(
                entry.window,
                root.to_physical_precise_round(self.scale),
                self.scale,
                bounds,
                output,
            );
        }
        if all {
            output.cleanup();
        }
    }

    pub fn leave(&mut self, id: WindowId) {
        self.visible.retain(|item| item.id != id);
        self.departed.retain(|departed| *departed != id);
        if let Some(output) = &self.output {
            self.windows
                .get(id)
                .with_surfaces(|surface, _| output.leave(surface));
        }
    }

    pub fn remove_output(&mut self, output: &Output) {
        for window in self.windows() {
            window.with_surfaces(|surface, _| output.leave(surface));
        }
        output.cleanup();
        for item in &self.visible {
            self.windows.rendered(item.id).set(false);
        }
        self.visible.clear();
        self.departed.clear();
        self.output = None;
        self.scroll = None;
        self.bounds = None;
        self.invalidate_layout();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_scroll_starts_at_last_sample_and_lands_exactly() {
        let start = Instant::now();
        let mut scroll = Scroll {
            start,
            from: -160.0,
            offset: -160.0,
        };
        assert!(scroll.sample(start + Scroll::DURATION / 2));
        let current = 160.0 + scroll.offset;
        assert!(current > 0.0 && current < 160.0);
        let mut reverse = Scroll {
            start,
            from: current,
            offset: current,
        };
        assert!(reverse.sample(start));
        assert_eq!(reverse.offset, current);
        assert!(!reverse.sample(start + Scroll::DURATION));
        assert_eq!(reverse.offset, 0.0);
    }
}
