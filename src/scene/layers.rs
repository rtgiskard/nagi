mod placement;

use super::{Hit, Scene, SurfaceMapping, Target, surfaces};
use smithay::{
    backend::renderer::utils::with_renderer_surface_state,
    desktop::{PopupManager, utils::with_surfaces_surface_tree},
    output::Output,
    reexports::{
        wayland_protocols_wlr::layer_shell::v1::server::zwlr_layer_surface_v1,
        wayland_server::{Resource, protocol::wl_surface::WlSurface},
    },
    utils::{Logical, Physical, Point, Rectangle, Serial, Size},
    wayland::shell::wlr_layer::{
        KeyboardInteractivity, Layer, LayerSurface, LayerSurfaceCachedState as State,
    },
};

type Pixel = Point<i32, Physical>;

#[derive(Default)]
pub(crate) struct Layers(Vec<Panel>);

pub(crate) struct Panel {
    role: LayerSurface,
    // No state before the first commit or between unmap and remap.
    state: Option<State>,
    initial: Option<Serial>,
    actual: Option<Size<i32, Logical>>,
    origin: Pixel,
    dirty: bool,
    visible: bool,
}

impl Panel {
    pub(crate) fn root(&self) -> &WlSurface {
        self.role.wl_surface()
    }

    fn shown(&self, fullscreen: bool) -> bool {
        self.actual.is_some()
            && (!fullscreen
                || self.state.is_some_and(|s| {
                    s.layer == Layer::Overlay
                        || (s.layer == Layer::Top
                            && s.keyboard_interactivity == KeyboardInteractivity::Exclusive)
                }))
    }

    pub(crate) fn trees<T>(
        &self,
        scale: f64,
        mut visit: impl FnMut(&WlSurface, Pixel) -> Option<T>,
    ) -> Option<T> {
        for (popup, location) in PopupManager::popups_for_surface(self.root()) {
            let child = popup.wl_surface();
            let offset = location - crate::window::popup_origin(child);
            let pixel: Pixel = offset.to_physical_precise_round(scale);
            if let Some(found) = visit(child, self.origin + pixel) {
                return Some(found);
            }
        }
        visit(self.root(), self.origin)
    }

    pub(crate) fn roots(&self, mut visit: impl FnMut(&WlSurface)) {
        visit(self.root());
        for (popup, _) in PopupManager::popups_for_surface(self.root()) {
            visit(popup.wl_surface());
        }
    }

    fn leave(&self, output: &Output) {
        self.roots(|root| with_surfaces_surface_tree(root, |s, _| output.leave(s)));
    }

    fn arrange(
        &mut self,
        output: Rectangle<i32, Logical>,
        usable: &mut Rectangle<i32, Logical>,
        scale: f64,
    ) {
        let (location, configure) =
            placement::place(self.state.as_ref().unwrap(), output, usable, self.actual);
        let origin = location.to_physical_precise_round(scale);
        self.dirty |= self.origin != origin;
        self.origin = origin;
        self.role
            .with_pending_state(|pending| pending.size = Some(configure));
        if self.initial.is_none() {
            self.initial = Some(self.role.send_configure());
        } else {
            self.role.send_pending_configure();
        }
    }
}

pub(crate) enum Change {
    Initial,
    Content,
    Layout,
    Unmap,
}

impl Layers {
    pub(crate) fn insert(&mut self, role: LayerSurface) {
        self.0.push(Panel {
            role,
            state: None,
            initial: None,
            actual: None,
            origin: Point::default(),
            dirty: false,
            visible: false,
        });
    }

    fn get_mut(&mut self, root: &WlSurface) -> Option<&mut Panel> {
        self.0.iter_mut().find(|p| p.root() == root)
    }

    pub(crate) fn tree_changed(&mut self, root: &WlSurface) -> bool {
        let Some(panel) = self.get_mut(root) else {
            return false;
        };
        panel.dirty = true;
        panel.actual.is_some()
    }

