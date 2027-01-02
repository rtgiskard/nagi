mod placement;

use super::{Hit, Scene, SurfaceMapping, Target, surfaces};
use crate::config::layers::{LayerMatch, LayerPolicy, Layers as LayerRules};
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
        ExclusiveZone, KeyboardInteractivity, Layer, LayerSurface, LayerSurfaceCachedState as State,
    },
};

type Pixel = Point<i32, Physical>;

#[derive(Default)]
pub(crate) struct Layers(Vec<Panel>);

pub(crate) struct Panel {
    output: Output,
    role: LayerSurface,
    namespace: String,
    policy: LayerPolicy,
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

#[derive(Default)]
pub(crate) struct LayerUpdate {
    pub pointer: bool,
    pub keyboard: bool,
    pub redraw: bool,
}

pub(crate) enum Change {
    Initial,
    Content,
    Layout,
    Unmap,
}

impl Layers {
    pub(crate) fn insert(&mut self, role: LayerSurface, output: Output, namespace: String) {
        self.0.push(Panel {
            output,
            namespace,
            role,
            policy: LayerPolicy::default(),
            state: None,
            initial: None,
            actual: None,
            origin: Point::default(),
            dirty: false,
            visible: false,
        });
    }
}

impl Panel {
    pub(crate) fn policy(&self) -> &LayerPolicy {
        &self.policy
    }

    pub(crate) fn tree_style(&self, root: &WlSurface) -> (&crate::config::layers::LayerStyle, f32) {
        let policy = &self.policy;
        if root == self.root() {
            (&policy.style, policy.style.opacity)
        } else {
            (&policy.popups, policy.style.opacity * policy.popups.opacity)
        }
    }

    pub(super) fn projected_in_overview(&self) -> bool {
        self.state
            .is_some_and(|s| matches!(s.layer, Layer::Bottom | Layer::Background))
            && !self.overview_launcher()
            && !self.backdrop()
    }

    pub(crate) fn is_background(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|s| s.layer == Layer::Background)
    }

    pub(crate) fn backdrop(&self) -> bool {
        self.policy.place_within_backdrop
            && self.is_background()
            && self.state.as_ref().unwrap().exclusive_zone == ExclusiveZone::DontCare
    }

    pub(crate) fn overview_launcher(&self) -> bool {
        self.policy.focus_on_type_in_overview
            && !self.backdrop()
            && self
                .state
                .is_some_and(|s| s.keyboard_interactivity == KeyboardInteractivity::OnDemand)
    }

    fn recompute_rules(&mut self, rules: &LayerRules) -> Option<LayerPolicy> {
        let state = self.state.as_ref()?;
        let policy = rules.policy(LayerMatch {
            namespace: &self.namespace,
            layer: state.layer,
        });
        Some(std::mem::replace(&mut self.policy, policy))
    }

    fn commit(&mut self, rules: &LayerRules) -> Option<Change> {
        let actual = with_renderer_surface_state(self.root(), |s| s.surface_size()).flatten();
        let old = self.actual;
        if old.is_some() && actual.is_none() {
            self.state = None;
            self.actual = None;
            self.initial = None;
            return Some(Change::Unmap);
        }
        let state = self.role.with_cached_state(|s| *s);
        if actual.is_some()
            && old.is_none()
            && !self
                .initial
                .zip(state.last_acked)
                .is_some_and(|(initial, ack)| ack.serial >= initial)
        {
            self.role.shell_surface().post_error(
                zwlr_layer_surface_v1::Error::InvalidSurfaceState,
                "layer buffer before initial configure acknowledgement",
            );
            return None;
        }
        self.actual = actual;
        let previous = self.state.replace(state);
        if previous.is_none_or(|s| s.layer != state.layer) {
            self.recompute_rules(rules);
        }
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
}

impl Layers {
    pub(crate) fn remove(&mut self, root: &WlSurface) -> Option<Output> {
        let i = self.0.iter().position(|p| p.root() == root)?;
        let panel = self.0.remove(i);
        if panel.visible {
            panel.leave(&panel.output);
        }
        panel.actual.is_some().then_some(panel.output)
    }

    pub(super) fn output_changed(&mut self, output: &Output) {
        for panel in &mut self.0 {
            panel.dirty |= panel.output == *output;
        }
    }

