mod effects;
mod ime;
pub(crate) use ime::PopupChange;
mod layers;
pub(crate) use layers::{Change as LayerChange, Panel};
mod outputs;
mod overlay;
mod overview;
pub(crate) use overview::WorkspaceCard;
mod reflow;
mod slide;
mod surfaces;
use reflow::Reflow;
pub(crate) use surfaces::{SurfaceMapping, trees, visit_tree};

use crate::{
    animation::Motion,
    layout::{LayoutState, WorkspaceStack},
    output::OutputId,
    overview::Overview,
    window::{WindowGeometry, WindowId, WindowRegistry},
};
use smithay::{
    desktop::Window,
    output::Output,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Physical, Point, Rectangle, Size},
};

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

#[derive(Clone, PartialEq)]
pub(crate) enum Target {
    Window(WindowId),
    Layer(WlSurface),
}

#[derive(Clone, PartialEq)]
pub(crate) struct Hit {
    // A candidate click targets the IME without transferring keyboard focus.
    pub target: Option<Target>,
    pub surface: WlSurface,
    pub mapping: SurfaceMapping,
    pub event_offset: Point<f64, Logical>,
}

// Store displacement from the layout target, not an absolute workspace
// position. Removing a preceding column then shifts both anchors together.
struct Scroll {
    motion: Motion,
    offset: f64,
    velocity: f64,
}

impl Scroll {
    fn sample(&mut self, at: Instant) -> bool {
        let sample = self.motion.sample(at);
        (self.offset, self.velocity) = sample.unwrap_or_default();
        sample.is_some()
    }
}

pub(super) struct OutputState {
    id: OutputId,
    output: Output,
    origin: Point<i32, Logical>,
    bounds: Rectangle<i32, Physical>,
    scale: f64,
    period: Duration,
    frame: OutputFrameState,
}

impl OutputState {
    fn configured(output: &Output, id: OutputId, mut frame: OutputFrameState) -> Self {
        frame.invalidate_layout();
        let mode = output.current_mode().expect("configured output");
        let size = output.current_transform().transform_size(mode.size);
        let period = if mode.refresh > 0 {
            Duration::from_secs_f64(1000. / f64::from(mode.refresh))
        } else {
            Duration::from_micros(16_667)
        };
        Self {
            id,
            output: output.clone(),
            origin: output.current_location(),
            bounds: Rectangle::from_size(size),
            scale: output.current_scale().fractional_scale(),
            period,
            frame,
        }
    }
}

#[derive(Default)]
struct OutputRegistry {
    states: Vec<OutputState>,
    // The backend chooses a primary connector; only seat navigation or
    // unplugging its current connector changes the desktop under the seat.
    primary: Option<OutputId>,
    active: Option<OutputId>,
    // While detached, getters retain the last scale and frame period.
    detached: (f64, Duration),
}

impl OutputRegistry {
    fn id(output: &Output) -> OutputId {
        OutputId(output.name().into())
    }

    fn active(&self) -> Option<&OutputState> {
        let id = self.active.as_ref()?;
        self.states.iter().find(|state| &state.id == id)
    }

    fn get(&self, output: &Output) -> Option<&OutputState> {
        self.states.iter().find(|s| &s.output == output)
    }

    fn is_active(&self, output: &Output) -> bool {
        self.active().is_some_and(|state| state.output == *output)
    }

    fn attach(&mut self, output: &Output, id: &OutputId, primary: bool) {
        if let Some(state) = self.states.iter_mut().find(|state| &state.id == id) {
            // A mode change invalidates placement, not pending feedback or membership.
            *state = OutputState::configured(output, id.clone(), std::mem::take(&mut state.frame));
        } else {
            self.states.push(OutputState::configured(
                output,
                id.clone(),
                OutputFrameState::default(),
            ));
        }
        if primary || self.primary.is_none() {
            self.primary = Some(id.clone());
        }
        if self.active.is_none() {
            self.active = Some(id.clone());
        }
    }

    fn remove(&mut self, output: &Output) -> Option<OutputState> {
        let index = self
            .states
            .iter()
            .position(|state| state.output == *output)?;
        let state = self.states.remove(index);
        if self.primary.as_ref() == Some(&state.id) {
            self.primary = self
                .states
                .iter()
                .min_by_key(|state| state.order())
                .map(|next| next.id.clone());
        }
        if self.active.as_ref() == Some(&state.id) {
            self.active.clone_from(&self.primary);
            self.detached = (state.scale, state.period);
        }
        Some(state)
    }
}

// The last draw, pending feedback and current protocol membership can all
// describe different frames while a page flip is pending.
#[derive(Default)]
struct OutputFrameState {
    candidates: Vec<Projection>,
    departed: Vec<WindowId>,
    synced: HashMap<WindowId, Overlap>,
    // At most one entry per synced tree until the next dispatch.
    changed: Vec<WindowId>,
    epoch: bool,
    dirty: bool,
    membership: MembershipUpdate,
}

#[derive(Default, Clone, Copy, PartialEq)]
enum MembershipUpdate {
    #[default]
    Trees,
    Geometry,
    Layout,
}

impl OutputFrameState {
    fn invalidate_layout(&mut self) {
        self.dirty = true;
        self.membership = MembershipUpdate::Layout;
    }
}

// wl_surface membership can advance before the next draw. In particular, a
// pending flip must not keep an inhibitor on a hidden workspace effective.
struct Overlap {
    epoch: bool,
    queued: bool,
    departing: bool,
    origin: Point<i32, Physical>,
    scale: f64,
    clip: Rectangle<i32, Physical>,
}

impl Overlap {
    fn sync(&self, window: &Window, output: &Output, output_scale: f64, overview: bool) {
        if !overview {
            surfaces::sync(window, self.origin, self.scale, self.clip, output);
            return;
        }
        if let Some(top) = window.toplevel() {
            surfaces::sync_projected_tree(
                top.wl_surface(),
                self.origin,
                self.scale,
                self.clip,
                output,
                output_scale,
            );
        }
        for (popup, _) in crate::window::popups(window) {
            smithay::desktop::utils::with_surfaces_surface_tree(popup.wl_surface(), |s, _| {
                output.leave(s)
            });
        }
    }
}

#[derive(Default)]
pub(crate) struct Scene {
    pub layout: LayoutState,
    pub windows: WindowRegistry,
    pub(crate) overview: Overview,
    pub(crate) interactive_drag: Option<crate::overview::Drag>,
    pub(crate) interactive_drop: Option<Rectangle<f64, Logical>>,
    pub(crate) layers: layers::Layers,
    pub(crate) layer_rules: crate::config::layers::Layers,
    input_popup: Option<ime::InputPopup>,
    outputs: OutputRegistry,
    cursor: Option<overlay::Overlay>,
    icon: Option<overlay::Overlay>,
    projection_dirty: bool,
    geometry_epoch: u64,
    reach: std::cell::Cell<Option<Reach>>,
    scroll: Option<Scroll>,
    reflow: Reflow,
    slide: Option<slide::Slide>,
    effects: effects::Effects,
}

pub(crate) struct Placement<'a> {
    pub tabs: Option<(
        crate::layout::TabGroup<'a>,
        &'a crate::window::WindowRegistry,
    )>,
    pub window: &'a Window,
    pub scale: f64,
    pub dragging: bool,
    pub clip: Option<Rectangle<i32, Physical>>,
    pub viewport: Rectangle<i32, Physical>,
    pub policy: &'a crate::config::windows::WindowPolicy,
    pub corner_radius: f32,
    pub focused: bool,
    pub opening: Option<(&'a crate::render::OpeningBuffer, f32)>,
    pub emphasis: Option<f32>,
    pub urgent: bool,
    pub origin: Point<i32, Physical>,
    pub bounds: Rectangle<i32, Physical>,
}

// A covering window overrides projection, not its saved position in the strip.
struct Visible {
    columns: (usize, usize),
    cover: Option<(WindowId, Rectangle<f64, Logical>)>,
}

impl Visible {
    fn placements(
        self,
        layout: &WorkspaceStack,
        view: f64,
    ) -> impl Iterator<Item = (WindowId, Rectangle<f64, Logical>, Option<usize>)> + '_ {
        let floats = self
            .cover
            .is_none()
            .then(|| layout.floating_placements(view));
        self.cover
            .into_iter()
            .chain(floats.into_iter().flatten())
            .map(|(id, rect)| (id, rect, None))
            .chain(layout.projected_tiles(self.columns.0, self.columns.1))
    }
}