    pub(crate) fn commit(&mut self, root: &WlSurface) -> Option<Change> {
        let panel = self.get_mut(root)?;
        let actual = with_renderer_surface_state(root, |s| s.surface_size()).flatten();
        let old = panel.actual;
        if old.is_some() && actual.is_none() {
            panel.state = None;
            panel.actual = None;
            panel.initial = None;
            return Some(Change::Unmap);
        }
        let state = panel.role.with_cached_state(|s| *s);
        if actual.is_some()
            && old.is_none()
            && !panel
                .initial
                .zip(state.last_acked)
                .is_some_and(|(initial, ack)| ack.serial >= initial)
        {
            panel.role.shell_surface().post_error(
                zwlr_layer_surface_v1::Error::InvalidSurfaceState,
                "layer buffer before initial configure acknowledgement",
            );
            return None;
        }
        panel.actual = actual;
        panel.dirty = true;
        let previous = panel.state.replace(state);
        if actual.is_none() {
            return Some(Change::Initial);
        }
        let unchanged = previous.is_some_and(|s| {
            s.layer == state.layer
                && s.anchor == state.anchor
                && s.size == state.size
                && s.exclusive_edge == state.exclusive_edge
                && s.exclusive_zone == state.exclusive_zone
                && s.margin.top == state.margin.top
                && s.margin.bottom == state.margin.bottom
                && s.margin.left == state.margin.left
                && s.margin.right == state.margin.right
                && s.keyboard_interactivity == state.keyboard_interactivity
        });
        Some(if old == actual && unchanged {
            Change::Content
        } else {
            Change::Layout
        })
    }

    pub(crate) fn remove(&mut self, root: &WlSurface, output: Option<&Output>) -> bool {
        let Some(i) = self.0.iter().position(|p| p.root() == root) else {
            return false;
        };
        let panel = self.0.remove(i);
        if let Some(output) = output
            && panel.visible
        {
            panel.leave(output);
        }
        panel.actual.is_some()
    }

    pub(super) fn output_changed(&mut self) {
        for panel in &mut self.0 {
            panel.dirty = true;
        }
    }

    pub(crate) fn close(&mut self, output: &Output) {
        for panel in self.0.drain(..) {
            if panel.visible {
                panel.leave(output);
            }
            panel.role.send_close();
        }
    }

    pub(crate) fn leave_output(&self, output: &Output) {
        for panel in &self.0 {
            if panel.visible {
                panel.leave(output);
            }
        }
    }

    pub(crate) fn mapped(&self) -> impl Iterator<Item = &Panel> {
        self.0.iter().filter(|p| p.actual.is_some())
    }

    fn ordered(&self, above: bool, fullscreen: bool) -> impl Iterator<Item = &Panel> {
        let layers = if above {
            [Layer::Overlay, Layer::Top]
        } else {
            [Layer::Bottom, Layer::Background]
        };
        layers.into_iter().flat_map(move |layer| {
            self.0
                .iter()
                .rev()
                .filter(move |p| p.shown(fullscreen) && p.state.unwrap().layer == layer)
        })
    }

    pub(super) fn sync(
        &mut self,
        output: &Output,
        bounds: Rectangle<i32, Physical>,
        scale: f64,
        fullscreen: bool,
    ) {
        for panel in &mut self.0 {
            let shown = panel.shown(fullscreen);
            if shown && (!panel.visible || panel.dirty) {
                panel.trees(scale, |root, origin| {
                    surfaces::sync_tree(root, origin, scale, bounds, output);
                    None::<()>
                });
            } else if !shown && panel.visible {
                panel.leave(output);
            }
            panel.visible = shown;
            panel.dirty = false;
        }
    }
}

impl Scene {
    pub(crate) fn remove_layer(&mut self, root: &WlSurface) -> bool {
        let output = self.outputs.active().map(|s| &s.output);
        self.layers.remove(root, output)
    }

