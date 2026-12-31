//! Use the same edges as Smithay's WaylandSurfaceRenderElement: popups
//! start new pixel-aligned trees, subsurface offsets accumulate unrounded.
use smithay::{
    backend::renderer::utils::RendererSurfaceStateUserData,
    desktop::Window,
    output::Output,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Physical, Point, Rectangle, Size},
    wayland::compositor::{
        SurfaceAttributes, SurfaceData, TraversalAction, with_surface_tree_downward,
    },
};
use std::cell::Cell;

type Pixel = Point<i32, Physical>;
type Area = Rectangle<i32, Physical>;

pub(crate) fn trees<T>(
    window: &Window,
    origin: Pixel,
    scale: f64,
    mut visit: impl FnMut(&WlSurface, Pixel) -> Option<T>,
) -> Option<T> {
    let root = window.toplevel()?.wl_surface();
    for (popup, offset) in crate::window::popups(window) {
        let offset: Pixel = offset.to_physical_precise_round(scale);
        if let Some(found) = visit(popup.wl_surface(), origin + offset) {
            return Some(found);
        }
    }
    visit(root, origin)
}

fn rect(
    states: &SurfaceData,
    parent: Point<f64, Physical>,
    scale: f64,
) -> Option<Rectangle<f64, Physical>> {
    let view = states
        .data_map
        .get::<RendererSurfaceStateUserData>()?
        .lock()
        .unwrap()
        .view()?;
    Some(Rectangle::new(
        parent + view.offset.to_f64().to_physical(scale),
        view.dst.to_f64().to_physical(scale),
    ))
}

fn pixels(rect: Rectangle<f64, Physical>) -> Area {
    let start = rect.loc.to_i32_round();
    let end = (rect.loc + rect.size.to_point()).to_i32_round();
    Rectangle::new(start, (end - start).to_size())
}

pub(super) fn sync(window: &Window, origin: Pixel, scale: f64, bounds: Area, output: &Output) {
    trees(window, origin, scale, |root, origin| {
        sync_tree(root, origin, scale, bounds, output);
        None::<()>
    });
}

pub(super) fn sync_tree(
    root: &WlSurface,
    origin: Pixel,
    scale: f64,
    bounds: Area,
    output: &Output,
) {
    sync_projected_tree(root, origin, scale, bounds, output, scale);
}

// Overview scales the preview, not the preferred client buffer density.
pub(super) fn sync_projected_tree(
    root: &WlSurface,
    origin: Pixel,
    scale: f64,
    bounds: Area,
    output: &Output,
    output_scale: f64,
) {
    with_surface_tree_downward(
        root,
        Some(origin.to_f64()),
        |surface, states, parent| {
            let area = parent.and_then(|loc| rect(states, loc, scale));
            if area
                .map(pixels)
                .is_some_and(|r| !r.is_empty() && bounds.overlaps(r))
            {
                if let Some(fractional) =
                    states
                        .data_map
                        .get::<smithay::wayland::fractional_scale::FractionalScaleStateUserData>()
                {
                    fractional.borrow_mut().set_preferred_scale(output_scale);
                }
                output.enter(surface);
            } else {
                output.leave(surface);
            }
            // Even hidden descendants must leave when a parent unmaps.
            TraversalAction::DoChildren(area.map(|r| r.loc))
        },
        |_, _, _| (),
        |_, _, _| true,
    );
}

// Smithay takes a translation for each event. Derive it from the same
// inverse projection as input regions, including rounded fractional edges.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct SurfaceMapping {
    origin: Point<f64, Logical>,
    ratio: Size<f64, Logical>,
}

impl SurfaceMapping {
    pub(crate) fn identity() -> Self {
        Self {
            origin: Point::default(),
            ratio: (1., 1.).into(),
        }
    }

    pub(super) fn new(area: Area, dst: Size<f64, Physical>, scale: f64) -> Self {
        Self {
            origin: area.loc.to_f64().to_logical(scale),
            ratio: (
                dst.w / f64::from(area.size.w),
                dst.h / f64::from(area.size.h),
            )
                .into(),
        }
    }

