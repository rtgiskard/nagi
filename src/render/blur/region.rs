use std::hash::{DefaultHasher, Hash, Hasher};

use smithay::{
    backend::renderer::utils::CommitCounter,
    utils::{Logical, Physical, Point, Rectangle, Size},
    wayland::compositor::{RectangleKind, RegionAttributes},
};

use super::{Area, BackgroundEffect};

// The usual rectangular panel needs no heap allocation. More complex masks
// remain disjoint so overlapping wl_region.add operations never blend twice.
#[derive(Clone)]
pub(super) enum Mask {
    Rect(Area),
    Parts(Vec<Area>),
}

impl Mask {
    pub(super) fn new(
        region: &RegionAttributes,
        size: Size<i32, Logical>,
        surface: Area,
        output: Area,
    ) -> Option<Self> {
        // Cap both input and intermediate complexity: a small sequence of
        // intersecting stripes can otherwise produce quadratically many parts.
        const LIMIT: usize = 512;
        if region.rects.len() > LIMIT {
            return None;
        }
        let visible = surface.intersection(output)?;
        let ratio = surface.size.to_f64() / size.to_f64().to_physical(1.);
        let pixel =
            |p: Point<i32, Logical>| surface.loc + p.to_physical_precise_round::<f64, i32>(ratio);
        let project = |rect: Rectangle<i32, Logical>| {
            if rect.size.w <= 0 || rect.size.h <= 0 {
                return None;
            }
            let local = rect.intersection(Rectangle::from_size(size))?;
            let rect = Area::from_extremities(pixel(local.loc), pixel(local.loc + local.size));
            rect.intersection(visible).filter(|r| !r.is_empty())
        };
        if let [(RectangleKind::Add, rect)] = region.rects.as_slice() {
            return project(*rect).map(Self::Rect);
        }
        let mut parts = Vec::new();
        for &(kind, rect) in &region.rects {
            let Some(rect) = project(rect) else { continue };
            parts = Area::subtract_rects_many_in_place(parts, [rect]);
            if matches!(kind, RectangleKind::Add) {
                parts.push(rect);
            }
            if parts.len() > LIMIT {
                return None;
            }
        }
        (!parts.is_empty()).then_some(Self::Parts(parts))
    }

    pub(super) fn rects(&self) -> &[Area] {
        match self {
            Self::Rect(rect) => std::slice::from_ref(rect),
            Self::Parts(parts) => parts,
        }
    }

    pub(super) fn bounds(&self) -> Area {
        self.rects().iter().copied().reduce(Area::merge).unwrap()
    }

    // A commit that changes only the region need not have any buffer damage.
    pub(super) fn commit(
        &self,
        scale: f64,
        policy: BackgroundEffect,
        clip: Option<&super::Shape>,
    ) -> CommitCounter {
        let mut key = DefaultHasher::new();
        if let Some(clip) = clip {
            clip.hash(&mut key);
        }
        scale.to_bits().hash(&mut key);
        policy.xray.hash(&mut key);
        policy.saturation.to_bits().hash(&mut key);
        policy.noise.to_bits().hash(&mut key);
        for r in self.rects() {
            [r.loc.x, r.loc.y, r.size.w, r.size.h].hash(&mut key);
        }
        (key.finish() as usize).into()
    }

    pub(super) fn clip<'a>(
        &'a self,
        origin: Point<i32, Physical>,
        damage: &'a [Area],
    ) -> impl Iterator<Item = Area> + 'a {
        self.rects().iter().copied().flat_map(move |mut rect| {
            rect.loc -= origin;
            damage.iter().filter_map(move |d| rect.intersection(*d))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use RectangleKind::{Add, Subtract};

    #[test]
    fn fractional_region_obeys_add_order_and_clips_to_visible_subsurface() {
        let mut region = RegionAttributes::default();
        let mut add = |kind, x, width| {
            region
                .rects
                .push((kind, Rectangle::new((x, -1).into(), (width, 8).into())));
        };
        add(Add, -3, 9);
        add(Add, 4, 10);
        add(Subtract, 3, 4);
        add(Add, 5, 1);
        let surface = Area::new((-1, 2).into(), (15, 6).into());
        let screen = Area::from_size((12, 10).into());
        let mask = Mask::new(&region, (10, 4).into(), surface, screen).unwrap();
        let damage = [Area::new((2, 0).into(), (10, 7).into())];
        let visible = mask.clip((0, 1).into(), &damage).collect::<Vec<_>>();
        for x in -2..16 {
            for y in 0..9 {
                let count = visible.iter().filter(|r| r.contains((x, y))).count();
                // At 1.5x, logical [5,6) maps to [7,8), not two pixels.
                let expected = matches!(x, 2..=3 | 7 | 10..=11) && (1..7).contains(&y);
                assert_eq!(count, usize::from(expected), "pixel {x},{y}");
            }
        }
    }

    #[test]
    fn subtraction_can_remove_the_entire_visible_region() {
        let mut region = RegionAttributes::default();
        region
            .rects
            .push((Add, Rectangle::from_size((12, 3).into())));
        region
            .rects
            .push((Subtract, Rectangle::from_size((4, 3).into())));
        let surface = Area::from_size((12, 3).into());
        let output = Area::from_size((4, 3).into());
        assert!(Mask::new(&region, (12, 3).into(), surface, output).is_none());
    }
}