struct Projection {
    id: WindowId,
    departing: bool,
    tab_location: Option<(isize, usize)>,
    scale: f64,
    // Full preview viewport, not the visible part. Columns can extend past its sides.
    viewport: Option<Rectangle<i32, Physical>>,
    dragging: bool,
    origin: Point<i32, Physical>,
    bounds: Rectangle<i32, Physical>,
    visual: Rectangle<i32, Physical>,
}

impl Projection {
    fn clip(&self, bounds: Rectangle<i32, Physical>) -> Option<Rectangle<i32, Physical>> {
        overview::band(self.viewport?, bounds)
    }

    fn accepts_root(&self, point: Point<f64, Physical>, radius: f64, clip: bool) -> bool {
        if !clip && radius == 0.0 {
            return true;
        }
        let rect = self.visual.to_f64();
        if !rect.contains(point) {
            return false;
        }
        Self::inside_corners(rect, radius, point)
    }

    fn visible_pixels(
        visual: Rectangle<i32, Physical>,
        radius: f64,
        area: Rectangle<i32, Physical>,
    ) -> Option<()> {
        if area.is_empty() {
            return None;
        }
        if radius == 0. {
            return Some(());
        }
        Self::corner_coverage(visual, radius, area, 0.).then_some(())
    }

    fn corner_coverage(
        visual: Rectangle<i32, Physical>,
        radius: f64,
        area: Rectangle<i32, Physical>,
        fringe: f64,
    ) -> bool {
        // The pixel nearest the center maximizes coverage of the rounded mask.
        let rect = visual.to_f64();
        let center = rect.loc + rect.size.to_point().downscale(2.);
        let min = area.loc.to_f64() + Point::from((0.5, 0.5));
        let max = min + (area.size.to_point() - Point::from((1, 1))).to_f64();
        let nearest = (center.x.clamp(min.x, max.x), center.y.clamp(min.y, max.y)).into();
        Self::in_mask(rect, radius, nearest, fringe)
    }

    fn inside_corners(
        rect: Rectangle<f64, Physical>,
        radius: f64,
        point: Point<f64, Physical>,
    ) -> bool {
        Self::in_mask(rect, radius, point, 0.)
    }

    fn in_mask(
        rect: Rectangle<f64, Physical>,
        radius: f64,
        point: Point<f64, Physical>,
        fringe: f64,
    ) -> bool {
        let half = rect.size.to_point().downscale(2.0);
        let radius = radius.min(half.x.min(half.y));
        let delta = point - rect.loc - half;
        let x = (delta.x.abs() - half.x + radius).max(0.0);
        let y = (delta.y.abs() - half.y + radius).max(0.0);
        x * x + y * y <= (radius + fringe) * (radius + fringe)
    }

    fn hit(
        &self,
        windows: &WindowRegistry,
        position: Point<f64, Logical>,
        scale: f64,
    ) -> Option<Hit> {
        let point = position.to_physical(scale);
        if !self.bounds.to_f64().contains(point) {
            return None;
        }
        let (window, policy, status) = windows.render_window(self.id);
        trees(window, self.origin, scale, |root, origin| {
            if root == window.toplevel()?.wl_surface()
                && !self.accepts_root(
                    point,
                    f64::from(status.corner_radius * scale as f32),
                    policy.clip_to_geometry,
                )
            {
                return None;
            }
            surfaces::find_tree(root, origin, scale, |surface, states, area, dst| {
                Hit::at(surface, states, area, dst, position, scale, || {
                    Some(Target::Window(self.id))
                })
            })
        })
    }
}

impl Hit {
    fn at(
        surface: &WlSurface,
        states: &smithay::wayland::compositor::SurfaceData,
        area: Rectangle<i32, Physical>,
        dst: smithay::utils::Size<f64, Physical>,
        position: Point<f64, Logical>,
        scale: f64,
        target: impl FnOnce() -> Option<Target>,
    ) -> Option<Self> {
        if !area.to_f64().contains(position.to_physical(scale)) {
            return None;
        }
        let mapping = SurfaceMapping::new(area, dst, scale);
        let local = mapping.local(position);
        surfaces::accepts(states, local).then(|| Self {
            target: target(),
            surface: surface.clone(),
            mapping,
            event_offset: position - local,
        })
    }
}

// Horizontal extent relative to a column anchor, not the requested tile size.
// A popup or an unacknowledged resize can extend past either edge.
#[derive(Clone, Copy, Default, PartialEq)]
struct Reach {
    left: f64,
    right: f64,
}

impl Reach {
    fn extent(geometry: WindowGeometry) -> Self {
        let x = f64::from(geometry.bounds.loc.x) - f64::from(geometry.visual.loc.x);
        Self {
            left: -x,
            right: x + f64::from(geometry.bounds.size.w),
        }
    }

    fn include(&mut self, geometry: WindowGeometry) {
        let extent = Self::extent(geometry);
        self.left = self.left.max(extent.left);
        self.right = self.right.max(extent.right);
    }

    // Only shrinking a previous maximum can require finding a new owner.
    fn updated(mut self, old: Option<WindowGeometry>, new: Option<WindowGeometry>) -> Option<Self> {
        let next = new.map(Self::extent).unwrap_or_default();
        if let Some(old) = old {
            let old = Self::extent(old);
            if (old.left == self.left && next.left < self.left)
                || (old.right == self.right && next.right < self.right)
            {
                return None;
            }
        }
        self.left = self.left.max(next.left);
        self.right = self.right.max(next.right);
        Some(self)
    }

    fn columns(self, stack: &WorkspaceStack, scale: f64, min: f64, max: f64) -> (usize, usize) {
        // Visual anchor, decoration offset, popup origin and surface edge rounding.
        let slack = 2. / scale;
        stack.horizontal_column_range(min - self.right - slack, max + self.left + slack)
    }
}

impl crate::window::WindowGeometry {
    // Align the visible window first. A client-side decoration offset must not
    // change its position or size by a pixel at fractional scale.
    fn root(&self, position: Point<f64, Logical>, scale: f64) -> Point<i32, Physical> {
        let pixel = |v| crate::output::pixel_position(v, scale) as i32;
        Point::<i32, Physical>::from((pixel(position.x), pixel(position.y)))
            - self.visual.loc.to_physical_precise_round(scale)
    }

    pub(crate) fn visual_at(
        &self,
        origin: Point<i32, Physical>,
        scale: f64,
    ) -> Rectangle<i32, Physical> {
        Rectangle::new(
            origin + self.visual.loc.to_physical_precise_round(scale),
            self.visual.size.to_physical_precise_round(scale),
        )
    }

    fn project(
        &self,
        id: WindowId,
        anchor: Point<f64, Logical>,
        view: f64,
        scale: f64,
        horizontal: (f64, f64),
    ) -> Option<Projection> {
        let (min, max) = horizontal;
        let position = anchor - Point::from((view, 0.));
        let slack = 2. / scale;
        let left = position.x - f64::from(self.visual.loc.x) + f64::from(self.bounds.loc.x);
        if left + f64::from(self.bounds.size.w) + slack < min || left - slack > max {
            return None;
        }
        let origin = self.root(position, scale);
        let mut bounds = self.bounds.to_physical_precise_up(scale);
        bounds.loc += origin;
        // A popup has its own rounded origin before child offsets are applied.
        if scale.fract() != 0. {
            bounds.loc -= Point::from((1, 1));
            bounds.size.w += 2;
            bounds.size.h += 2;
        }
        Some(Projection {
            id,
            departing: false,
            tab_location: None,
            scale,
            viewport: None,
            dragging: false,
            origin,
            bounds,
            visual: self.visual_at(origin, scale),
        })
    }

    fn candidate(
        &self,
        id: WindowId,
        anchor: Point<f64, Logical>,
        view: f64,
        scale: f64,
        output: Rectangle<i32, Physical>,
    ) -> Option<Projection> {
        let width = f64::from(output.size.w) / scale;
        self.project(id, anchor, view, scale, (0.0, width))
            .filter(|item| output.overlaps(item.bounds))
    }
}

impl Scene {
    pub fn view_x(&self) -> f64 {
        let Some(id) = self.outputs.active.as_ref() else {
            return self.layout.view_x();
        };
        self.layout
            .stack_for_output(id)
            .map_or(0., |stack| stack.view_x() + self.scroll_offset())
    }

    fn scroll_offset(&self) -> f64 {
        self.scroll.as_ref().map_or(0., |scroll| scroll.offset)
    }

    fn stack_view(&self, id: &OutputId, stack: &WorkspaceStack) -> f64 {
        let scroll = if self.outputs.active.as_ref() == Some(id) {
            self.scroll_offset()
        } else {
            0.
        };
        stack.projected_view_x(scroll)
    }

