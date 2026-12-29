use smithay::{
    utils::{Logical, Point, Rectangle, Size},
    wayland::shell::wlr_layer::{Anchor, ExclusiveZone, LayerSurfaceCachedState},
};

fn reservation(state: &LayerSurfaceCachedState) -> Option<(Anchor, u32)> {
    let ExclusiveZone::Exclusive(zone) = state.exclusive_zone else {
        return None;
    };
    let edge = state.exclusive_edge.unwrap_or_else(|| {
        // Opposite anchors stretch or center the surface, not reserve both edges.
        let mut edge = state.anchor;
        if edge.anchored_horizontally() {
            edge.remove(Anchor::LEFT | Anchor::RIGHT);
        }
        if edge.anchored_vertically() {
            edge.remove(Anchor::TOP | Anchor::BOTTOM);
        }
        edge
    });
    (zone > 0 && edge.bits().is_power_of_two() && state.anchor.contains(edge))
        .then_some((edge, zone))
}

pub(super) fn reserves(state: &LayerSurfaceCachedState) -> bool {
    reservation(state).is_some()
}

fn axis(
    origin: i32,
    span: i32,
    start: Option<i32>,
    end: Option<i32>,
    requested: i32,
    actual: Option<i32>,
) -> (i32, i32) {
    // Allow negative margins, but bound off-screen geometry by the placement
    // area, not by client integers that will later be scaled to physical pixels.
    let span = i64::from(span);
    let lo = i64::from(start.unwrap_or_default());
    let hi = span - i64::from(end.unwrap_or_default());
    let available = (hi - lo).clamp(1, (3 * span).min(i64::from(i32::MAX))) as i32;
    let configure = if requested == 0 {
        available
    } else {
        requested.clamp(1, available)
    };
    let size = i64::from(actual.unwrap_or(configure));
    let offset = match (start, end) {
        (Some(_), None) => lo,
        (None, Some(_)) => hi - size,
        _ => lo + (hi - lo - size) / 2,
    };
    let position = i64::from(origin) + offset.clamp(-span, 2 * span);
    let position = position.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    (position, configure)
}

