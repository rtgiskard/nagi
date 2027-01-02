use super::{FocusDirection, Logical, Rectangle, Resize, ResizeChange, Size, Tile, Width, bounded};

#[derive(Clone, Debug)]
pub(super) struct Floating {
    pub(super) tile: Tile,
    pub(super) rect: Rectangle<f64, Logical>,
    width: Width,
    height: Width,
    initial_size: Size<f64, Logical>,
}

impl Floating {
    pub(super) fn new(
        tile: Tile,
        size: Size<f64, Logical>,
        bounds: Rectangle<f64, Logical>,
    ) -> Self {
        let mut item = Self {
            tile,
            rect: Rectangle::default(),
            width: Width::Fixed(size.w),
            height: Width::Fixed(size.h),
            initial_size: size,
        };
        item.rect.size = item.resolve_size(bounds.size);
        item.rect.loc = (
            bounds.loc.x + ((bounds.size.w - item.rect.size.w) * 0.5).max(0.),
            bounds.loc.y + ((bounds.size.h - item.rect.size.h) * 0.5).max(0.),
        )
            .into();
        item
    }

    fn clamped_position(
        rect: Rectangle<f64, Logical>,
        bounds: Rectangle<f64, Logical>,
    ) -> smithay::utils::Point<f64, Logical> {
        let right = bounds.loc.x + (bounds.size.w - rect.size.w).max(0.);
        let bottom = bounds.loc.y + (bounds.size.h - rect.size.h).max(0.);
        (
            rect.loc.x.clamp(bounds.loc.x, right),
            rect.loc.y.clamp(bounds.loc.y, bottom),
        )
            .into()
    }

    fn clamp_position(&mut self, bounds: Rectangle<f64, Logical>) {
        self.rect.loc = Self::clamped_position(self.rect, bounds);
    }

    fn resolve_size(&self, available: Size<f64, Logical>) -> Size<f64, Logical> {
        let limits = self.tile.limits;
        let resolve = |spec: Width, length: f64, min, max| {
            bounded(spec.pixels(length, 0.).min(length), min, max)
        };
        (
            resolve(self.width, available.w, limits.min.w, limits.max.w),
            resolve(self.height, available.h, limits.min.h, limits.max.h),
        )
            .into()
    }

    pub(super) fn reflow(&mut self, bounds: Rectangle<f64, Logical>) {
        self.rect.size = self.resolve_size(bounds.size);
        self.clamp_position(bounds);
    }

    pub(super) fn apply_drag(
        &mut self,
        rect: Rectangle<f64, Logical>,
        bounds: Rectangle<f64, Logical>,
    ) -> bool {
        let old = self.rect;
        if rect.size.w != old.size.w {
            self.width = Width::Fixed(rect.size.w);
        }
        if rect.size.h != old.size.h {
            self.height = Width::Fixed(rect.size.h);
        }
        self.rect = rect;
        self.clamp_position(bounds);
        self.rect != old
    }

    pub(super) fn move_target(
        &self,
        direction: FocusDirection,
        bounds: Rectangle<f64, Logical>,
    ) -> Option<smithay::utils::Point<f64, Logical>> {
        let mut rect = self.rect;
        match direction {
            FocusDirection::Left => rect.loc.x -= 48.,
            FocusDirection::Right => rect.loc.x += 48.,
            FocusDirection::Up => rect.loc.y -= 48.,
            FocusDirection::Down => rect.loc.y += 48.,
        }
        let target = Self::clamped_position(rect, bounds);
        (target != self.rect.loc).then_some(target)
    }

