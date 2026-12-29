use super::{FocusDirection, Logical, Rectangle, Resize, Size, Tile, Width, bounded};

#[derive(Clone, Debug)]
pub(super) struct Floating {
    pub(super) tile: Tile,
    pub(super) rect: Rectangle<f64, Logical>,
    width: Width,
    height: Width,
    initial_size: Size<f64, Logical>,
}

impl Floating {
    pub(super) fn new(tile: Tile, size: Size<f64, Logical>, viewport: Size<f64, Logical>) -> Self {
        let mut item = Self {
            tile,
            rect: Rectangle::default(),
            width: Width::Fixed(size.w),
            height: Width::Fixed(size.h),
            initial_size: size,
        };
        item.reflow(viewport);
        item.rect.loc = (
            ((viewport.w - item.rect.size.w) * 0.5).max(0.),
            ((viewport.h - item.rect.size.h) * 0.5).max(0.),
        )
            .into();
        item
    }

    fn clamp_position(&mut self, viewport: Size<f64, Logical>) {
        let rect = &mut self.rect;
        rect.loc.x = rect.loc.x.clamp(0., (viewport.w - rect.size.w).max(0.));
        rect.loc.y = rect.loc.y.clamp(0., (viewport.h - rect.size.h).max(0.));
    }

    pub(super) fn reflow(&mut self, viewport: Size<f64, Logical>) {
        let limits = self.tile.limits;
        let resolve = |spec: Width, length: f64, min, max| {
            bounded(spec.pixels(length, 0.).min(length), min, max)
        };
        self.rect.size = (
            resolve(self.width, viewport.w, limits.min.w, limits.max.w),
            resolve(self.height, viewport.h, limits.min.h, limits.max.h),
        )
            .into();
        self.clamp_position(viewport);
    }

    pub(super) fn apply_drag(
        &mut self,
        rect: Rectangle<f64, Logical>,
        viewport: Size<f64, Logical>,
    ) -> bool {
        let old = self.rect;
        if rect.size.w != old.size.w {
            self.width = Width::Fixed(rect.size.w);
        }
        if rect.size.h != old.size.h {
            self.height = Width::Fixed(rect.size.h);
        }
        self.rect = rect;
        self.clamp_position(viewport);
        self.rect != old
    }

    pub(super) fn move_by(
        &mut self,
        direction: FocusDirection,
        viewport: Size<f64, Logical>,
    ) -> bool {
        let old = self.rect.loc;
        match direction {
            FocusDirection::Left => self.rect.loc.x -= 48.,
            FocusDirection::Right => self.rect.loc.x += 48.,
            FocusDirection::Up => self.rect.loc.y -= 48.,
            FocusDirection::Down => self.rect.loc.y += 48.,
        }
        self.clamp_position(viewport);
        self.rect.loc != old
    }

    pub(super) fn resize(&mut self, change: Resize, viewport: Size<f64, Logical>) -> bool {
        let old = (self.width, self.height);
        let delta = |size: f64, length: f64, n: i32| {
            Width::percent((size / length.max(1.)).min(1.) * 100. + f64::from(n), 100.)
        };
        match change {
            Resize::SetWidth(px) => self.width = Width::fixed(px),
            Resize::SetHeight(px) => self.height = Width::fixed(px),
            Resize::WidthPercent(p) => self.width = Width::percent(p.into(), 100.),
            Resize::HeightPercent(p) => self.height = Width::percent(p.into(), 100.),
            Resize::WidthDelta(n) => self.width = delta(self.rect.size.w, viewport.w, n),
            Resize::HeightDelta(n) => self.height = delta(self.rect.size.h, viewport.h, n),
            Resize::PresetWidth(forward) => self.width = self.width.preset(viewport.w, 0., forward),
            Resize::PresetHeight(forward) => {
                self.height = self.height.preset(viewport.h, 0., forward)
            }
            Resize::WidthPixels(n) => self.width = Width::adjusted(self.rect.size.w, n),
            Resize::HeightPixels(n) => self.height = Width::adjusted(self.rect.size.h, n),
            Resize::ResetWidth => self.width = Width::Fixed(self.initial_size.w),
            Resize::ResetHeight => self.height = Width::Fixed(self.initial_size.h),
            Resize::FullWidth(_) => return false,
        }
        if old == (self.width, self.height) {
            return false;
        }
        self.reflow(viewport);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::window::WindowId;

    #[test]
    fn pixel_adjustments_start_at_visible_bounds_and_reset_per_axis() {
        let tile = Tile::new(WindowId::from_raw(1), Default::default());
        let output = (500., 400.).into();
        let mut f = Floating::new(tile, (650., 440.).into(), output);
        f.resize(Resize::WidthPixels(-30), output);
        f.resize(Resize::HeightPixels(-50), output);
        assert_eq!(f.rect.size, (470., 350.).into());
        f.resize(Resize::ResetWidth, output);
        f.reflow((900., 700.).into());
        assert_eq!(f.rect.size, (650., 350.).into());
    }
    #[test]
    fn smaller_outputs_and_temporary_limits_do_not_destroy_size_intent() {
        let tile = Tile::new(WindowId::from_raw(1), Default::default());
        let output = (1000., 800.).into();
        let mut f = Floating::new(tile, (650., 440.).into(), output);
        f.resize(Resize::HeightPercent(50), output);
        f.reflow((500., 500.).into());
        assert_eq!(f.rect.size, (500., 250.).into());
        assert_eq!(f.rect.loc.x, 0.);
        f.tile.limits.min = (1100, 0).into();
        f.reflow(output);
        assert_eq!(f.rect.size, (1100., 400.).into());
        assert!(!f.move_by(FocusDirection::Right, output));
        f.tile.limits = Default::default();
        f.reflow(output);
        assert_eq!(f.rect.size, (650., 400.).into());
        assert!(f.move_by(FocusDirection::Right, output));
        assert_eq!(f.rect.loc.x, 48.);
        f.resize(Resize::ResetHeight, output);
        assert_eq!(f.rect.size.h, 440.);
    }
}
