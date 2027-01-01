use super::{Hit, Scene, SurfaceMapping, surfaces};
use smithay::{
    backend::renderer::utils::{SurfaceView, with_renderer_surface_state},
    desktop::utils::with_surfaces_surface_tree,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Physical, Point, Rectangle, Size},
    wayland::input_method::PopupSurface,
};

type Pixel = Point<i32, Physical>;

// One input method per seat. Unlike xdg_popup, this role survives disable,
// reactivation and a change of parent, and must never take keyboard focus.
pub(super) struct InputPopup {
    role: PopupSurface,
    caret: Rectangle<i32, Logical>,
    view: Option<SurfaceView>,
    synced: Option<Pixel>,
    synced_epoch: Option<u64>,
}

fn position(
    caret: Rectangle<f64, Logical>,
    size: Size<f64, Logical>,
    output: Size<f64, Logical>,
) -> Point<f64, Logical> {
    let below = caret.loc.y + caret.size.h;
    let above = caret.loc.y - size.h;
    let y = if below + size.h <= output.h || (above < 0. && output.h - below >= caret.loc.y) {
        below
    } else {
        above
    };
    (
        caret.loc.x.clamp(0., (output.w - size.w).max(0.)),
        y.clamp(0., (output.h - size.h).max(0.)),
    )
        .into()
}

fn view(surface: &WlSurface) -> Option<SurfaceView> {
    with_renderer_surface_state(surface, |s| s.view()).flatten()
}

pub(crate) enum PopupChange {
    Hidden,
    Geometry,
    Sampling,
    Unchanged,
}

impl Scene {
    pub(crate) fn set_input_popup(&mut self, role: PopupSurface) -> bool {
        let removed = self.clear_input_popup();
        if !role.alive() || role.get_parent().is_none() {
            return removed;
        }
        let view = view(role.wl_surface());
        self.input_popup = Some(InputPopup {
            caret: role.text_input_rectangle(),
            role,
            view,
            synced: None,
            synced_epoch: None,
        });
        removed || view.is_some()
    }

    pub(crate) fn input_popup_role(&self) -> Option<&PopupSurface> {
        self.input_popup.as_ref().map(|p| &p.role)
    }

    pub(crate) fn clear_input_popup(&mut self) -> bool {
        let Some(old) = self.input_popup.take() else {
            return false;
        };
        if let Some(output) = self.output()
            && old.synced.is_some()
        {
            with_surfaces_surface_tree(old.role.wl_surface(), |s, _| output.leave(s));
        }
        old.view.is_some()
    }

    pub(crate) fn reposition_input_popup(&mut self, role: &PopupSurface) -> bool {
        let Some(popup) = self.input_popup.as_mut().filter(|p| &p.role == role) else {
            return false;
        };
        // Preedit can grow horizontally without moving either anchor.
        let rect = role.text_input_rectangle();
        let old = std::mem::replace(&mut popup.caret, rect);
        popup.view.is_some() && (old.loc != rect.loc || old.size.h != rect.size.h)
    }

    pub(crate) fn commit_input_popup(&mut self, root: &WlSurface) -> PopupChange {
        let Some(popup) = self
            .input_popup
            .as_mut()
            .filter(|p| p.role.wl_surface() == root)
        else {
            return PopupChange::Hidden;
        };
        let old = std::mem::replace(&mut popup.view, view(root));
        match (old, popup.view) {
            (None, None) => PopupChange::Hidden,
            (Some(a), Some(b)) if a == b => PopupChange::Unchanged,
            (Some(a), Some(b)) if a.dst == b.dst => PopupChange::Sampling,
            _ => PopupChange::Geometry,
        }
    }

    pub(crate) fn input_popup_parent(&self, surface: &WlSurface) -> Option<&WlSurface> {
        let role = self.input_popup_role()?;
        if crate::window::tree_root(surface).as_ref() != role.wl_surface() {
            return None;
        }
        Some(&role.get_parent()?.surface)
    }

    pub(crate) fn input_surface_private(&self, surface: &WlSurface) -> bool {
        // Focus restoration can lag unmap until the end of dispatch. An
        // orphaned editor is not evidence of a public replacement frame.
        let root = crate::window::tree_root(surface);
        if let Some(id) = self.windows.id_for_surface(&root) {
            return !self.windows.mapped(id);
        }
        self.layers
            .mapped()
            .find(|panel| panel.root() == root.as_ref())
            .is_none_or(|panel| panel.policy().block_out_from_capture)
    }