    pub fn scroll_from(&mut self, previous_target: f64) {
        let delta = previous_target - self.layout.view_x();
        if delta == 0. {
            return;
        }
        let (offset, velocity) = self
            .scroll
            .as_ref()
            .map_or((delta, 0.), |s| (delta + s.offset, s.velocity));
        let duration = Duration::from_millis(self.layout.options.animation_duration_ms.into());
        self.scroll =
            if offset != 0.0 && duration != Duration::ZERO && self.active_state().is_some() {
                Some(Scroll {
                    motion: Motion::new(
                        Instant::now(),
                        duration,
                        self.layout.options.animation_curve,
                        offset,
                        0.,
                        velocity,
                    ),
                    offset,
                    velocity,
                })
            } else {
                None
            };
    }

    pub fn workspace_changed(&mut self) {
        self.reach.set(None);
        self.overview.pan.clear();
        self.effects = Default::default();
        self.snap_to_target();
    }

    pub fn snap_to_target(&mut self) {
        self.scroll = None;
        self.reflow.clear();
        self.slide = None;
    }

    pub fn animating(&self) -> bool {
        self.effects.active() || self.moving()
    }

    pub(crate) fn moving(&self) -> bool {
        self.scroll.is_some()
            || self.overview.animating()
            || self.reflow.active()
            || self.slide.is_some()
    }

    /// Advance all effects; return whether the seat needs a new hit test.
    pub fn advance(&mut self, at: Instant) -> bool {
        self.effects.advance(at);
        if !self.moving() {
            return false;
        }
        if self.overview.animating() {
            self.overview.advance(at);
            if !self.overview.visible() {
                self.layout.clear_workspace_previews();
            }
        }
        if let Some(scroll) = &mut self.scroll
            && !scroll.sample(at)
        {
            self.scroll = None;
        }
        self.reflow.advance(at);
        self.advance_slide(at);
        self.invalidate_active_layout();
        true
    }

    // Animation samples and live drags change only the seat's stack.
    pub(crate) fn invalidate_active_layout(&mut self) {
        self.invalidate_surface_input();
        self.projection_dirty = true;
        for state in &mut self.outputs.states {
            if self.outputs.active.as_ref() == Some(&state.id) {
                state.frame.invalidate_layout();
                break;
            }
        }
    }

    pub fn geometry_epoch(&self) -> u64 {
        self.geometry_epoch
    }

    pub(crate) fn invalidate_surface_input(&mut self) {
        self.geometry_epoch = self.geometry_epoch.wrapping_add(1);
    }

    pub fn invalidate_layout(&mut self) {
        self.invalidate_surface_input();
        for state in &mut self.outputs.states {
            state.frame.invalidate_layout();
        }
        self.projection_dirty = true;
    }

    pub(crate) fn update_active_reach(
        &self,
        old: Option<WindowGeometry>,
        new: Option<WindowGeometry>,
    ) {
        if let Some(reach) = self.reach.get() {
            self.reach.set(reach.updated(old, new));
        }
    }

    pub fn invalidate_window(
        &mut self,
        id: WindowId,
        old: WindowGeometry,
        new: WindowGeometry,
        was_candidate: bool,
    ) -> Option<&Output> {
        let index = if self.outputs.states.len() == 1 {
            (old != new || self.projection_dirty || was_candidate).then_some(0)
        } else {
            self.window_output_index(id, old != new)
        };
        // A multi-output miss for an unchanged tree has no projection.
        // The caller still refreshes offscreen grabs.
        let active = index.map_or(self.outputs.states.len() <= 1, |i| {
            self.outputs.active.as_ref() == Some(&self.outputs.states[i].id)
        });
        let reach = self.reach.get();
        if active {
            self.invalidate_surface_input();
            if old != new {
                self.update_active_reach(Some(old), Some(new));
            }
        }
        let index = index?;
        if old == new {
            // A child can move without changing the projection. Membership
            // may be ahead of the last draw, so use synced, not candidates.
            let state = &mut self.outputs.states[index];
            let frame = &mut state.frame;
            if frame.membership == MembershipUpdate::Trees
                && let Some(item) = frame.synced.get_mut(&id)
                && !item.queued
            {
                item.queued = true;
                frame.changed.push(id);
            }
            return Some(&state.output);
        }
        let state = &self.outputs.states[index];
        // A background stack has its own cover and viewport, never the
        // seat's overview. Its membership can also be ahead of its last draw.
        let redraw = was_candidate
            || (active && (self.projection_dirty || self.overview.visible()))
            || (!active && state.frame.synced.contains_key(&id))
            || self.enters_view(id, new, state);
        // A shrinking maximum can drop previously synced windows without a draw.
        if !redraw && self.reach.get() == reach {
            return None;
        }
        self.projection_dirty |= active && redraw;
        let state = &mut self.outputs.states[index];
        state.frame.dirty = true;
        if state.frame.membership == MembershipUpdate::Trees {
            state.frame.membership = MembershipUpdate::Geometry;
        }
        redraw.then_some(&state.output)
    }

    fn enters_view(&self, id: WindowId, geometry: WindowGeometry, state: &OutputState) -> bool {
        let stack = self
            .layout
            .stack_for_output(&state.id)
            .expect("bound output stack");
        if let Some(cover) = self.covering_for(stack) {
            return id == cover;
        }
        // Search only columns this window could reach, not the whole layout.
        let view = self.stack_view(&state.id, stack);
        let width = f64::from(state.bounds.size.w) / state.scale;
        let (first, last) = Reach::extent(geometry).columns(stack, state.scale, view, view + width);
        Visible {
            columns: (first, last),
            cover: None,
        }
        .placements(stack, view)
        .any(|(key, rect, _)| {
            key == id
                && geometry
                    .candidate(id, rect.loc, view, state.scale, state.bounds)
                    .is_some()
        })
    }

    pub fn period(&self) -> Duration {
        self.active_state()
            .map_or(self.outputs.detached.1, |s| s.period)
    }

    pub fn set_output(&mut self, output: &Output) {
        self.attach_output(output, true);
    }

    pub fn scale(&self) -> f64 {
        self.active_state()
            .map_or(self.outputs.detached.0, |s| s.scale)
    }

    pub(crate) fn attach_output(&mut self, output: &Output, primary: bool) {
        let id = OutputRegistry::id(output);
        self.outputs.attach(output, &id, primary);
        if self.outputs.active.as_ref() == Some(&id) {
            for overlay in self.overlays_mut() {
                overlay.dirty = true;
            }
            self.layout.bind_output(id);
            self.snap_to_target();
            self.projection_dirty |= !self.layout.stack().is_empty();
            self.invalidate_surface_input();
        } else {
            self.layout.ensure_output(id);
        }
        self.layers.output_changed(output);
        self.arrange_layers_for(output);
    }

    pub(crate) fn render_geometry(
        &self,
        output: &Output,
    ) -> Option<(f64, Rectangle<i32, Physical>)> {
        self.outputs
            .get(output)
            .map(|state| (state.scale, state.bounds))
    }

    pub(crate) fn scale_for(&self, output: &Output) -> Option<f64> {
        self.outputs.get(output).map(|state| state.scale)
    }

    pub(super) fn active_state(&self) -> Option<&OutputState> {
        self.outputs.active()
    }

    pub fn bounds(&self) -> Option<Rectangle<i32, Logical>> {
        let state = self.active_state()?;
        Some(Rectangle::from_size(
            state
                .bounds
                .size
                .to_f64()
                .to_logical(state.scale)
                .to_i32_ceil(),
        ))
    }

    pub fn output(&self) -> Option<&Output> {
        self.active_state().map(|s| &s.output)
    }

    pub(crate) fn outputs(&self) -> impl Iterator<Item = &Output> {
        self.outputs.states.iter().map(|state| &state.output)
    }

    pub(crate) fn output_ids(&self) -> impl Iterator<Item = &OutputId> {
        self.outputs.states.iter().map(|state| &state.id)
    }

    pub(crate) fn primary_output_id(&self) -> Option<&OutputId> {
        self.outputs.primary.as_ref()
    }

    pub(crate) fn primary_output(&self) -> Option<&Output> {
        let id = self.primary_output_id()?;
        self.outputs
            .states
            .iter()
            .find(|state| &state.id == id)
            .map(|state| &state.output)
    }

    pub(crate) fn is_active_output(&self, output: &Output) -> bool {
        self.outputs.is_active(output)
    }

    pub(crate) fn output_id(&self, output: &Output) -> Option<&OutputId> {
        self.outputs.get(output).map(|state| &state.id)
    }

    pub fn physical_size(&self) -> Option<smithay::utils::Size<i32, Physical>> {
        Some(self.active_state()?.bounds.size)
    }