    pub(crate) fn panel_position(&self, root: &WlSurface) -> Option<Point<i32, Logical>> {
        let panel = self.layers.mapped().find(|p| p.root() == root)?;
        Some(
            panel
                .origin
                .to_f64()
                .to_logical(self.scale())
                .to_i32_round(),
        )
    }
    pub(crate) fn fullscreen(&self) -> bool {
        !self.overview.visible()
            && self
                .layout
                .focused_window()
                .is_some_and(|id| self.windows.fullscreen(id))
    }

    pub(crate) fn panels(&self, above: bool) -> impl Iterator<Item = &Panel> {
        self.layers.ordered(above, self.fullscreen())
    }

    pub(crate) fn arrange_layers(&mut self) -> bool {
        let (bounds, scale) = {
            let Some(state) = self.outputs.active() else {
                return false;
            };
            (state.bounds, state.scale)
        };
        let exact = bounds.size.to_f64().to_logical(scale);
        if self.layers.0.is_empty() {
            let changed = self.layout.work_area() != Rectangle::from_size(exact);
            self.layout.set_viewport(exact);
            return changed;
        }
        let output = Rectangle::from_size(exact.to_i32_ceil());
        let mut usable = output;
        for exclusive in [true, false] {
            for panel in &mut self.layers.0 {
                if panel
                    .state
                    .is_some_and(|s| placement::reserves(&s) == exclusive)
                {
                    panel.arrange(output, &mut usable, scale);
                }
            }
        }
        // Preserve the output's fractional remainder, not the configure's
        // rounded-up logical size, on the far edge of the work area.
        let area = Rectangle::new(
            usable.loc.to_f64(),
            (
                exact.w - f64::from(output.size.w - usable.size.w),
                exact.h - f64::from(output.size.h - usable.size.h),
            )
                .into(),
        );
        self.layout.set_output_geometry(exact, area)
    }

    pub(super) fn panel_hit(&self, above: bool, position: Point<f64, Logical>) -> Option<Hit> {
        let scale = self.scale();
        self.panels(above).find_map(|panel| {
            panel.trees(scale, |root, origin| {
                surfaces::find_tree(root, origin, scale, |surface, states, area, dst| {
                    Hit::at(surface, states, area, dst, position, scale, || {
                        Some(Target::Layer(panel.root().clone()))
                    })
                })
            })
        })
    }

    pub(super) fn panel_mapping(
        &self,
        surface: &WlSurface,
        root: &WlSurface,
        previous: Option<SurfaceMapping>,
    ) -> Option<SurfaceMapping> {
        let panel = self.layers.mapped().find(|p| p.root() == root)?;
        if !panel.shown(self.fullscreen()) {
            return previous;
        }
        let scale = self.scale();
        panel.trees(scale, |tree, origin| {
            surfaces::find_tree(tree, origin, scale, |s, _, area, dst| {
                (s == surface).then(|| SurfaceMapping::new(area, dst, scale))
            })
        })
    }

    pub(crate) fn exclusive_layer(&self) -> Option<&WlSurface> {
        self.panels(true)
            .find(|p| p.state.unwrap().keyboard_interactivity == KeyboardInteractivity::Exclusive)
            .map(Panel::root)
    }

    pub(crate) fn layer_input(&self, root: &WlSurface) -> Option<KeyboardInteractivity> {
        self.layers
            .mapped()
            .find(|p| p.root() == root && p.shown(self.fullscreen()))
            .map(|p| p.state.unwrap().keyboard_interactivity)
    }

    pub(crate) fn owner(&self, surface: &WlSurface) -> Option<Target> {
        let root = crate::window::tree_root(surface);
        if let Some(id) = self.windows.id_for_surface(&root) {
            return Some(Target::Window(id));
        }
        self.layer_input(&root)
            .map(|_| Target::Layer(root.into_owned()))
    }
}
