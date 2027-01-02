use super::{Hit, Scene, SurfaceMapping, surfaces};
use smithay::{
    backend::renderer::utils::{SurfaceView, with_renderer_surface_state},
    desktop::utils::with_surfaces_surface_tree,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Physical, Point, Rectangle, Size},
};

type Pixel = Point<i32, Physical>;

// Smithay owns the persistent role. Scene membership lasts one activation.
pub(super) struct InputPopup {
    root: WlSurface,
    parent: WlSurface,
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
    pub(crate) fn add_input_popup(
        &mut self,
        root: &WlSurface,
        parent: &WlSurface,
        caret: Rectangle<i32, Logical>,
    ) -> bool {
        let view = view(root);
        self.input_popups.push(InputPopup {
            root: root.clone(),
            parent: parent.clone(),
            caret,
            view,
            synced: None,
            synced_epoch: None,
        });
        view.is_some()
    }

    pub(super) fn input_popup_for_root(&self, root: &WlSurface) -> Option<&InputPopup> {
        self.input_popups.iter().find(|p| &p.root == root)
    }

    pub(crate) fn remove_input_popup(&mut self, root: &WlSurface) -> bool {
        let Some(index) = self.input_popups.iter().position(|p| &p.root == root) else {
            return false;
        };
        let old = self.input_popups.remove(index);
        if let Some(output) = self.output()
            && old.synced.is_some()
        {
            with_surfaces_surface_tree(&old.root, |s, _| output.leave(s));
        }
        old.view.is_some()
    }

    pub(crate) fn reposition_input_popup(
        &mut self,
        root: &WlSurface,
        rect: Rectangle<i32, Logical>,
    ) -> bool {
        let Some(popup) = self.input_popups.iter_mut().find(|p| &p.root == root) else {
            return false;
        };
        // Preedit can grow horizontally without moving either anchor.
        let old = std::mem::replace(&mut popup.caret, rect);
        popup.view.is_some() && (old.loc != rect.loc || old.size.h != rect.size.h)
    }

    pub(crate) fn commit_input_popup(&mut self, root: &WlSurface) -> PopupChange {
        let Some(popup) = self.input_popups.iter_mut().find(|p| &p.root == root) else {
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
        if self.input_popups.is_empty() {
            return None;
        }
        let popup = self.input_popup_for_root(&crate::window::tree_root(surface))?;
        Some(&popup.parent)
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

    // All roles on this seat share the active editor, even before they map.
    pub(crate) fn input_popup_editor(&self) -> Option<&WlSurface> {
        Some(&self.input_popups.first()?.parent)
    }

    pub(crate) fn input_popup_private(&self) -> bool {
        self.input_popup_editor()
            .is_some_and(|editor| self.input_surface_private(editor))
    }

    // Smithay announces roles in creation order. Import and hit newest first.
    pub(crate) fn input_popup_trees(&self) -> impl Iterator<Item = (&WlSurface, Pixel)> {
        self.input_popups
            .iter()
            .rev()
            .filter_map(|popup| Some((&popup.root, self.input_popup_origin(popup)?)))
    }

    fn input_popup_origin(&self, popup: &InputPopup) -> Option<Pixel> {
        let size = popup.view?.dst;
        let cached = popup.synced_epoch == Some(self.geometry_epoch);
        if cached && !self.overview.visible() {
            return popup.synced;
        }
        let parent = &popup.parent;
        if self.overview.visible() {
            let launcher = self.overview.launcher.as_ref()?;
            if crate::window::tree_root(parent).as_ref() != launcher {
                return None;
            }
            if cached {
                return popup.synced;
            }
        }
        let mapping = self.surface_mapping(parent)?;
        let rect = popup.caret.to_f64();
        let start = mapping.global(rect.loc);
        let end = mapping.global(rect.loc + rect.size.to_point());
        let caret = Rectangle::new(start, (end - start).to_size());
        let state = self.active_state()?;
        let output = state.bounds.size.to_f64().to_logical(state.scale);
        Some(position(caret, size.to_f64(), output).to_physical_precise_round(state.scale))
    }

    pub(super) fn leave_input_popups(&mut self, output: &smithay::output::Output) {
        for popup in &mut self.input_popups {
            // A transfer can keep the very same text-input focus and caret;
            // its old pixel origin is still invalid on the new output.
            popup.synced_epoch = None;
            if popup.synced.take().is_some() {
                with_surfaces_surface_tree(&popup.root, |s, _| output.leave(s));
            }
        }
    }

    pub(super) fn sync_input_popups(&mut self) {
        let Some(state) = self.outputs.active() else {
            return;
        };
        for index in 0..self.input_popups.len() {
            let popup = &self.input_popups[index];
            if popup.synced_epoch == Some(self.geometry_epoch) {
                continue;
            }
            let origin = self.input_popup_origin(popup);
            let popup = &mut self.input_popups[index];
            let root = &popup.root;
            if let Some(origin) = origin {
                surfaces::sync_tree(root, origin, state.scale, state.bounds, &state.output);
            } else if popup.synced.is_some() {
                with_surfaces_surface_tree(root, |s, _| state.output.leave(s));
            }
            popup.synced = origin;
            popup.synced_epoch = Some(self.geometry_epoch);
        }
    }

    pub(super) fn input_popup_hit(&self, position: Point<f64, Logical>) -> Option<Hit> {
        let scale = self.scale();
        self.input_popup_trees().find_map(|(root, origin)| {
            surfaces::find_tree(root, origin, scale, |surface, states, area, dst| {
                Hit::at(surface, states, area, dst, position, scale, || None)
            })
        })
    }

    pub(super) fn input_popup_mapping(
        &self,
        popup: &InputPopup,
        surface: &WlSurface,
    ) -> Option<SurfaceMapping> {
        let root = &popup.root;
        let origin = self.input_popup_origin(popup)?;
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