    fn covering_for(&self, stack: &WorkspaceStack) -> Option<WindowId> {
        stack
            .focused_window()
            .filter(|&id| self.windows.covers_output(id))
    }

    pub(crate) fn covering(&self) -> Option<WindowId> {
        self.layout
            .focused_window()
            .filter(|&id| self.windows.covers_output(id))
    }

    pub(crate) fn visible_cover_area(&self, id: WindowId) -> Option<Rectangle<f64, Logical>> {
        self.outputs.states.iter().find_map(|state| {
            let stack = self.layout.stack_for_output(&state.id)?;
            (stack.focused_window() == Some(id)).then(|| self.cover_area(id, state, stack))
        })
    }

    fn cover_area(
        &self,
        id: WindowId,
        state: &OutputState,
        stack: &WorkspaceStack,
    ) -> Rectangle<f64, Logical> {
        if self.windows.fullscreen(id) {
            Rectangle::from_size(state.bounds.size.to_f64().to_logical(state.scale))
        } else {
            stack.work_area()
        }
    }

    fn cover_rect(&self, id: WindowId) -> Rectangle<f64, Logical> {
        self.cover_rect_for(
            id,
            self.active_state().expect("configured output"),
            self.layout.stack(),
        )
    }

    pub fn callback_windows(&self, output: &Output) -> impl Iterator<Item = &Window> {
        self.outputs
            .get(output)
            .into_iter()
            .flat_map(|state| &state.frame.candidates)
            .map(|item| self.windows.get(item.id))
    }

    pub fn take_feedback_windows(&mut self, output: &Output) -> impl Iterator<Item = &Window> {
        let windows = &self.windows;
        self.outputs
            .states
            .iter_mut()
            .find(|s| &s.output == output)
            .into_iter()
            .flat_map(|state| {
                let frame = &mut state.frame;
                // A failed submission can be rebuilt before feedback runs.
                // Retire old scanout owners once, not on every stable frame.
                frame
                    .candidates
                    .iter()
                    .map(|item| item.id)
                    .chain(frame.departed.drain(..))
            })
            .map(|id| windows.get(id))
    }

    pub(crate) fn period_for(&self, output: &Output) -> Duration {
        self.outputs
            .get(output)
            .map_or_else(|| self.period(), |state| state.period)
    }

    fn visible_for(
        &self,
        min: f64,
        max: f64,
        state: &OutputState,
        stack: &WorkspaceStack,
    ) -> Visible {
        if let Some(id) = self.covering_for(stack) {
            return Visible {
                columns: (0, 0),
                cover: Some((id, self.cover_rect_for(id, state, stack))),
            };
        }
        // Input, membership and drawing share the same active workspace.
        // Background stacks do not own the seat's cached horizontal extent.
        let active = self.outputs.active.as_ref() == Some(&state.id);
        let reach = if let Some(reach) = self.reach.get().filter(|_| active) {
            reach
        } else {
            let mut reach = Reach::default();
            for id in stack.ids() {
                reach.include(self.windows.projected_window(id).geometry);
            }
            if active {
                self.reach.set(Some(reach));
            }
            reach
        };
        Visible {
            columns: if active && self.reflow.active() {
                let extra = self.reflow.horizontal_reach();
                reach.columns(stack, state.scale, min - extra, max + extra)
            } else {
                reach.columns(stack, state.scale, min, max)
            },
            cover: None,
        }
    }

    fn cover_rect_for(
        &self,
        id: WindowId,
        state: &OutputState,
        stack: &WorkspaceStack,
    ) -> Rectangle<f64, Logical> {
        let area = self.cover_area(id, state, stack);
        let size = area.size;
        let visual = self
            .windows
            .projected_window(id)
            .geometry
            .visual
            .size
            .to_f64();
        Rectangle::new(
            (
                self.stack_view(&state.id, stack)
                    + area.loc.x
                    + ((size.w - visual.w) * 0.5).max(0.),
                area.loc.y + ((size.h - visual.h) * 0.5).max(0.),
            )
                .into(),
            size,
        )
    }

    // An implicit grab keeps its original recipient even after it scrolls
    // out of view. Only fall back to layout when no current projection exists.
    pub fn surface_mapping(&self, surface: &WlSurface) -> Option<SurfaceMapping> {
        self.grab_mapping(surface, None)
    }

    // Called after sync_outputs. Only outputs with synchronized membership
    // can inhibit idle, regardless of which frame is still on screen.
    pub(crate) fn surface_visible_on(
        &self,
        surface: &WlSurface,
        enabled: impl Fn(&Output) -> bool,
    ) -> bool {
        let root = crate::window::tree_root(surface);
        let Some(id) = self.windows.id_for_surface(&root) else {
            let Some((panel, output)) = self.layers.visible_panel(&root) else {
                return false;
            };
            let state = self.outputs.get(output).expect("registered layer output");
            if !enabled(output) {
                return false;
            }
            let overview =
                self.outputs.active.as_ref() == Some(&state.id) && self.overview.visible();
            let projected = overview && panel.projected_in_overview();
            return panel
                .trees(state.scale, |tree, origin| {
                    if panel.tree_style(tree).1 == 0. {
                        return None;
                    }
                    if projected {
                        return self.workspace_cards().find_map(|card| {
                            let origin = card.origin(origin);
                            surfaces::find_tree(
                                tree,
                                origin,
                                state.scale * card.zoom,
                                |s, _, area, _| {
                                    if s != surface {
                                        return None;
                                    }
                                    Projection::visible_pixels(
                                        card.rect,
                                        card.radius.into(),
                                        card.visible.intersection(area)?,
                                    )
                                },
                            )
                        });
                    }
                    surfaces::find_tree(tree, origin, state.scale, |s, _, area, _| {
                        (s == surface && state.bounds.overlaps(area)).then_some(())
                    })
                })
                .is_some();
        };
        let (window, policy, status) = self.windows.render_window(id);
        if policy.opacity == 0. {
            return false;
        }
        self.outputs.states.iter().any(|state| {
            let Some(item) = state.frame.synced.get(&id) else {
                return false;
            };
            if item.departing {
                return false;
            }
            if !enabled(&state.output) {
                return false;
            }
            let visible = |s: &WlSurface,
                           _: &smithay::wayland::compositor::SurfaceData,
                           area: Rectangle<i32, Physical>,
                           _: Size<f64, Physical>| {
                (s == surface && item.clip.overlaps(area)).then_some(())
            };
            let overview =
                self.outputs.active.as_ref() == Some(&state.id) && self.overview.visible();
            let radius = f64::from(status.corner_radius * item.scale as f32);
            if !overview && radius == 0. && !policy.clip_to_geometry {
                return surfaces::find(window, item.origin, item.scale, visible).is_some();
            }
            // Popups are separate trees, outside the toplevel mask. Overview
            // hides them and clips every preview, even for undecorated clients.
            trees(window, item.origin, item.scale, |tree, origin| {
                if tree != root.as_ref() {
                    if overview {
                        return None;
                    }
                    return surfaces::find_tree(tree, origin, item.scale, visible);
                }
                let visual = self
                    .windows
                    .projected_window(id)
                    .geometry
                    .visual_at(origin, item.scale);
                let clip = visual.intersection(item.clip)?;
                surfaces::find_tree(tree, origin, item.scale, |s, _, area, _| {
                    if s != surface {
                        return None;
                    }
                    Projection::visible_pixels(visual, radius, clip.intersection(area)?)
                })
            })
            .is_some()
        })
    }

    pub(crate) fn grab_mapping(
        &self,
        surface: &WlSurface,
        previous: Option<SurfaceMapping>,
    ) -> Option<SurfaceMapping> {
        let state = self.active_state()?;
        let scale = state.scale;
        let root = crate::window::tree_root(surface);
        let Some(id) = self.windows.id_for_surface(&root) else {
            if self
                .input_popup_role()
                .is_some_and(|role| role.wl_surface() == root.as_ref())
            {
                return self.input_popup_mapping(surface);
            }
            return self.panel_mapping(surface, &root, previous);
        };
        let cached = (!self.projection_dirty)
            .then(|| state.frame.candidates.iter().find(|p| p.id == id))
            .flatten();
        let origin = match cached {
            Some(p) => p.origin,
            None => {
                let stack = self.layout.stack();
                let view = self.stack_view(&state.id, stack);
                let anchor = match self.covering() {
                    Some(cover) if cover == id => Some(self.cover_rect(id).loc),
                    Some(_) => None,
                    None => stack.projected_anchor(id, view),
                };
                let Some(anchor) = anchor else {
                    // Keep a live press paired while its workspace is hidden.
                    return previous.filter(|_| self.windows.mapped(id));
                };
                self.windows.projected_window(id).geometry.root(
                    anchor + self.displacement(id) - Point::from((view, 0.)),
                    scale,
                )
            }
        };
        surfaces::find(self.windows.get(id), origin, scale, |s, _, area, dst| {
            (s == surface).then(|| SurfaceMapping::new(area, dst, scale))
        })
    }