    pub(crate) fn close(&mut self, output: &Output) {
        self.0.retain(|panel| {
            if panel.output != *output {
                return true;
            }
            if panel.visible {
                panel.leave(output);
            }
            panel.role.send_close();
            false
        });
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn mapped(&self) -> impl Iterator<Item = &Panel> {
        self.0.iter().filter(|p| p.actual.is_some())
    }

    pub(crate) fn mapped_for<'a>(&'a self, output: &'a Output) -> impl Iterator<Item = &'a Panel> {
        self.mapped().filter(move |p| &p.output == output)
    }

    pub(crate) fn reload_for(
        &mut self,
        output: &Output,
        fullscreen: bool,
        rules: &LayerRules,
    ) -> LayerUpdate {
        let mut change = LayerUpdate::default();
        for panel in self.0.iter_mut().filter(|p| &p.output == output) {
            let backdrop = panel.backdrop();
            let launcher = panel.overview_launcher();
            let Some(old) = panel.recompute_rules(rules) else {
                continue;
            };
            // Hidden panels still need the new policy when they return.
            if !panel.shown(fullscreen) {
                continue;
            }
            let new = panel.policy();
            change.pointer |= backdrop != panel.backdrop() || launcher != panel.overview_launcher();
            change.keyboard |=
                change.pointer || old.focus_on_type_in_overview != new.focus_on_type_in_overview;
            change.redraw |= change.pointer
                || old.style != new.style
                || old.popups != new.popups
                || old.block_out_from_capture != new.block_out_from_capture;
        }
        change
    }

    pub(super) fn visible_panel(&self, root: &WlSurface) -> Option<(&Panel, &Output)> {
        self.0
            .iter()
            .find(|p| p.visible && p.root() == root)
            .map(|p| (p, &p.output))
    }

    fn ordered<'a>(
        &'a self,
        output: &'a Output,
        above: bool,
        fullscreen: bool,
    ) -> impl Iterator<Item = &'a Panel> {
        let layers = if above {
            [Layer::Overlay, Layer::Top]
        } else {
            [Layer::Bottom, Layer::Background]
        };
        layers.into_iter().flat_map(move |layer| {
            self.0.iter().rev().filter(move |p| {
                &p.output == output && p.shown(fullscreen) && p.state.unwrap().layer == layer
            })
        })
    }

    pub(super) fn sync(
        &mut self,
        output: &Output,
        bounds: Rectangle<i32, Physical>,
        scale: f64,
        fullscreen: bool,
    ) {
        for panel in self.0.iter_mut().filter(|p| &p.output == output) {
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
    pub(crate) fn update_layer(
        &mut self,
        root: &WlSurface,
        root_commit: bool,
    ) -> Option<(Change, Output)> {
        let index = self.layers.0.iter().position(|p| p.root() == root)?;
        let panel = &mut self.layers.0[index];
        let change = if root_commit {
            panel.commit(&self.layer_rules)?
        } else {
            Change::Content
        };
        panel.dirty = true;
        // A fullscreen transition can precede the next membership sync.
        let panel = &self.layers.0[index];
        if matches!(change, Change::Content) && !panel.shown(self.fullscreen_for(&panel.output)) {
            return None;
        }
        Some((change, panel.output.clone()))
    }

    pub(crate) fn layer_output(&self, root: &WlSurface) -> Option<&Output> {
        self.layers
            .0
            .iter()
            .find(|p| p.root() == root)
            .map(|p| &p.output)
    }

    pub(crate) fn panel_bounds(&self, root: &WlSurface) -> Option<Rectangle<i32, Logical>> {
        let panel = self.layers.mapped().find(|p| p.root() == root)?;
        let state = self.outputs.get(&panel.output)?;
        let origin = panel.origin.to_f64().to_logical(state.scale).to_i32_round();
        let mut bounds = Rectangle::from_size(
            state
                .bounds
                .size
                .to_f64()
                .to_logical(state.scale)
                .to_i32_ceil(),
        );
        bounds.loc -= origin;
        Some(bounds)
    }

    pub(super) fn fullscreen_on(&self, id: &super::OutputId) -> bool {
        self.layout
            .stack_for_output(id)
            .and_then(|stack| stack.focused_window())
            .is_some_and(|id| self.windows.fullscreen(id))
    }

    pub(crate) fn fullscreen_for(&self, output: &Output) -> bool {
        self.output_id(output).is_some_and(|id| {
            !(self.outputs.active.as_ref() == Some(id) && self.overview.visible())
                && self.fullscreen_on(id)
        })
    }

    // Timer callbacks can run before sync_outputs. Use current policy, not
    // last dispatch's membership, but don't sort by layer for frame delivery.
    pub(crate) fn callback_panels<'a>(
        &'a self,
        output: &'a Output,
    ) -> impl Iterator<Item = &'a Panel> {
        let fullscreen = !self.layers.is_empty() && self.fullscreen_for(output);
        self.layers
            .0
            .iter()
            .filter(move |p| &p.output == output && p.shown(fullscreen))
    }

