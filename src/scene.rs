mod surfaces;
pub(crate) use surfaces::SurfaceMapping;

use crate::{
    layout::LayoutState,
    window::{WindowId, WindowRegistry},
};
use smithay::{
    desktop::Window,
    output::Output,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Physical, Point, Rectangle},
};

use std::time::Duration;

#[derive(Clone, PartialEq)]
pub(crate) struct Hit {
    pub window: WindowId,
    pub surface: WlSurface,
    pub mapping: SurfaceMapping,
    pub event_offset: Point<f64, Logical>,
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
    geometry_epoch: u64,
}

pub(crate) struct Placement<'a> {
    id: WindowId,
    pub window: &'a Window,
    pub origin: Point<i32, Physical>,
}

impl Placement<'_> {
    fn bounds(&self, scale: f64) -> Rectangle<i32, Physical> {
        let mut bounds = self.window.bbox_with_popups().to_physical_precise_up(scale);
        bounds.loc += self.origin;
        // A popup has its own rounded origin before child offsets are applied.
        if scale.fract() != 0. {
            bounds.loc -= Point::from((1, 1));
            bounds.size.w += 2;
            bounds.size.h += 2;
        }
        bounds
    }

    fn hit(&self, position: Point<f64, Logical>, scale: f64) -> Option<Hit> {
        let point = position.to_physical(scale);
        if !self.bounds(scale).to_f64().contains(point) {
            return None;
        }
        surfaces::find(
            self.window,
            self.origin,
            scale,
            |surface, states, area, dst| {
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
            },
        )
    }
}

impl Scene {
    pub fn geometry_epoch(&self) -> u64 {
        self.geometry_epoch
    }

    pub fn invalidate_layout(&mut self) {
        self.geometry_epoch = self.geometry_epoch.wrapping_add(1);
        self.overlap_dirty = true;
    }

    pub fn period(&self) -> Duration {
        self.period
    }

    pub fn set_output(&mut self, output: &Output) {
        self.scale = output.current_scale().fractional_scale();
        let mode = output.current_mode().expect("configured output");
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

    pub fn physical_size(&self) -> Option<smithay::utils::Size<i32, Physical>> {
        Some(self.bounds?.size)
    }

    pub fn windows(&self) -> impl Iterator<Item = &Window> {
        self.layout.ids().map(|id| self.windows.get(id))
    }

    fn project(&self, id: WindowId, anchor: Point<f64, Logical>) -> Placement<'_> {
        let window = self.windows.get(id);
        let root =
            anchor - Point::from((self.layout.view_x(), 0.0)) - window.geometry().loc.to_f64();
        Placement {
            id,
            window,
            origin: root.to_physical_precise_round(self.scale),
        }
    }

    // Front to back, with the focused window above its peers.
    fn projected(&self) -> impl Iterator<Item = Placement<'_>> {
        self.layout
            .placements()
            .map(|(id, rect)| self.project(id, rect.loc))
    }

    pub fn visible(&self) -> impl Iterator<Item = Placement<'_>> {
        self.projected().filter(|item| {
            self.bounds
                .is_some_and(|bounds| bounds.overlaps(item.bounds(self.scale)))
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
        self.projected()
            .find_map(|item| item.hit(position, self.scale))
    }

    // Implicit grabs keep their recipient even outside the visible strip.
    pub fn surface_mapping(&self, surface: &WlSurface) -> Option<SurfaceMapping> {
        self.output.as_ref()?;
        let id = self.windows.owner(surface)?;
        let item = self.project(id, self.layout.geometry(id)?.loc);
        surfaces::find(item.window, item.origin, self.scale, |s, _, area, dst| {
            (s == surface).then(|| SurfaceMapping::new(area, dst, self.scale))
        })
    }

    pub fn sync_outputs(&mut self) {
        if !std::mem::take(&mut self.overlap_dirty) {
            return;
        }
        let (Some(output), Some(bounds)) = (&self.output, self.bounds) else {
            return;
        };
        for item in self.projected() {
            surfaces::sync(item.window, item.origin, self.scale, bounds, output);
        }
        output.cleanup();
    }

    pub fn leave(&self, id: WindowId) {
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
        self.output = None;
        self.bounds = None;
        self.invalidate_layout();
    }
}