    pub(crate) fn affects_frame(&self, id: WindowId) -> bool {
        self.active_state().is_some() && (self.projection_dirty || self.windows.is_candidate(id))
    }

    // A transfer invalidates both ends and already schedules the old image's
    // removal. Subsequent content belongs to the current stack, even if the
    // old output still has a candidate while waiting for a flip.
    fn window_output_index(&self, id: WindowId, geometry_changed: bool) -> Option<usize> {
        let states = &self.outputs.states;
        let mut pending = false;
        for (index, state) in states.iter().enumerate() {
            // Geometry can change overlap, but only layout can move a window
            // to another stack. A positive hit still identifies its owner.
            pending |= state.frame.membership != MembershipUpdate::Trees;
            if state.frame.membership != MembershipUpdate::Layout
                && state.frame.synced.contains_key(&id)
            {
                return Some(index);
            }
        }
        if !pending && !geometry_changed {
            return None;
        }
        // Geometry can bring an unsynced window into view. A pending update
        // on a different output alone cannot make a hidden window visible.
        let owner = self.layout.output_for_window(id)?;
        states.iter().position(|s| {
            &s.id == owner && (geometry_changed || s.frame.membership != MembershipUpdate::Trees)
        })
    }

    pub(crate) fn tab_indicator_owner(&self, id: WindowId) -> Option<WindowId> {
        let owner = self.layout.tab_indicator_owner(id)?;
        self.windows.status(owner).allows_tabs().then_some(owner)
    }

    pub(crate) fn window_redraw_output(&self, id: WindowId) -> Option<&Output> {
        if let [only] = self.outputs.states.as_slice() {
            return self.affects_frame(id).then_some(&only.output);
        }
        let index = self.window_output_index(id, false)?;
        Some(&self.outputs.states[index].output)
    }

    // During a handoff the destination may already have drawn a window that
    // the source is retiring. Restore those marks in one pass over other outputs.
    fn restore_candidates(&self) {
        for item in self.outputs.states.iter().flat_map(|s| &s.frame.candidates) {
            self.windows.projected_window(item.id).mark_candidate();
        }
    }

    fn for_each_projection(&self, state: &OutputState, mut visit: impl FnMut(Projection)) {
        if self.outputs.active.as_ref() == Some(&state.id) && self.overview.visible() {
            self.for_each_preview(visit);
            return;
        }
        if self.outputs.active.as_ref() == Some(&state.id) && self.interactive_drag.is_some() {
            self.interactive_move_projection(state, &mut visit);
            return;
        }
        self.desktop_projection(state, &mut visit);
        if self.outputs.is_active(&state.output)
            && let Some(slide) = &self.slide
        {
            slide.project(self, state, |_, item| visit(item));
        }
    }

    fn desktop_projection(&self, state: &OutputState, mut visit: impl FnMut(Projection)) {
        let stack = self
            .layout
            .stack_for_output(&state.id)
            .expect("bound output stack");
        let view = self.stack_view(&state.id, stack);
        let right = view + f64::from(state.bounds.size.w) / state.scale;
        for (id, rect, tabs) in self
            .visible_for(view, right, state, stack)
            .placements(stack, view)
        {
            let entry = self.windows.projected_window(id);
            let offset = if self.outputs.active.as_ref() == Some(&state.id) {
                self.displacement(id)
            } else {
                Point::default()
            };
            if let Some(mut item) =
                entry
                    .geometry
                    .candidate(id, rect.loc + offset, view, state.scale, state.bounds)
            {
                item.tab_location = tabs.map(|column| (0, column));
                visit(item);
            }
        }
    }

    fn interactive_move_projection(&self, state: &OutputState, mut visit: impl FnMut(Projection)) {
        let stack = self
            .layout
            .stack_for_output(&state.id)
            .expect("bound output stack");
        let view = self.stack_view(&state.id, stack);
        let right = view + f64::from(state.bounds.size.w) / state.scale;
        let drag = self.interactive_drag.expect("interactive move");
        if self.windows.mapped(drag.id) {
            let geometry = self.windows.projected_window(drag.id).geometry;
            if let Some(mut item) = geometry.candidate(
                drag.id,
                drag.point - drag.offset,
                0.,
                state.scale,
                state.bounds,
            ) {
                item.dragging = true;
                visit(item);
            }
        }
        for (id, rect, tabs) in self
            .visible_for(view, right, state, stack)
            .placements(stack, view)
            .filter(|(id, _, _)| *id != drag.id)
        {
            let entry = self.windows.projected_window(id);
            if let Some(mut item) =
                entry
                    .geometry
                    .candidate(id, rect.loc, view, state.scale, state.bounds)
            {
                item.tab_location = tabs.map(|column| (0, column));
                visit(item);
            }
        }
    }