    pub(crate) fn input_popup_private(&self) -> bool {
        let Some(parent) = self.input_popup_role().and_then(PopupSurface::get_parent) else {
            return false;
        };
        self.input_surface_private(&parent.surface)
    }

    pub(crate) fn input_popup_tree(&self) -> Option<(&WlSurface, Pixel)> {
        let popup = self.input_popup.as_ref()?;
        let size = popup.view?.dst;
        let cached = popup.synced_epoch == Some(self.geometry_epoch);
        if cached && !self.overview.visible() {
            return Some((popup.role.wl_surface(), popup.synced?));
        }
        let parent = &popup.role.get_parent()?.surface;
        if self.overview.visible() {
            let launcher = self.overview.launcher.as_ref()?;
            if crate::window::tree_root(parent).as_ref() != launcher {
                return None;
            }
            if cached {
                return Some((popup.role.wl_surface(), popup.synced?));
            }
        }
        let mapping = self.surface_mapping(parent)?;
        let rect = popup.caret.to_f64();
        let start = mapping.global(rect.loc);
        let end = mapping.global(rect.loc + rect.size.to_point());
        let caret = Rectangle::new(start, (end - start).to_size());
        let state = self.active_state()?;
        let output = state.bounds.size.to_f64().to_logical(state.scale);
        let origin = position(caret, size.to_f64(), output).to_physical_precise_round(state.scale);
        Some((popup.role.wl_surface(), origin))
    }

    pub(super) fn leave_input_popup(&mut self, output: &smithay::output::Output) {
        if let Some(popup) = &mut self.input_popup {
            // A transfer can keep the very same text-input focus and caret;
            // its old pixel origin is still invalid on the new output.
            popup.synced_epoch = None;
            if popup.synced.take().is_some() {
                with_surfaces_surface_tree(popup.role.wl_surface(), |s, _| output.leave(s));
            }
        }
    }

    pub(super) fn sync_input_popup(&mut self) {
        let Some(popup) = self.input_popup.as_ref() else {
            return;
        };
        if popup.synced_epoch == Some(self.geometry_epoch) {
            return;
        }
        let origin = self.input_popup_tree().map(|(_, origin)| origin);
        let (outputs, input_popup) = (&self.outputs, &mut self.input_popup);
        let Some(state) = outputs.active() else {
            return;
        };
        let popup = input_popup.as_mut().unwrap();
        if let Some(origin) = origin {
            surfaces::sync_tree(
                popup.role.wl_surface(),
                origin,
                state.scale,
                state.bounds,
                &state.output,
            );
        } else if popup.synced.is_some() {
            with_surfaces_surface_tree(popup.role.wl_surface(), |s, _| state.output.leave(s));
        }
        popup.synced = origin;
        popup.synced_epoch = Some(self.geometry_epoch);
    }

    pub(super) fn input_popup_hit(&self, position: Point<f64, Logical>) -> Option<Hit> {
        let (root, origin) = self.input_popup_tree()?;
        let scale = self.scale();
        surfaces::find_tree(root, origin, scale, |surface, states, area, dst| {
            Hit::at(surface, states, area, dst, position, scale, || None)
        })
    }

    pub(super) fn input_popup_mapping(&self, surface: &WlSurface) -> Option<SurfaceMapping> {
        let (root, origin) = self.input_popup_tree()?;
        let scale = self.scale();
        surfaces::find_tree(root, origin, scale, |s, _, area, dst| {
            (s == surface).then(|| SurfaceMapping::new(area, dst, scale))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_avoids_caret_and_stays_on_fractional_output() {
        let size = (304., 110.).into();
        let output = (853.5, 640.).into();
        let caret = |x, y| Rectangle::new((x, y).into(), (0., 21.).into());
        assert_eq!(
            position(caret(60.5, 114.), size, output),
            (60.5, 135.).into()
        );
        assert_eq!(
            position(caret(813., 585.5), size, output),
            (549.5, 475.5).into()
        );
        assert_eq!(position(caret(-6., -30.), size, output), (0., 0.).into());
        assert_eq!(
            position(caret(12., 31.), size, (150., 71.).into()),
            (0., 0.).into()
        );
    }
}