pub(super) fn place(
    state: &LayerSurfaceCachedState,
    output: Rectangle<i32, Logical>,
    usable: &mut Rectangle<i32, Logical>,
    actual: Option<Size<i32, Logical>>,
) -> (Point<i32, Logical>, Size<i32, Logical>) {
    let area = match state.exclusive_zone {
        ExclusiveZone::DontCare => output,
        _ => *usable,
    };
    let anchor = state.anchor;
    let margin = state.margin;
    let (x, w) = axis(
        area.loc.x,
        area.size.w,
        anchor.contains(Anchor::LEFT).then_some(margin.left),
        anchor.contains(Anchor::RIGHT).then_some(margin.right),
        state.size.w,
        actual.map(|s| s.w),
    );
    let (y, h) = axis(
        area.loc.y,
        area.size.h,
        anchor.contains(Anchor::TOP).then_some(margin.top),
        anchor.contains(Anchor::BOTTOM).then_some(margin.bottom),
        state.size.h,
        actual.map(|s| s.h),
    );

    if actual.is_some()
        && let Some((edge, zone)) = reservation(state)
    {
        let (origin, span, inset) = match edge {
            Anchor::TOP => (&mut usable.loc.y, &mut usable.size.h, margin.top),
            Anchor::BOTTOM => (&mut usable.loc.y, &mut usable.size.h, margin.bottom),
            Anchor::LEFT => (&mut usable.loc.x, &mut usable.size.w, margin.left),
            Anchor::RIGHT => (&mut usable.loc.x, &mut usable.size.w, margin.right),
            _ => unreachable!("reservation has one edge"),
        };
        let amount = (i64::from(zone) + i64::from(inset)).clamp(0, i64::from(*span - 1)) as i32;
        *span -= amount;
        if edge == Anchor::TOP || edge == Anchor::LEFT {
            *origin = origin.saturating_add(amount);
        }
    }
    ((x, y).into(), (w, h).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::wayland::shell::wlr_layer::Margins;

    fn output() -> Rectangle<i32, Logical> {
        Rectangle::new((10, 20).into(), (800, 600).into())
    }

    #[test]
    fn bar_configures_before_mapping_but_only_reserves_when_mapped() {
        let state = LayerSurfaceCachedState {
            anchor: Anchor::TOP | Anchor::LEFT | Anchor::RIGHT,
            size: (0, 30).into(),
            margin: Margins {
                top: 5,
                left: 10,
                right: 30,
                bottom: 500,
            },
            exclusive_zone: ExclusiveZone::Exclusive(30),
            ..Default::default()
        };
        assert!(reserves(&state));
        let mut usable = output();
        let (loc, size) = place(&state, output(), &mut usable, None);
        assert_eq!(loc, (20, 25).into());
        assert_eq!(size, (760, 30).into());
        assert_eq!(usable, output());

        let mapped = place(&state, output(), &mut usable, Some((700, 24).into()));
        assert_eq!(mapped, ((50, 25).into(), size));
        assert_eq!(usable, Rectangle::new((10, 55).into(), (800, 565).into()));
    }

    #[test]
    fn corner_requires_explicit_edge_and_uses_committed_size() {
        let mut state = LayerSurfaceCachedState {
            anchor: Anchor::BOTTOM | Anchor::RIGHT,
            size: (100, 80).into(),
            margin: Margins {
                right: -5,
                bottom: 8,
                ..Default::default()
            },
            exclusive_zone: ExclusiveZone::Exclusive(40),
            ..Default::default()
        };
        let mut usable = output();
        let actual = Some((90, 50).into());
        assert!(!reserves(&state));
        let (loc, size) = place(&state, output(), &mut usable, actual);
        assert_eq!(loc, (725, 562).into());
        assert_eq!(size, state.size);
        assert_eq!(usable, output());

        state.exclusive_edge = Some(Anchor::RIGHT);
        assert!(reserves(&state));
        place(&state, output(), &mut usable, actual);
        assert_eq!(usable, Rectangle::new((10, 20).into(), (765, 600).into()));
    }

    #[test]
    fn neutral_centers_in_remaining_space_but_dont_care_uses_output() {
        let mut state = LayerSurfaceCachedState {
            anchor: Anchor::LEFT | Anchor::RIGHT,
            size: (200, 100).into(),
            margin: Margins {
                top: 200,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut usable = Rectangle::new((50, 60).into(), (760, 560).into());
        let actual = Some(state.size);
        let neutral = place(&state, output(), &mut usable, actual);
        assert_eq!(neutral, ((330, 290).into(), state.size));
        state.exclusive_zone = ExclusiveZone::DontCare;
        let full = place(&state, output(), &mut usable, actual);
        assert_eq!(full, ((310, 270).into(), state.size));
    }

    #[test]
    fn extreme_margins_and_zone_leave_bounded_geometry_and_one_usable_pixel() {
        let state = LayerSurfaceCachedState {
            anchor: Anchor::LEFT | Anchor::TOP | Anchor::BOTTOM,
            size: (i32::MAX, 0).into(),
            margin: Margins {
                left: i32::MAX,
                top: i32::MIN,
                bottom: i32::MIN,
                right: 0,
            },
            exclusive_zone: ExclusiveZone::Exclusive(i32::MAX as u32),
            ..Default::default()
        };
        let mut usable = output();
        let (loc, size) = place(&state, output(), &mut usable, Some((20, i32::MAX).into()));
        assert_eq!(usable, Rectangle::new((809, 20).into(), (1, 600).into()));
        assert_eq!(size.w, 1);
        assert!((1..=1800).contains(&size.h));
        assert!((10..=1610).contains(&loc.x));
        assert!((-580..=20).contains(&loc.y));
    }
}