    pub(crate) fn global(self, point: Point<f64, Logical>) -> Point<f64, Logical> {
        self.origin + Point::from((point.x / self.ratio.w, point.y / self.ratio.h))
    }

    pub(crate) fn local(self, position: Point<f64, Logical>) -> Point<f64, Logical> {
        let delta = position - self.origin;
        (delta.x * self.ratio.w, delta.y * self.ratio.h).into()
    }

    pub(crate) fn offset(self, position: Point<f64, Logical>) -> Point<f64, Logical> {
        position - self.local(position)
    }
}

pub(super) fn find<T>(
    window: &Window,
    origin: Pixel,
    scale: f64,
    mut query: impl FnMut(&WlSurface, &SurfaceData, Area, Size<f64, Physical>) -> Option<T>,
) -> Option<T> {
    trees(window, origin, scale, |root, origin| {
        find_tree(root, origin, scale, &mut query)
    })
}

pub(super) fn find_tree<T>(
    root: &WlSurface,
    origin: Pixel,
    scale: f64,
    mut query: impl FnMut(&WlSurface, &SurfaceData, Area, Size<f64, Physical>) -> Option<T>,
) -> Option<T> {
    visit_tree(root, origin, scale, |surface, states, area, rect| {
        query(surface, states, area, rect.size)
    })
}

// Rendering needs the unrounded origin as well as the final pixel bounds.
pub(crate) fn visit_tree<T>(
    root: &WlSurface,
    origin: Pixel,
    scale: f64,
    mut query: impl FnMut(&WlSurface, &SurfaceData, Area, Rectangle<f64, Physical>) -> Option<T>,
) -> Option<T> {
    let mut found = None;
    let done = Cell::new(false);
    with_surface_tree_downward(
        root,
        // Filter and processor share a slot at each depth. Children get
        // their own slot, so intervening siblings cannot overwrite it.
        (origin.to_f64(), Cell::new(None)),
        |_, states, (parent, slot)| {
            if done.get() {
                return TraversalAction::Break;
            }
            let area = rect(states, *parent, scale);
            slot.set(area);
            match area {
                Some(area) => TraversalAction::DoChildren((area.loc, Cell::new(None))),
                None => TraversalAction::SkipChildren,
            }
        },
        |surface, states, (_, slot)| {
            if let Some(rect) = slot.get() {
                let area = pixels(rect);
                if !area.is_empty() {
                    found = query(surface, states, area, rect);
                    done.set(found.is_some());
                }
            }
        },
        |_, _, _| !done.get(),
    );
    found
}

pub(super) fn accepts(states: &SurfaceData, local: Point<f64, Logical>) -> bool {
    states
        .cached_state
        .get::<SurfaceAttributes>()
        .current()
        .input_region
        .as_ref()
        .is_none_or(|region| region.contains(local.to_i32_floor()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_single_visible_pixel_is_inside_both_the_output_and_surface() {
        let output = Area::from_size((1924, 1080).into());
        let root = Pixel::from((481, 0));
        let child = Point::<i32, Logical>::from((721, 0));
        let origin = root.to_f64() + child.to_f64().to_physical(2.);
        let area = pixels(Rectangle::new(origin, (40., 40.).into()));
        assert!(output.overlaps(area));
        assert!(area.contains((1923, 0)));
        assert!(!area.contains((1922, 0)));
    }

    #[test]
    fn fractional_neighbors_share_the_rounded_edge() {
        let rect = |x: f64| pixels(Rectangle::new((x * 1.25, 0.).into(), (1.25, 10.).into()));
        let (a, b) = (rect(1.), rect(2.));
        assert!(a.contains((2, 1)));
        assert!(!b.contains((2, 1)));
        assert!(!a.contains((3, 1)));
        assert!(b.contains((3, 1)));
        let mapping = SurfaceMapping::new(a, (1.25, 10.).into(), 1.25);
        let position = Point::from((2., 1.));
        let local = mapping.local(position);
        assert!((local.x - 0.75).abs() < 1e-12);
        assert_eq!(local.to_i32_floor::<i32>().x, 0);
        assert_eq!(position - mapping.offset(position), local);
        assert!(mapping.local((0., 1.).into()).x < 0.);
    }
}
