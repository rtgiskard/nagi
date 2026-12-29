use smithay::{
    desktop::{PopupKind, PopupManager, Window, utils::bbox_from_surface_tree},
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_surface,
        wayland_server::{DisplayHandle, Resource, protocol::wl_surface::WlSurface},
    },
    utils::{Logical, Point, Rectangle},
    wayland::{
        compositor::{Cacheable, add_pre_commit_hook, with_states},
        shell::xdg::{PopupSurface, SurfaceCachedState, XdgShellSurfaceUserData},
    },
};

type Rect = Rectangle<i32, Logical>;

// SurfaceCachedState normally copies the same rectangle on every commit.
// Consume the request edge, not a comparison of values: repeating an identical
// request after a buffer resize must clamp it to the new bounds exactly once.
#[derive(Default)]
pub(super) enum Geometry {
    #[default]
    Automatic,
    Requested(Rect),
    Fixed(Rect),
}

impl Cacheable for Geometry {
    fn commit(&mut self, _: &DisplayHandle) -> Self {
        std::mem::take(self)
    }

    fn merge_into(self, current: &mut Self, _: &DisplayHandle) {
        if let Self::Requested(_) = self {
            *current = self;
        }
    }
}

impl Geometry {
    fn resolve(&mut self, bounds: Rect) -> Option<Rect> {
        match *self {
            Self::Automatic => Some(bounds),
            Self::Fixed(rect) => Some(rect),
            Self::Requested(request) => {
                let rect = request.intersection(bounds).filter(|r| !r.is_empty())?;
                *self = Self::Fixed(rect);
                Some(rect)
            }
        }
    }
}

pub(crate) fn track_geometry(surface: &WlSurface) {
    let tracked = with_states(surface, |states| {
        let tracked = states.cached_state.has::<Geometry>();
        *states.cached_state.get::<Geometry>().current() = Geometry::Automatic;
        tracked
    });
    if !tracked {
        add_pre_commit_hook::<crate::state::Nagi, _>(surface, |_, _, surface| {
            with_states(surface, |states| {
                if let Some(request) = states
                    .cached_state
                    .get::<SurfaceCachedState>()
                    .pending()
                    .geometry
                    .take()
                {
                    *states.cached_state.get::<Geometry>().pending() = Geometry::Requested(request);
                }
            });
        });
    }
}

fn apply(surface: &WlSurface, bounds: Rect, role: &impl Resource) -> Rect {
    with_states(surface, |states| {
        states
            .cached_state
            .get::<Geometry>()
            .current()
            .resolve(bounds)
    })
    .unwrap_or_else(|| {
        role.data::<XdgShellSurfaceUserData>()
            .unwrap()
            .xdg_surface()
            .post_error(
                xdg_surface::Error::InvalidSize,
                "window geometry does not intersect the surface tree",
            );
        bounds
    })
}

pub(super) fn apply_window_geometry(window: &Window) -> Rect {
    let top = window.toplevel().unwrap();
    apply(top.wl_surface(), window.bbox(), top.xdg_toplevel())
}

pub(crate) fn apply_popup_geometry(popup: &PopupSurface) {
    let surface = popup.wl_surface();
    if with_states(surface, |states| {
        matches!(
            states.cached_state.get::<Geometry>().current(),
            Geometry::Requested(_)
        )
    }) {
        let bounds = bbox_from_surface_tree(surface, (0, 0));
        if !bounds.is_empty() {
            apply(surface, bounds, popup.xdg_popup());
        }
    }
}

fn fixed(surface: &WlSurface) -> Option<Rect> {
    with_states(surface, |states| {
        match *states.cached_state.get::<Geometry>().current() {
            Geometry::Fixed(rect) => Some(rect),
            _ => None,
        }
    })
}

pub(crate) fn popup_origin(child: &WlSurface) -> Point<i32, Logical> {
    fixed(child)
        .unwrap_or_else(|| bbox_from_surface_tree(child, (0, 0)))
        .loc
}

// Bounding, painting, overlap and input must use the same popup translation.
pub(crate) fn popups(window: &Window) -> impl Iterator<Item = (PopupKind, Point<i32, Logical>)> {
    let root = window.toplevel().unwrap().wl_surface();
    let mut origin = None;
    PopupManager::popups_for_surface(root).map(move |(popup, location)| {
        let parent =
            *origin.get_or_insert_with(|| fixed(root).unwrap_or_else(|| window.bbox()).loc);
        let child = popup.wl_surface();
        let local = popup_origin(child);
        (popup, parent + location - local)
    })
}

pub(super) fn bounds(window: &Window) -> Rect {
    popups(window).fold(window.bbox(), |bounds, (popup, origin)| {
        bounds.merge(bbox_from_surface_tree(popup.wl_surface(), origin))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_new_request_reclamps_explicit_geometry() {
        let root = Rect::from_size((100, 50).into());
        let extended = Rect::new((-20, 0).into(), (120, 50).into());
        let mut geometry = Geometry::Automatic;
        assert_eq!(geometry.resolve(root), Some(root));
        assert_eq!(geometry.resolve(extended), Some(extended));
        geometry = Geometry::Requested(extended);
        assert_eq!(geometry.resolve(root), Some(root));
        assert_eq!(geometry.resolve(extended), Some(root));
        geometry = Geometry::Requested(extended);
        assert_eq!(geometry.resolve(extended), Some(extended));
        assert_eq!(geometry.resolve(root), Some(extended));
        let outside = Rect::new((100, 0).into(), (20, 20).into());
        assert_eq!(Geometry::Requested(outside).resolve(root), None);
    }
}