    pub(crate) fn panels_for<'a>(
        &'a self,
        output: &'a Output,
        above: bool,
    ) -> impl Iterator<Item = &'a Panel> {
        self.layers.ordered(
            output,
            above,
            !self.layers.is_empty() && self.fullscreen_for(output),
        )
    }

    pub(crate) fn lower_panels(&self, output: &Output, mut visit: impl FnMut(&Panel)) {
        let mut deferred = false;
        for panel in self.panels_for(output, false) {
            if panel.backdrop() {
                deferred = true;
            } else {
                visit(panel);
            }
        }
        // A deferred panel already implies this output is not fullscreen.
        if deferred {
            for panel in self.layers.0.iter().rev() {
                if panel.output == *output && panel.actual.is_some() && panel.backdrop() {
                    visit(panel);
                }
            }
        }
    }

    pub(crate) fn panels(&self, above: bool) -> impl Iterator<Item = &Panel> {
        self.output()
            .into_iter()
            .flat_map(move |output| self.panels_for(output, above))
    }

    pub(crate) fn arrange_layers_for(&mut self, target: &Output) -> bool {
        let Some(state) = self.outputs.get(target) else {
            return false;
        };
        let scale = state.scale;
        let exact = state.bounds.size.to_f64().to_logical(scale);
        let output = Rectangle::from_size(exact.to_i32_ceil());
        let mut usable = output;
        for exclusive in [true, false] {
            for panel in self.layers.0.iter_mut().filter(|p| &p.output == target) {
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
        self.layout.set_geometry_for(&state.id, exact, area, scale)
    }

    pub(super) fn panel_hit(&self, above: bool, position: Point<f64, Logical>) -> Option<Hit> {
        let scale = self.scale();
        let under_pointer = std::cell::OnceCell::new();
        self.panels(above).find_map(|panel| {
            if panel.backdrop() {
                return None;
            }
            // Non-launcher lower layers can cover the launcher, but only
            // inside the projected copy under the pointer.
            let card = if !above && self.overview.visible() && !panel.overview_launcher() {
                let card = under_pointer.get_or_init(|| {
                    self.workspace_cards()
                        .find(|c| c.contains(position.to_physical(scale)))
                });
                Some(card.as_ref()?)
            } else {
                None
            };
            let zoom = card.map_or(1., |c| c.zoom);
            panel.trees(scale, |root, origin| {
                let origin = card.map_or(origin, |c| c.origin(origin));
                surfaces::find_tree(root, origin, scale * zoom, |surface, states, area, dst| {
                    let dst = card.map_or(dst, |_| dst.downscale(zoom));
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
        let output = self.output()?;
        let panel = self.layers.mapped_for(output).find(|p| p.root() == root)?;
        if panel.backdrop() {
            return None;
        }
        if !panel.shown(self.fullscreen_for(output)) {
            return previous;
        }
        let scale = self.scale();
        panel.trees(scale, |tree, origin| {
            surfaces::find_tree(tree, origin, scale, |s, _, area, dst| {
                (s == surface).then(|| SurfaceMapping::new(area, dst, scale))
            })
        })
    }

    pub(crate) fn overview_launchers(&self) -> impl Iterator<Item = &WlSurface> {
        self.panels(true)
            .chain(self.panels(false))
            .filter(|p| p.overview_launcher())
            .map(Panel::root)
    }

    pub(crate) fn exclusive_layer(&self) -> Option<&WlSurface> {
        self.exclusive_layer_on(self.outputs.active.as_ref()?)
    }

    pub(crate) fn exclusive_layer_on(&self, id: &super::OutputId) -> Option<&WlSurface> {
        let output = &self.outputs.states.iter().find(|s| &s.id == id)?.output;
        self.panels_for(output, true)
            .find(|p| p.state.unwrap().keyboard_interactivity == KeyboardInteractivity::Exclusive)
            .map(Panel::root)
    }

    pub(crate) fn layer_input(&self, root: &WlSurface) -> Option<KeyboardInteractivity> {
        let output = self.output()?;
        self.layers
            .mapped_for(output)
            .find(|p| p.root() == root && !p.backdrop() && p.shown(self.fullscreen_for(output)))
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