    pub(crate) fn render_candidates_for(
        &mut self,
        output: &Output,
    ) -> impl Iterator<Item = Placement<'_>> {
        let index = self
            .outputs
            .states
            .iter()
            .position(|state| &state.output == output)
            .expect("registered output");
        let state = &mut self.outputs.states[index];
        let active = self.outputs.active.as_ref() == Some(&state.id);
        let frame = &mut state.frame;
        if frame.dirty {
            let mut candidates = std::mem::take(&mut frame.candidates);
            let mut departed = std::mem::take(&mut frame.departed);
            // Reuse the candidate bit for this set difference. No other draw
            // or callback can observe it until the other outputs are restored.
            departed.extend(candidates.drain(..).map(|item| item.id));
            for &id in &departed {
                self.windows.clear_candidate(id);
            }
            self.for_each_projection(&self.outputs.states[index], |item| {
                self.windows.projected_window(item.id).mark_candidate();
                candidates.push(item);
            });
            departed.retain(|&id| !self.windows.is_candidate(id));
            if !departed.is_empty() {
                self.restore_candidates();
            }
            let state = &mut self.outputs.states[index];
            state.frame.departed = departed;
            state.frame.candidates = candidates;
            state.frame.dirty = false;
            if active {
                self.projection_dirty = false;
            }
        }
        let state = &self.outputs.states[index];
        let bounds = state.bounds;
        let windows = &self.windows;
        let stack = self
            .layout
            .stack_for_output(&state.id)
            .expect("bound output stack");
        let focused = stack.focused_window();
        let effects = &self.effects;
        let tab_position = self.layout.options.tab_indicator.map(|s| s.position);
        let workspace_scale = state.scale * self.overview.scale();
        state.frame.candidates.iter().map(move |item| {
            let (window, policy, status) = windows.render_window(item.id);
            let tabs = item
                .tab_location
                .filter(|_| status.allows_tabs())
                .and_then(|(row, column)| {
                    let position = tab_position?;
                    let mut visual = item.visual;
                    visual.loc -= item.viewport.unwrap_or(bounds).loc;
                    // A covering client can be fitted below the workspace zoom.
                    let scale = if item.viewport.is_some() {
                        workspace_scale
                    } else {
                        item.scale
                    };
                    stack.projected_tabs(row, column, item.id, position, (scale, visual))
                })
                .map(|group| (group, windows));
            Placement {
                tabs,
                window,
                scale: item.scale,
                dragging: item.dragging,
                clip: item.clip(bounds),
                viewport: item.viewport.unwrap_or(bounds),
                policy,
                focused: active && focused == Some(item.id),
                opening: effects.opening(item.id),
                emphasis: effects.emphasis(item.id),
                urgent: status.urgent,
                corner_radius: status.corner_radius,
                origin: item.origin,
                bounds: item.visual,
            }
        })
    }

    // A cursor over an occluding window, a layer or an overview thumbnail
    // doesn't belong to the captured application.
    pub(crate) fn capture_cursor(
        &self,
        id: WindowId,
        position: Point<f64, Logical>,
    ) -> Option<Point<f64, Logical>> {
        if self.hit(position)?.target != Some(Target::Window(id)) {
            return None;
        }
        let state = self.active_state()?;
        let item = state.frame.candidates.iter().find(|item| item.id == id)?;
        Some(position - item.visual.loc.to_f64().to_logical(state.scale))
    }

    pub fn hit(&self, position: Point<f64, Logical>) -> Option<Hit> {
        let state = self.active_state()?;
        if !state
            .bounds
            .to_f64()
            .contains(position.to_physical(state.scale))
        {
            return None;
        }
        let upper = self
            .input_popup_hit(position)
            .or_else(|| self.panel_hit(true, position));
        if upper.is_some() {
            return upper;
        }
        if self.overview.visible() {
            let launcher = self.overview.launcher.as_ref()?;
            let hit = self.panel_hit(false, position)?;
            // Keep the normal lower-layer order and the preview's rounded
            // hit boundary. A launcher never intercepts a preview selection.
            return (matches!(&hit.target, Some(Target::Layer(root)) if root == launcher)
                && self.overview_hit(position).is_none())
            .then_some(hit);
        }
        self.window_hit(state, position)
            .or_else(|| self.panel_hit(false, position))
    }

    fn window_hit(&self, state: &OutputState, position: Point<f64, Logical>) -> Option<Hit> {
        let scale = state.scale;
        if !self.projection_dirty {
            return state
                .frame
                .candidates
                .iter()
                .filter(|item| !item.departing)
                .find_map(|item| item.hit(&self.windows, position, scale));
        }
        // Input can precede the next render. Query the new positions lazily
        // without changing the previous frame's callback eligibility.
        let stack = self.layout.stack();
        let view = self.stack_view(&state.id, stack);
        let point = view + position.x;
        self.visible_for(point, point, state, stack)
            .placements(stack, view)
            .find_map(|(id, rect, _)| {
                let entry = self.windows.projected_window(id);
                entry
                    .geometry
                    .project(
                        id,
                        rect.loc + self.displacement(id),
                        view,
                        scale,
                        (position.x, position.x),
                    )?
                    .hit(&self.windows, position, scale)
            })
    }

    pub fn sync_outputs(&mut self) {
        self.sync_input_popup();
        for index in 0..self.outputs.states.len() {
            let update = std::mem::take(&mut self.outputs.states[index].frame.membership);
            let state = &self.outputs.states[index];
            let output = &state.output;
            let active = self.outputs.active.as_ref() == Some(&state.id);
            let overview = active && self.overview.visible();
            if !self.layers.is_empty() {
                self.layers.sync(
                    output,
                    state.bounds,
                    state.scale,
                    !overview && self.fullscreen_on(&state.id),
                );
            }
            if active {
                for overlay in self.cursor.iter_mut().chain(&mut self.icon) {
                    overlay.sync(output, state.bounds, state.scale);
                }
            }
            if update != MembershipUpdate::Trees {
                self.sync_output_for(index, update == MembershipUpdate::Layout, overview);
            } else if !state.frame.changed.is_empty() {
                let state = &mut self.outputs.states[index];
                let output = &state.output;
                let frame = &mut state.frame;
                for id in frame.changed.drain(..) {
                    if let Some(item) = frame.synced.get_mut(&id) {
                        item.queued = false;
                        item.sync(self.windows.get(id), output, state.scale, overview);
                    }
                }
            }
        }
    }

    fn sync_output_for(&mut self, index: usize, all: bool, overview: bool) {
        let frame = &mut self.outputs.states[index].frame;
        frame.changed.clear();
        frame.epoch = !frame.epoch;
        let epoch = frame.epoch;
        let mut synced = std::mem::take(&mut frame.synced);
        let state = &self.outputs.states[index];
        let (output, bounds) = (&state.output, state.bounds);
        let mut sync = |item: &Projection| {
            let overlap = Overlap {
                epoch,
                queued: false,
                departing: item.departing,
                origin: item.origin,
                scale: item.scale,
                clip: item.clip(bounds).unwrap_or(bounds),
            };
            overlap.sync(self.windows.get(item.id), output, state.scale, overview);
            synced.insert(item.id, overlap);
        };
        if state.frame.dirty {
            self.for_each_projection(state, |item| sync(&item));
        } else {
            state.frame.candidates.iter().for_each(sync);
        }
        synced.retain(|&window_id, item| {
            if item.epoch == epoch {
                return true;
            }
            self.windows
                .get(window_id)
                .with_surfaces(|surface, _| output.leave(surface));
            false
        });
        if all {
            output.cleanup();
        }
        self.outputs.states[index].frame.synced = synced;
    }

    pub fn leave(&mut self, id: WindowId) {
        self.forget_effects(id);
        if let Some(slide) = &mut self.slide {
            slide.forget(id);
        }
        for state in &mut self.outputs.states {
            let frame = &mut state.frame;
            frame.candidates.retain(|item| item.id != id);
            frame.departed.retain(|item| *item != id);
            if frame.synced.remove(&id).is_some() {
                self.windows
                    .get(id)
                    .with_surfaces(|surface, _| state.output.leave(surface));
            }
        }
    }

    pub fn remove_output(&mut self, output: &Output) {
        let active = self.outputs.is_active(output);
        let Some(state) = self.outputs.remove(output) else {
            return;
        };
        let id = state.id;
        if active {
            self.overview.reset();
            self.layout.clear_workspace_previews();
            self.leave_seat_output(output);
            self.workspace_changed();
        }
        self.layout.remove_output(&id, self.outputs.active.as_ref());
        self.layers.close(output);
        if !state.frame.candidates.is_empty() {
            for item in &state.frame.candidates {
                self.windows.clear_candidate(item.id);
            }
            self.restore_candidates();
        }
        for window_id in state.frame.synced.into_keys() {
            self.windows
                .get(window_id)
                .with_surfaces(|surface, _| output.leave(surface));
        }
        output.cleanup();
        self.reach.set(None);
        self.invalidate_layout();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::output::{Mode, PhysicalProperties, Scale, Subpixel};
    use smithay::utils::Transform;

    fn output(name: &str) -> Output {
        let output = Output::new(
            name.to_owned(),
            PhysicalProperties {
                size: (300, 200).into(),
                subpixel: Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
                serial_number: String::new(),
            },
        );
        output.change_current_state(
            Some(Mode {
                size: (1000, 1500).into(),
                refresh: 50_000,
            }),
            Some(Transform::_90),
            Some(Scale::Fractional(1.25)),
            None,
        );
        output
    }

    #[test]
    fn output_identity_follows_the_name_across_recreation() {
        let mut scene = Scene::default();
        scene.set_output(&output("DP-1"));
        let id = scene.active_state().unwrap().id.clone();
        scene.set_output(&output("DP-1"));
        assert_eq!(scene.active_state().unwrap().id, id);
        assert_eq!(scene.outputs.states.len(), 1);
        scene.set_output(&output("DP-2"));
        assert_eq!(scene.active_state().unwrap().id, id);
        assert_ne!(scene.primary_output(), scene.output());
        assert_eq!(scene.outputs.states.len(), 2);
    }

    #[test]
    fn active_switch_preserves_the_other_output_state() {
        let mut scene = Scene::default();
        let first = output("DP-1");
        let second = output("DP-2");
        scene.set_output(&first);
        let first_id = scene.active_state().unwrap().id.clone();
        let first_period = scene.active_state().unwrap().period;
        scene.attach_output(&second, false);
        scene.activate_output(&OutputRegistry::id(&second));
        assert_eq!(scene.primary_output(), Some(&first));
        assert_eq!(
            scene.active_state().unwrap().id,
            OutputRegistry::id(&second)
        );
        let retained = scene
            .outputs
            .states
            .iter()
            .find(|state| state.id == first_id)
            .unwrap();
        assert_eq!(retained.output, first);
        assert_eq!(retained.period, first_period);
    }

    #[test]
    fn primary_switch_keeps_mapped_layout_in_reachable_stack() {
        let mut scene = Scene::default();
        let first = output("DP-1");
        let second = output("DP-2");
        let window = WindowId::from_raw(1);
        scene.set_output(&first);
        scene.layout.insert_window(window, Default::default());
        scene.set_output(&second);
        assert_eq!(scene.output(), Some(&first));
        assert_eq!(scene.primary_output(), Some(&second));
        assert_eq!(scene.layout.focused_window(), Some(window));
        assert!(scene.layout.geometry(window).is_some());
        scene.activate_output(&OutputRegistry::id(&second));
        assert_eq!(scene.layout.focused_window(), None);
        scene.remove_output(&first);
        assert_eq!(scene.layout.focused_window(), Some(window));
    }

    #[test]
    fn removing_an_inactive_output_keeps_the_active_output() {
        let mut scene = Scene::default();
        let first = output("DP-1");
        let second = output("DP-2");
        scene.set_output(&first);
        scene.attach_output(&second, false);
        scene.activate_output(&OutputRegistry::id(&second));
        scene.remove_output(&first);
        assert_eq!(scene.output(), Some(&second));
        assert_eq!(scene.outputs.states.len(), 1);
    }

    #[test]
    fn secondary_attachment_is_empty_and_removal_does_not_reset_primary() {
        let mut scene = Scene::default();
        let first = output("DP-1");
        let second = output("DP-2");
        let window = WindowId::from_raw(1);
        scene.set_output(&first);
        scene.layout.insert_window(window, Default::default());
        scene.attach_output(&second, false);
        assert_eq!(scene.layout.focused_window(), Some(window));
        assert!(
            scene
                .layout
                .stack_for_output(&OutputRegistry::id(&second))
                .unwrap()
                .focused_window()
                .is_none()
        );
        scene.remove_output(&second);
        assert_eq!(scene.layout.focused_window(), Some(window));
        scene.attach_output(&second, false);
        assert!(
            scene
                .layout
                .stack_for_output(&OutputRegistry::id(&second))
                .unwrap()
                .focused_window()
                .is_none()
        );
    }

    #[test]
    fn crossing_uses_local_coordinates_negative_origins_and_fractional_seams() {
        let mut scene = Scene::default();
        let left = output("DP-1");
        let right = output("DP-2");
        left.change_current_state(
            None,
            None,
            Some(Scale::Fractional(1.75)),
            Some((-858, 40).into()),
        );
        scene.set_output(&left);
        scene.attach_output(&right, false);
        let next = scene
            .resolve_output(&crate::operation::OutputTarget::parse("right").unwrap())
            .unwrap();
        assert_eq!(scene.connector_id("dp-2"), Some(next.clone()));
        assert_eq!(scene.connector_id("right"), None);
        assert_eq!(
            scene.resolve_output(&crate::operation::OutputTarget::parse("next").unwrap()),
            Some(next.clone())
        );
        assert_eq!(
            scene.resolve_output(&crate::operation::OutputTarget::parse("left").unwrap()),
            None
        );
        let width = 1500. / 1.75;
        let (id, local) = scene.pointer_destination((width + 0.25, 150.).into());
        assert_eq!(id.as_ref(), Some(&next));
        assert_eq!(local, (0.25, 190.).into());
        scene.activate_output(&next);
        assert_eq!(
            scene.pointer_destination((-0.25, 190.).into()),
            (
                scene.resolve_output(&crate::operation::OutputTarget::parse("DP-1").unwrap()),
                (width - 0.25, 150.).into()
            )
        );
        assert_eq!(
            scene.pointer_destination((-0.25, 10.).into()),
            (None, (0., 10.).into())
        );
    }

    #[test]
    fn overview_reclamps_pan_after_columns_disappear() {
        let mut scene = Scene::default();
        scene.set_output(&output("DP-1"));
        let id = WindowId::from_raw;
        for n in 1..=6 {
            scene.layout.insert_window(id(n), Default::default());
        }
        let ws = scene.layout.active_workspace_id();
        assert!(scene.pan_overview(ws, -1e6));
        for n in 1..=4 {
            scene.layout.remove_window(id(n));
        }
        let center = (600., 400.).into();
        let drop = scene.overview_drop(center).unwrap();
        assert!(
            matches!(drop.target, crate::layout::DropTarget::Row(_, window, _) if window == id(5))
        );
        let marker = drop.marker.unwrap();
        assert!(scene.pan_overview(ws, 10.));
        let moved = scene.overview_drop(center).unwrap().marker.unwrap();
        assert!(moved.loc.x < marker.loc.x);
    }

    #[test]
    fn overview_press_and_drop_share_the_rounded_strip_edges() {
        use crate::layout::DropTarget;
        let mut scene = Scene::default();
        scene.set_output(&output("DP-1"));
        let ws = scene.layout.active_workspace_id();
        // The strip moves 1.375 physical pixels, rendered as one pixel.
        for (offset, inside, outside) in [(0.00125, 1.1, 0.9), (-0.00125, 998.9, 999.)] {
            scene.overview.offset_y = offset;
            let point = (600., inside / 1.25).into();
            assert_eq!(scene.overview_workspace(point), Some(ws));
            assert_eq!(
                scene.overview_drop(point).unwrap().target,
                DropTarget::Column(ws, None)
            );
            let point = (600., outside / 1.25).into();
            assert_eq!(scene.overview_workspace(point), None);
            let gap = if offset > 0. {
                DropTarget::Above(ws)
            } else {
                DropTarget::Below(ws)
            };
            assert_eq!(scene.overview_drop(point).unwrap().target, gap);
        }
    }

    #[test]
    fn floating_preview_only_marks_workspace_gaps() {
        let mut scene = Scene::default();
        scene.set_output(&output("DP-1"));
        let id = WindowId::from_raw;
        scene.layout.insert_window(id(1), Default::default());
        scene
            .layout
            .insert_floating(id(2), Default::default(), (300., 200.).into(), id(1));
        let point = (600., 400.).into();
        scene.overview.drag = Some(crate::overview::Drag {
            id: id(2),
            point,
            offset: Point::default(),
            scale: 1.,
        });
        let drop = scene.overview_drop(point).unwrap();
        assert!(drop.marker.is_none());
        assert_eq!(drop.local, point);
        scene.overview.offset_y = -0.5;
        let gap = scene.overview_drop(point).unwrap();
        assert!(gap.marker.unwrap().contains(point));
        assert_eq!(gap.offset_y, 0.);
    }

    #[test]
    fn output_geometry_and_timing_follow_attachment() {
        let mut scene = Scene::default();
        assert!(scene.output().is_none());
        assert!(scene.bounds().is_none());
        assert!(scene.physical_size().is_none());
        let output = output("DP-1");
        scene.set_output(&output);
        assert_eq!(scene.output(), Some(&output));
        assert_eq!(scene.physical_size(), Some((1500, 1000).into()));
        assert_eq!(
            scene.bounds(),
            Some(Rectangle::from_size((1200, 800).into()))
        );
        assert_eq!(scene.scale(), 1.25);
        assert_eq!(scene.period(), Duration::from_millis(20));
        scene.remove_output(&output);
        assert!(scene.output().is_none());
        assert!(scene.bounds().is_none());
        assert_eq!(scene.scale(), 1.25);
        assert_eq!(scene.period(), Duration::from_millis(20));
    }

    #[test]
    fn offscreen_motion_invalidates_grabs_without_a_frame_or_output() {
        let mut scene = Scene::default();
        let id = WindowId::from_raw(1);
        let geometry = WindowGeometry {
            visual: Rectangle::from_size((300, 200).into()),
            bounds: Rectangle::new((-50, 0).into(), (400, 200).into()),
        };
        scene.reach.set(Some(Reach::extent(geometry)));
        let epoch = scene.geometry_epoch();
        scene.invalidate_window(id, geometry, geometry, false);
        assert_ne!(scene.geometry_epoch(), epoch);
        assert!(!scene.affects_frame(id));
        assert!(!scene.projection_dirty);
        let mut wider = geometry;
        wider.bounds.size.w += 200;
        scene.invalidate_window(id, geometry, wider, false);
        assert_eq!(scene.reach.get().unwrap().right, 550.);
        scene.invalidate_window(id, wider, geometry, false);
        assert!(scene.reach.get().is_none());
        scene.invalidate_layout();
        assert!(!scene.affects_frame(id));
    }

    #[test]
    fn centered_columns_share_a_pixel_edge_across_zero() {
        let mut layout = LayoutState::centered_fixture();
        layout.options.gaps = 0;
        layout.options.default_column_width = Some(crate::layout::Width::Fixed(401.));
        let size = (800., 600.).into();
        let id = WindowId::from_raw;
        layout.set_viewport(size);
        for n in 1..=2 {
            layout.insert_window(id(n), Default::default());
        }
        for (scale, edge) in [(1., 200), (1.25, 250)] {
            layout.set_output_geometry(size, Rectangle::from_size(size), scale);
            let view = layout.stack().projected_view_x(0.);
            let project = |n| {
                let rect = Rectangle::from_size(layout.target_size(id(n)).unwrap());
                let geometry = WindowGeometry {
                    visual: rect,
                    bounds: rect,
                };
                let anchor = layout.geometry(id(n)).unwrap().loc;
                geometry
                    .project(id(n), anchor, view, scale, (0., 800.))
                    .unwrap()
                    .visual
            };
            let left = project(1);
            let right = project(2);
            assert_eq!(right.loc.x, edge);
            assert_eq!(left.loc.x + left.size.w, right.loc.x);
        }
    }

    #[test]
    fn fractional_decoration_offsets_preserve_tiled_gaps_and_hit_edges() {
        let scale = 1.25;
        let size = (1200., 800.).into();
        let id = WindowId::from_raw;
        let mut layout = LayoutState::default();
        layout.options.default_column_width = Some(crate::layout::Width::Fixed(401.));
        layout.set_output_geometry(size, Rectangle::from_size(size), scale);
        for n in 1..=2 {
            layout.insert_window(id(n), Default::default());
        }
        for (gaps, pixels) in [(0, 0), (1, 1), (2, 3)] {
            let mut options = layout.options.clone();
            options.gaps = gaps;
            layout.reload_options(options);
            let project = |n, offset| {
                let request = layout.target_size(id(n)).unwrap();
                let geometry = WindowGeometry {
                    visual: Rectangle::new((offset, 1).into(), request),
                    bounds: Rectangle::from_size((410, 800).into()),
                };
                let anchor = layout.geometry(id(n)).unwrap().loc;
                geometry
                    .project(id(n), anchor, -8.8, scale, (0., 1200.))
                    .unwrap()
            };
            let first = project(1, 1);
            let second = project(2, 2);
            let end = first.visual.loc.x + first.visual.size.w;
            assert_eq!(first.visual.size.w, 501);
            assert_eq!(second.visual.loc.x - end, pixels);
            let point = (f64::from(end) + 0.5, 100.).into();
            assert!(!first.accepts_root(point, 4.5, true));
            assert_eq!(second.accepts_root(point, 4.5, true), gaps == 0);
        }
    }

    #[test]
    fn popup_extents_and_fractional_padding_do_not_expand_the_root_mask() {
        let geometry = WindowGeometry {
            visual: Rectangle::new((4, 4).into(), (80, 40).into()),
            bounds: Rectangle::new((-10, -10).into(), (150, 100).into()),
        };
        let id = WindowId::from_raw(1);
        let anchor = (20., 20.).into();
        let cached = geometry
            .candidate(
                id,
                anchor,
                0.,
                1.25,
                Rectangle::from_size((200, 200).into()),
            )
            .unwrap();
        let fresh = geometry.project(id, anchor, 0., 1.25, (20., 20.)).unwrap();
        for item in [cached, fresh] {
            assert_eq!(
                item.visual,
                Rectangle::new((25, 25).into(), (100, 50).into())
            );
            assert!(!item.accepts_root((26., 26.).into(), 10., false));
            assert!(item.accepts_root((35., 26.).into(), 10., false));
            assert!(!item.accepts_root((24., 30.).into(), 0., true));
            assert!(item.accepts_root((24., 30.).into(), 0., false));
        }
    }

    #[test]
    fn only_crossing_the_scaled_view_requires_a_new_projection_for_a_distant_window() {
        let visual = Rectangle::new((20, 0).into(), (600, 400).into());
        let plain = WindowGeometry {
            visual,
            bounds: visual,
        };
        let mut wider = plain;
        wider.bounds.size.w += 50;
        for (id, x) in [(2, 1438), (8, -850)] {
            let mut scene = Scene {
                layout: LayoutState::centered_fixture(),
                ..Scene::default()
            };
            scene.set_output(&output("DP-1"));
            for id in 1..=9 {
                scene
                    .layout
                    .insert_window(WindowId::from_raw(id), Default::default());
            }
            scene.layout.focus_window(WindowId::from_raw(5));
            let id = WindowId::from_raw(id);
            scene.reach.set(Some(Reach::extent(wider)));
            let epoch = scene.geometry_epoch();
            scene.invalidate_window(id, wider, plain, false);
            assert_ne!(scene.geometry_epoch(), epoch);
            assert!(!scene.projection_dirty);
            assert!(scene.reach.get().is_none());

            // The popup extends two logical pixels into the output.
            let popup = WindowGeometry {
                visual,
                bounds: visual.merge(Rectangle::new((x, 0).into(), (20, 20).into())),
            };
            scene.invalidate_window(id, plain, popup, false);
            assert!(scene.projection_dirty);
            scene.invalidate_window(id, popup, plain, false);
            assert!(scene.projection_dirty);

            // After composition the old projection must be retired even if
            // the new one no longer reaches the output.
            scene.projection_dirty = false;
            scene.outputs.states[0].frame.membership = MembershipUpdate::Trees;
            scene.invalidate_window(id, popup, popup, true);
            assert!(!scene.projection_dirty);
            scene.invalidate_window(id, popup, plain, true);
            assert!(scene.projection_dirty);
        }
    }

    #[test]
    fn distant_surface_extents_survive_viewport_and_point_culling() {
        let mut layout = LayoutState::centered_fixture();
        layout.set_viewport((1200.0, 800.0).into());
        for id in 1..=12 {
            layout.insert_window(WindowId::from_raw(id), Default::default());
        }
        layout.focus_window(WindowId::from_raw(6));
        let view = layout.view_x();
        let mut reach = Reach::default();
        reach.include(crate::window::WindowGeometry {
            visual: Rectangle::new((20, 0).into(), (600, 400).into()),
            bounds: Rectangle::new((-1380, 0).into(), (3400, 400).into()),
        });
        // Column anchors 3 strides away are outside the viewport, but their
        // right and left overhangs respectively cover the queried points.
        for (id, x) in [(3, 400.), (9, 800.)] {
            for (min, max) in [(view, view + 1200.), (view + x, view + x)] {
                let (first, last) = reach.columns(layout.stack(), 1.25, min, max);
                let mut items = layout.stack().placements_in_columns(first, last);
                assert_eq!(items.next().unwrap().0, WindowId::from_raw(6));
                assert!(items.any(|(key, _)| key == WindowId::from_raw(id)));
                assert!(first > 0 && last < 12);
            }
        }
    }

    #[test]
    fn fractional_alignment_can_move_a_surface_across_the_query_edge() {
        let mut layout = LayoutState::default();
        layout.set_viewport((1200., 800.).into());
        layout.insert_window(WindowId::from_raw(1), Default::default());
        let reach = Reach {
            left: 0.,
            right: 600.,
        };
        assert_eq!(reach.columns(layout.stack(), 1.25, 600.2, 600.2), (0, 1));
        assert_eq!(reach.columns(layout.stack(), 1.25, -0.2, -0.2), (0, 1));
    }
    #[test]
    fn swapping_columns_keeps_screen_anchors_until_the_next_sample() {
        let mut scene = Scene::default();
        scene.set_output(&output("DP-1"));
        let id = WindowId::from_raw(2);
        for window in [WindowId::from_raw(1), id] {
            scene.layout.insert_window(window, Default::default());
        }
        let x =
            |s: &Scene| s.layout.geometry(id).unwrap().loc.x - s.view_x() + s.displacement(id).x;
        let original = x(&scene);
        let before = scene.before_reflow();
        assert!(
            scene
                .layout
                .move_focused(crate::layout::Selection::Column, crate::layout::Step::Prev)
        );
        scene.after_reflow(before);
        assert_eq!(x(&scene), original);
        // Rejecting another move at the edge must not snap the first animation.
        let pending = scene.before_reflow();
        assert!(
            !scene
                .layout
                .move_focused(crate::layout::Selection::Column, crate::layout::Step::Prev)
        );
        scene.cancel_reflow(pending);
        assert_eq!(x(&scene), original);
        scene.advance(Instant::now() + Duration::from_secs(1));
        assert!(x(&scene) < original);
        assert!(!scene.animating());
    }

    #[test]
    fn unchanged_view_target_keeps_original_deadline() {
        let mut scene = Scene::default();
        scene.set_output(&output("DP-1"));
        let target = scene.layout.view_x();
        scene.scroll_from(target - 400.);
        let start = scene.scroll.as_ref().unwrap().motion.start;
        let duration = Duration::from_millis(scene.layout.options.animation_duration_ms.into());
        scene.advance(start + duration / 3);
        assert_ne!(scene.view_x(), target);
        scene.scroll_from(target);
        scene.advance(start + duration);
        assert_eq!(scene.view_x(), target);
        assert!(!scene.animating());
    }

    #[test]
    fn interrupted_scroll_starts_at_last_sample_and_lands_exactly() {
        let start = Instant::now();
        let duration = Duration::from_millis(160);
        let curve = crate::config::layout::AnimationCurve::EaseOut;
        let mut scroll = Scroll {
            motion: Motion::new(start, duration, curve, -160., 0., 0.),
            velocity: 0.,
            offset: -160.0,
        };
        assert!(scroll.sample(start + duration / 2));
        let current = 160.0 + scroll.offset;
        assert!(current > 0.0 && current < 160.0);
        let mut reverse = Scroll {
            motion: Motion::new(start, duration, curve, current, 0., 0.),
            velocity: 0.,
            offset: current,
        };
        assert!(reverse.sample(start));
        assert_eq!(reverse.offset, current);
        assert!(!reverse.sample(start + duration));
        assert_eq!(reverse.offset, 0.0);
    }
}