    pub(super) fn resize(
        &mut self,
        change: Resize,
        bounds: Rectangle<f64, Logical>,
        options: &crate::config::layout::LayoutConfig,
    ) -> bool {
        let (axis, amount, visible, available, initial, presets) = match change {
            Resize::ColumnWidth(change) => (
                &mut self.width,
                change,
                self.rect.size.w,
                bounds.size.w,
                self.initial_size.w,
                &options.preset_column_widths,
            ),
            Resize::WindowHeight(change) => (
                &mut self.height,
                change,
                self.rect.size.h,
                bounds.size.h,
                self.initial_size.h,
                &options.preset_window_heights,
            ),
            Resize::FullWidth(_) => return false,
        };
        let next = match amount {
            ResizeChange::Pixels(px) => Width::fixed(px),
            ResizeChange::Percent(p) => Width::percent(p.into(), 100.),
            ResizeChange::PercentDelta(n) => Width::percent(
                (visible / available.max(1.)).min(1.) * 100. + f64::from(n),
                100.,
            ),
            ResizeChange::Preset(forward) => axis.preset(presets, available, 0., forward),
            ResizeChange::PixelsDelta(n) => {
                if matches!(change, Resize::ColumnWidth(_)) {
                    Width::adjusted_width(visible, n)
                } else {
                    Width::adjusted_height(visible, n)
                }
            }
            ResizeChange::Reset => Width::Fixed(initial),
        };
        if *axis == next {
            return false;
        }
        *axis = next;
        self.reflow(bounds);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::window::WindowId;

    #[test]
    fn pixel_adjustments_start_at_visible_bounds_and_reset_per_axis() {
        let tile = Tile::new(WindowId::from_raw(1), Default::default(), 128);
        let output = Rectangle::from_size((500., 400.).into());
        let mut f = Floating::new(tile, (650., 440.).into(), output);
        let options = Default::default();
        f.resize(
            Resize::ColumnWidth(ResizeChange::PixelsDelta(-30)),
            output,
            &options,
        );
        f.resize(
            Resize::WindowHeight(ResizeChange::PixelsDelta(-50)),
            output,
            &options,
        );
        assert_eq!(f.rect.size, (470., 350.).into());
        f.resize(Resize::ColumnWidth(ResizeChange::Reset), output, &options);
        f.reflow(Rectangle::from_size((900., 700.).into()));
        assert_eq!(f.rect.size, (650., 350.).into());
    }

    #[test]
    fn floating_presets_use_the_whole_work_area_on_each_axis() {
        let tile = Tile::new(WindowId::from_raw(1), Default::default(), 128);
        let output = Rectangle::from_size((1000., 800.).into());
        let mut f = Floating::new(tile, (650., 440.).into(), output);
        let options = crate::config::layout::LayoutConfig {
            preset_column_widths: vec![Width::Proportion(0.7)].into(),
            preset_window_heights: vec![Width::Fixed(280.)].into(),
            ..Default::default()
        };
        assert!(f.resize(
            Resize::ColumnWidth(ResizeChange::Preset(true)),
            output,
            &options
        ));
        assert!(f.resize(
            Resize::WindowHeight(ResizeChange::Preset(false)),
            output,
            &options
        ));
        assert_eq!(f.rect.size, (700., 280.).into());
        assert!(!f.resize(
            Resize::ColumnWidth(ResizeChange::Preset(false)),
            output,
            &options
        ));
    }
    #[test]
    fn smaller_outputs_and_temporary_limits_do_not_destroy_size_intent() {
        let tile = Tile::new(WindowId::from_raw(1), Default::default(), 128);
        let output = Rectangle::from_size((1000., 800.).into());
        let mut f = Floating::new(tile, (650., 440.).into(), output);
        let options = Default::default();
        f.resize(
            Resize::WindowHeight(ResizeChange::Percent(50)),
            output,
            &options,
        );
        f.reflow(Rectangle::from_size((500., 500.).into()));
        assert_eq!(f.rect.size, (500., 250.).into());
        assert_eq!(f.rect.loc.x, 0.);
        f.tile.limits.min = (1100, 0).into();
        f.reflow(output);
        assert_eq!(f.rect.size, (1100., 400.).into());
        assert!(f.move_target(FocusDirection::Right, output).is_none());
        f.tile.limits = Default::default();
        f.reflow(output);
        assert_eq!(f.rect.size, (650., 400.).into());
        f.rect.loc = f.move_target(FocusDirection::Right, output).unwrap();
        assert_eq!(f.rect.loc.x, 48.);
        f.resize(Resize::WindowHeight(ResizeChange::Reset), output, &options);
        assert_eq!(f.rect.size.h, 440.);
        let fractional = Rectangle::from_size((2690. / 1.5, 800.).into());
        f.rect.size.w = fractional.size.w * 0.35;
        f.rect.loc.x = fractional.size.w - f.rect.size.w;
        assert!(f.move_target(FocusDirection::Right, fractional).is_none());
    }
}
