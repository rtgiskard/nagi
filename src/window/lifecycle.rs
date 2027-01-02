use smithay::{
    backend::renderer::utils::{on_commit_buffer_handler, with_renderer_surface_state},
    desktop::utils::surface_primary_scanout_output,
    output::Output,
    reexports::{
        wayland_protocols::xdg::shell::server::{xdg_surface, xdg_toplevel},
        wayland_server::{Resource, protocol::wl_surface::WlSurface},
    },
    utils::{Logical, SERIAL_COUNTER, Serial, Size},
    wayland::{
        compositor::{SurfaceAttributes, with_states},
        presentation::PresentationFeedbackCachedState,
        shell::xdg::XdgShellSurfaceUserData,
        viewporter::ViewportCachedState,
    },
};

use super::{Mapping, Resize, RootSurface, SubsurfaceCount, WindowGeometry, WindowId, WindowState};
use crate::{
    config::windows::{FloatingPreference, OpenPolicy},
    output::OutputId,
    state::Nagi,
};

impl OpenPolicy {
    pub(super) fn opens_floating(
        &self,
        parent: Option<WindowId>,
        limits: crate::layout::Limits,
    ) -> bool {
        match self.floating {
            FloatingPreference::Floating => true,
            FloatingPreference::Tiled => false,
            FloatingPreference::Auto => {
                parent.is_some() || (limits.min.h > 0 && limits.min.h == limits.max.h)
            }
        }
    }
}

impl RootSurface {
    // Only consecutive plain commits can skip redraw. In particular, destroying
    // a wp_viewport resets the *current* state to default on the next commit.
    fn update(
        &mut self,
        attrs: &SurfaceAttributes,
        viewport: &ViewportCachedState,
        has_children: bool,
    ) -> bool {
        let next = if has_children {
            Self::Tree
        } else if attrs.input_region.is_none()
            && attrs.opaque_region.is_none()
            && attrs.buffer_scale == 1
            && attrs.buffer_transform
                == smithay::reexports::wayland_server::protocol::wl_output::Transform::Normal
            && viewport.src.is_none()
            && viewport.dst.is_none()
        {
            Self::Plain
        } else {
            Self::Single
        };
        std::mem::replace(self, next) == Self::Plain && next == Self::Plain
    }
}

impl WindowState {
    pub(super) fn resize_to(&mut self, size: Option<Size<i32, Logical>>) {
        if let Some(resize) = &mut self.resize {
            resize.latest = size;
            return;
        }
        self.toplevel()
            .with_pending_state(|pending| pending.size = size);
        self.send_resize(size);
    }

    fn send_resize(&mut self, size: Option<Size<i32, Logical>>) {
        self.resize = self
            .toplevel()
            .send_pending_configure()
            .map(|serial| Resize {
                serial,
                latest: size,
            });
    }

    fn configure_placement(&mut self, layout: &crate::layout::LayoutState, id: WindowId) {
        // Metadata, opening rules or the connector may have changed since
        // initial configure. Hidden dialogs defer their size until entry.
        let tiled_changed =
            self.update_tiled_state(!layout.is_floating(id) && !self.modes.active());
        let target = layout.target_size(id);
        let size = if target.is_some() && self.modes.active() {
            self.modes.size(layout)
        } else {
            target
        };
        let toplevel = self.toplevel();
        let changed = toplevel.with_pending_state(|pending| {
            if target.is_some() {
                pending.size = size;
            }
            self.modes.apply(pending)
        });
        if changed || tiled_changed {
            // A state change need not be followed by a buffer commit.
            toplevel.send_configure();
        } else if target.is_some() {
            self.send_resize(size);
        }
    }

    // Inspect the applied commit before Smithay takes its buffer assignment.
    // Compare both sides of a region/transform change without copying regions.
    fn callback_output(&mut self, surface: &WlSurface) -> Option<Output> {
        with_states(surface, |states| {
            let mut xdg = states
                .cached_state
                .get::<smithay::wayland::shell::xdg::SurfaceCachedState>();
            let xdg = xdg.current();
            let limits = crate::layout::Limits {
                min: xdg.min_size,
                max: xdg.max_size,
            };
            let limits_changed = self.limits != limits;
            self.limits = limits;
            let mut guard = states.cached_state.get::<SurfaceAttributes>();
            let attrs = guard.current();
            let callbacks_only = self.root_surface.update(
                attrs,
                states.cached_state.get::<ViewportCachedState>().current(),
                states
                    .data_map
                    .get::<SubsurfaceCount>()
                    .is_some_and(|count| count.0.get() != 0),
            );
            if limits_changed
                || !callbacks_only
                || !self.render_candidate.get()
                || attrs.buffer.is_some()
                || attrs.buffer_delta.is_some()
                || !attrs.damage.is_empty()
                || attrs.frame_callbacks.is_empty()
                || matches!(
                    states
                        .cached_state
                        .get::<super::geometry::Geometry>()
                        .current(),
                    super::geometry::Geometry::Requested(_)
                )
                || !states
                    .cached_state
                    .get::<PresentationFeedbackCachedState>()
                    .current()
                    .callbacks
                    .is_empty()
            {
                return None;
            }
            surface_primary_scanout_output(surface, states)
        })
    }

    // Content, opacity, sampling and input can change without moving the root.
    // Popups have their own invalidation; child positions cannot be inferred
    // from the root's bounds even when the overall box stays the same.
    fn refresh_geometry(&mut self, tree: bool) -> bool {
        let previous_bounds = (!tree).then(|| self.window.bbox());
        self.window.on_commit();
        let visual = super::geometry::apply_window_geometry(&self.window);
        if let Some(bounds) = previous_bounds
            && bounds == self.window.bbox()
            && self.geometry.is_some_and(|old| old.visual == visual)
        {
            return false;
        }
        self.geometry = Some(WindowGeometry {
            visual,
            bounds: super::geometry::bounds(&self.window),
        });
        true
    }

    pub(super) fn configure_opening(
        &self,
        layout: &crate::layout::LayoutState,
        opening: &OpenPolicy,
        parent: Option<WindowId>,
    ) -> smithay::utils::Serial {
        let modes = self.modes.opening(opening);
        let size = if modes.active() {
            modes.size(layout)
        } else {
            let mut size = if opening.opens_floating(parent, self.limits) {
                None
            } else {
                layout.new_window_size(self.limits)
            };
            // An unspecified floating axis stays zero so the client chooses it.
            let bound = |value: u32, min: i32, max: i32| {
                let value = (value as i32).max(min);
                if max > 0 { value.min(max) } else { value }
            };
            if let Some(width) = opening.width {
                size.get_or_insert_default().w = bound(width, self.limits.min.w, self.limits.max.w);
            }
            if let Some(height) = opening.height {
                size.get_or_insert_default().h =
                    bound(height, self.limits.min.h, self.limits.max.h);
            }
            size
        };
        let toplevel = self.toplevel();
        toplevel.with_pending_state(|state| {
            modes.apply(state);
            state.states.unset(xdg_toplevel::State::Resizing);
            state.size = size;
        });
        toplevel.send_configure()
    }

    fn commit(
        &mut self,
        layout: &crate::layout::LayoutState,
        opening: &OpenPolicy,
        parent: Option<WindowId>,
    ) {
        let toplevel = self.toplevel();
        let surface = toplevel.wl_surface();
        let buffered =
            with_renderer_surface_state(surface, |state| state.buffer().is_some()).unwrap_or(false);
        let committed_serial =
            || toplevel.with_cached_state(|s| s.last_acked.as_ref().map(|c| c.serial));
        match (self.mapping, buffered) {
            (Mapping::AwaitingCommit, false) => {
                self.mapping =
                    Mapping::AwaitingBuffer(self.configure_opening(layout, opening, parent));
            }
            (Mapping::AwaitingBuffer(_), false) => {}
            (Mapping::Mapped, true) => {
                let Some(resize) = &self.resize else {
                    return;
                };
                // Only a committed acknowledgement releases the size request.
                // A client may choose a different size or skip earlier serials.
                if committed_serial().is_some_and(|serial| serial >= resize.serial) {
                    let latest = resize.latest;
                    self.resize = None;
                    self.resize_to(latest);
                }
            }
            (Mapping::Mapped, false) => {
                with_states(surface, |states| {
                    *states
                        .cached_state
                        .get::<super::geometry::Geometry>()
                        .current() = super::geometry::Geometry::Automatic;
                });
                self.window.set_activated(false);
                self.mapping = Mapping::AwaitingCommit;
                self.fullscreen_output = None;
                self.modes = Default::default();
                self.resize = None;
            }
            (_, true) => {
                // A pending configure may outlive a null-buffer commit.
                if self.mapping.accepts_buffer(committed_serial()) {
                    self.mapping = Mapping::Mapped;
                } else {
                    let role = toplevel
                        .xdg_toplevel()
                        .data::<XdgShellSurfaceUserData>()
                        .expect("xdg toplevel data");
                    role.xdg_surface().post_error(
                        xdg_surface::Error::UnconfiguredBuffer,
                        "missing initial configure acknowledgement for this mapping",
                    );
                }
            }
        }
    }
}

impl crate::scene::Scene {
    // Resolve again at map time: a connector or parent may have left since
    // configure. Dialogs follow their parent even on a parked workspace.
    pub(crate) fn opening_placement(
        &self,
        id: WindowId,
    ) -> (
        Option<WindowId>,
        Option<crate::output::OutputId>,
        crate::config::windows::OpenPolicy,
    ) {
        let window = &self.windows.windows[&id];
        let policy = self.windows.opening(id);
        // An explicitly tiled child uses normal output and workspace placement.
        let parent = window
            .toplevel()
            .parent()
            .filter(|_| policy.floating != FloatingPreference::Tiled)
            .and_then(|s| self.windows.id_for_surface(&s))
            .filter(|&parent| self.windows.mapped(parent));
        let output = if let Some(parent) = parent {
            self.layout.output_for_window(parent).cloned()
        } else {
            window
                .fullscreen_output
                .as_ref()
                .filter(|id| self.layout.stack_for_output(id).is_some())
                .cloned()
                .or_else(|| self.connector_id(policy.output.as_deref()?))
        };
        (parent, output, policy)
    }
}

impl Nagi {
    pub(super) fn set_opening_scale(
        &self,
        surface: &WlSurface,
        output: Option<&crate::output::OutputId>,
    ) {
        if !self.fractional_surfaces.is_empty() {
            crate::protocol::set_tree_scale(surface, || self.scene.scale_for_target(output));
        }
    }

    pub(crate) fn commit_window(&mut self, id: WindowId, surface: &WlSurface) {
        let registry = &self.scene.windows;
        let window = &registry.windows[&id];
        let was_mapped = matches!(window.mapping, Mapping::Mapped);
        let (parent, output, policy) = if was_mapped {
            (None, None, Default::default())
        } else {
            let (parent, output, policy) = self.scene.opening_placement(id);
            if matches!(window.mapping, Mapping::AwaitingCommit) {
                self.set_opening_scale(surface, output.as_ref());
            }
            (parent, output, policy)
        };
        let state = self
            .scene
            .windows
            .windows
            .get_mut(&id)
            .expect("registered surface");
        let previous_root = state.root_surface;
        let previous_limits = state.limits;
        let callback_output = state.callback_output(surface);
        on_commit_buffer_handler::<Self>(surface);
        if let Some(output) = &output {
            self.scene
                .layout
                .with_output(output, |layout| state.commit(layout, &policy, parent));
        } else {
            state.commit(&self.scene.layout, &policy, parent);
        }
        if let Some(output) = callback_output {
            if self.scanout_settled(&output) {
                #[cfg(feature = "benchmark")]
                if let Some(metrics) = &mut self.benchmark {
                    metrics.record_callback_only_commit();
                }
                if let Err(error) = self.schedule_callbacks(&output) {
                    self.fail(error);
                }
            } else {
                self.window_content_changed(id, false);
            }
            return;
        }
        let mapped = matches!(state.mapping, Mapping::Mapped);
        let limits = state.limits;
        let old = state.geometry;
        let geometry_changed =
            mapped && state.refresh_geometry(state.root_surface == RootSurface::Tree);
        let input_changed = geometry_changed
            || previous_root != RootSurface::Plain
            || state.root_surface != RootSurface::Plain;
        if mapped != was_mapped {
            if mapped {
                self.map_window(id, parent, output, policy);
            } else {
                let previous = self.scene.layout.focused_window();
                let before = self.scene.before_reflow();
                if self.unmap_window(id) {
                    self.mapping_changed(previous);
                    self.scene.after_reflow(before);
                } else {
                    self.scene.cancel_reflow(before);
                }
            }
        } else if mapped {
            let geometry = state.geometry.unwrap();
            let was_candidate = state.render_candidate.get();
            self.capture_window_commit(id, old.unwrap().visual != geometry.visual);
            if limits != previous_limits {
                // Reflow already resolves the stack and supersedes a content redraw.
                self.reflow_window_limits(id, limits, old.unwrap(), geometry);
            } else {
                let input_epoch = input_changed.then(|| self.scene.geometry_epoch());
                let redraw = if geometry_changed {
                    self.window_geometry_changed(id, old.unwrap(), geometry, was_candidate)
                } else {
                    self.scene.window_redraw_output(id).cloned()
                };
                self.refresh_window_content(redraw, input_epoch);
            }
        }
        // A parent can unmap and remap a synchronized child before dispatch ends.
        self.refresh_touch_contacts();
    }

    fn map_window(
        &mut self,
        id: WindowId,
        parent: Option<WindowId>,
        output: Option<OutputId>,
        policy: crate::config::windows::OpenPolicy,
    ) {
        let previous = self.scene.layout.focused_window();
        let background = output.filter(|o| self.scene.layout.active_output() != Some(o));
        let before = if background.is_none() {
            self.scene.before_reflow()
        } else {
            None
        };
        let state = &self.scene.windows.windows[&id];
        self.capture.window_mapped(id, state.toplevel());
        let geometry = state.geometry;
        let limits = state.limits;
        let windows = &mut self.scene.windows;
        let layout = &mut self.scene.layout;
        let place = |layout: &mut crate::layout::LayoutState| {
            if parent.is_none()
                && let Some(index) = policy.workspace
            {
                layout.switch_workspace(crate::layout::WorkspaceTarget::Index(index), None);
            }
            let current = windows.place_window(layout, id, parent, limits, policy);
            let window = windows.windows.get_mut(&id).unwrap();
            window.fullscreen_output = None;
            window.configure_placement(layout, id);
            current
        };
        if let Some(output) = background {
            if !layout.with_output(&output, place) {
                // A dialog joined its parent on a parked workspace.
                self.desktop_changed();
                return;
            }
            self.resize_output(&output);
            if parent.is_none() && self.can_switch_output() {
                self.enter_output(&output, true);
            } else {
                self.background_layout_changed(&output);
            }
        } else {
            let workspace = layout.active_workspace_id();
            if !place(layout) {
                self.scene.cancel_reflow(before);
                self.hidden_mapping_changed();
                return;
            }
            if layout.active_workspace_id() != workspace {
                self.scene.workspace_changed();
                self.resize_layout(None);
            } else {
                self.scene.update_active_reach(None, geometry);
            }
            self.mapping_changed(previous);
            self.scene.after_reflow(before);
            self.scene.reveal(id);
        }
    }

    fn reflow_window_limits(
        &mut self,
        id: WindowId,
        limits: crate::layout::Limits,
        old: WindowGeometry,
        geometry: WindowGeometry,
    ) {
        let windows = &mut self.scene.windows;
        let (background, changed) = self.scene.layout.with_window(id, |layout| {
            match layout.update_limits(id, limits) {
                Some(crate::layout::Reflow::Column(column)) => {
                    windows.resize_stack(layout, Some(column))
                }
                Some(crate::layout::Reflow::Floating) => {
                    let window = windows.windows.get_mut(&id).unwrap();
                    if !window.modes.active() {
                        window.resize_to(layout.target_size(id));
                    }
                }
                None => return false,
            }
            true
        });
        if background.is_none() && old != geometry {
            self.scene.update_active_reach(Some(old), Some(geometry));
        }
        if changed {
            if let Some(output) = background {
                self.background_layout_changed(&output);
            } else {
                self.active_layout_changed();
            }
        } else {
            if old.visual.size != geometry.visual.size {
                self.nagi_shell.catalog_changed();
            }
            if background.is_none() && self.scene.overview.visible() {
                // Hidden rows can still be visible in the preview.
                self.redraw_active_placement();
            } else if background.is_none() {
                self.refresh_window_content(None, Some(self.scene.geometry_epoch()));
            }
        }
    }

    pub(crate) fn window_content_changed(&mut self, id: WindowId, input_changed: bool) {
        let output = self.scene.window_redraw_output(id).cloned();
        let input_epoch = input_changed.then(|| self.scene.geometry_epoch());
        self.refresh_window_content(output, input_epoch);
    }

    fn refresh_window_content(&mut self, output: Option<Output>, input_epoch: Option<u64>) {
        if let Some(epoch) = input_epoch {
            let affects_input = match &output {
                Some(output) => self.scene.is_active_output(output),
                // A grab can outlive its target's projection.
                None => {
                    self.seat.get_pointer().is_some_and(|p| p.is_grabbed())
                        || self.seat.get_touch().is_some_and(|t| t.is_grabbed())
                }
            };
            if affects_input {
                // Geometry changes may already have invalidated the mapping.
                if epoch == self.scene.geometry_epoch() {
                    self.scene.invalidate_surface_input();
                }
                self.invalidate_pointer();
            }
        }
        if let Some(output) = output {
            self.request_output_redraw(&output);
        }
    }

    pub(crate) fn update_window_tree(&mut self, id: WindowId) {
        let state = self
            .scene
            .windows
            .windows
            .get_mut(&id)
            .expect("registered window");
        if !matches!(state.mapping, Mapping::Mapped) {
            return;
        }
        let old = state.geometry.unwrap();
        state.refresh_geometry(true);
        let geometry = state.geometry.unwrap();
        let was_candidate = state.render_candidate.get();
        self.capture_window_commit(id, old.visual != geometry.visual);
        let epoch = self.scene.geometry_epoch();
        let output = self.window_geometry_changed(id, old, geometry, was_candidate);
        self.refresh_window_content(output, Some(epoch));
    }

    fn window_geometry_changed(
        &mut self,
        id: WindowId,
        old: WindowGeometry,
        geometry: WindowGeometry,
        was_candidate: bool,
    ) -> Option<Output> {
        let output = self
            .scene
            .invalidate_window(id, old, geometry, was_candidate)
            .cloned();
        if old.visual.size != geometry.visual.size {
            // A tiled resize can also reconfigure its siblings. Offscreen
            // commits need not trigger a redraw, so never wait for one there.
            if self.resizing()
                && output
                    .as_ref()
                    .is_some_and(|o| self.scene.is_active_output(o))
            {
                self.nagi_shell.drag_changed();
            } else {
                self.nagi_shell.catalog_changed();
            }
        }
        output
    }

    pub(crate) fn set_output(&mut self, output: &Output) {
        self.configure_desktop_output(output, true);
    }

    pub(crate) fn resize_window(&mut self, id: WindowId) {
        let window = self.scene.windows.windows.get_mut(&id).unwrap();
        if !window.modes.active() {
            window.configure_layout(
                self.scene.layout.target_size(id),
                self.scene.layout.is_floating(id),
            );
        }
    }

    pub(crate) fn resize_layout(&mut self, column: Option<usize>) {
        self.scene.windows.resize_stack(&self.scene.layout, column);
    }

    pub(crate) fn remove_output(&mut self, output: &Output) {
        if self.scene.is_active_output(output) {
            self.dismiss_overview();
            self.cancel_window_drag();
            self.release_popup(SERIAL_COUNTER.next_serial());
            if self.direct_session() {
                self.cancel_absolute_input();
            }
        }
        self.cancel_output_frame_timer(output);
        self.screencopy.cancel_output(output);
        self.capture.cancel_output(output);
        self.session_lock_output_removed(output);
        self.scene.remove_output(output);
        if self.scene.output().is_some() {
            self.refresh_surface_scales();
            self.resize_layout(None);
        }
        self.refresh_keyboard_root(SERIAL_COUNTER.next_serial());
        self.desktop_changed();
        self.invalidate_pointer();
        self.request_redraw();
    }

    pub(crate) fn active_layout_changed(&mut self) {
        self.desktop_changed();
        self.redraw_active_placement();
    }

    pub(crate) fn background_layout_changed(&mut self, id: &OutputId) {
        self.desktop_changed();
        let output = self.scene.invalidate_background_layout(id).clone();
        self.request_output_redraw(&output);
    }

    pub(crate) fn redraw_active_placement(&mut self) {
        self.scene.invalidate_active_layout();
        self.invalidate_pointer();
        self.request_active_redraw();
    }

    pub(crate) fn focus_window_by_id(&mut self, id: WindowId) -> bool {
        self.select_window(id, false)
    }

    pub(crate) fn activate_window_by_id(&mut self, id: WindowId) {
        if self.select_window(id, true) {
            self.set_overview(Some(false));
        }
    }

    fn select_window(&mut self, id: WindowId, require_keyboard: bool) -> bool {
        if self
            .popup_grab
            .as_ref()
            .is_some_and(|grab| !grab.has_ended())
            || self.scene.exclusive_layer().is_some()
        {
            return false;
        }
        if let Some(output) = self.scene.layout.output_for_window(id)
            && self.scene.layout.active_output() != Some(output)
        {
            // Reject a blocked handoff before changing either desktop's selection.
            if require_keyboard && self.scene.exclusive_layer_on(output).is_some() {
                return false;
            }
            return self.focus_other_output(&output.clone(), |layout| {
                layout.focus_window(id) || layout.focus_hidden_window(id)
            });
        }
        let serial = SERIAL_COUNTER.next_serial();
        if self.scene.layout.focused_window() == Some(id) {
            // An on-demand layer may still own the keyboard.
            self.focus_selection(serial);
            return true;
        }
        // Only mapped windows have layout slots. A miss must leave the
        // current workspace, keyboard root and any drag untouched.
        self.change_focus(serial, |layout| layout.focus_window(id))
            || self.change_workspace(serial, |layout| layout.focus_hidden_window(id))
    }

    pub(crate) fn change_workspace(
        &mut self,
        serial: Serial,
        select: impl FnOnce(&mut crate::layout::LayoutState) -> bool,
    ) -> bool {
        self.navigate_workspace(serial, None, |layout| {
            let before = layout.active_workspace_index();
            select(layout).then(|| layout.active_workspace_index() as isize - before as isize)
        })
    }

    pub(crate) fn navigate_workspace(
        &mut self,
        serial: Serial,
        transfer: Option<crate::layout::Selection>,
        select: impl FnOnce(&mut crate::layout::LayoutState) -> Option<isize>,
    ) -> bool {
        let previous = self.scene.layout.focused_window();
        let departure = self.scene.departure(transfer);
        let Some(distance) = select(&mut self.scene.layout) else {
            return false;
        };
        if self.scene.overview.open() {
            self.scene
                .overview
                .switch(distance, &self.scene.layout.options);
        }
        self.finish_workspace_change(previous, serial);
        self.scene.begin_slide(departure, distance);
        true
    }

    pub(crate) fn finish_workspace_change(&mut self, previous: Option<WindowId>, serial: Serial) {
        // A rejected index must leave an active drag intact. A successful
        // transfer can invalidate the drag even when its window keeps focus.
        self.cancel_window_drag();
        self.scene.workspace_changed();
        self.resize_layout(None);
        self.active_layout_changed();
        self.apply_focus(previous, serial);
    }

    pub(crate) fn change_focus(
        &mut self,
        serial: Serial,
        select: impl FnOnce(&mut crate::layout::LayoutState) -> bool,
    ) -> bool {
        let previous = self.scene.layout.focused_window();
        let view = self.scene.layout.view_x();
        if !select(&mut self.scene.layout) {
            return false;
        }
        self.scene.scroll_from(view);
        self.scene.fade_focus(previous);
        self.active_layout_changed();
        self.apply_focus(previous, serial);
        true
    }

    fn hidden_mapping_changed(&mut self) {
        self.scene.refresh_slide_tabs();
        self.desktop_changed();
        if self.scene.overview.visible() {
            self.redraw_active_placement();
        } else {
            // An implicit press can still target the parked workspace.
            self.refresh_window_content(None, Some(self.scene.geometry_epoch()));
        }
    }

    fn mapping_changed(&mut self, previous: Option<WindowId>) {
        self.scene.fade_focus(previous);
        if previous != self.scene.layout.focused_window() {
            self.scene.snap_to_target();
        }
        self.active_layout_changed();
        self.apply_focus(previous, SERIAL_COUNTER.next_serial());
    }

    fn apply_focus(&mut self, previous: Option<WindowId>, serial: Serial) {
        let focused = self.scene.layout.focused_window();
        if previous == focused {
            return;
        }
        // Leave a hidden workspace's mode intact. Selecting another window
        // on the same workspace restores the old one to its normal position.
        if let Some(id) = previous
            && self.scene.windows.covers_output(id)
            && let Some(size) = self.scene.layout.target_size(id)
        {
            self.scene
                .windows
                .windows
                .get_mut(&id)
                .unwrap()
                .configure_layout(Some(size), self.scene.layout.is_floating(id));
            self.scene.snap_to_target();
        }
        self.focus_selection(serial);
    }

    // The caller completes active layout and focus changes after retiring
    // a destroyed role. A null-buffer unmap keeps its registry entry.
    #[must_use]
    fn unmap_window(&mut self, id: WindowId) -> bool {
        self.capture.window_unmapped(id);
        self.forget_window_drag(id);
        self.forget_overview_window(id);
        let state = self.scene.windows.windows.get_mut(&id).unwrap();
        state.urgent_since = None;
        state.last_focus = None;
        state.tags.clear();
        state.policy = Default::default();
        let old = state.geometry.take();
        state.render_candidate.set(false);
        self.scene.leave(id);
        self.dismiss_window_popups(id);
        let windows = &mut self.scene.windows;
        let (background, removal) = self.scene.layout.with_window(id, |layout| {
            let removal = layout.remove_window(id);
            if let crate::layout::Removal::Current {
                resize_column: Some(column),
            } = removal
            {
                windows.resize_stack(layout, Some(column));
            }
            removal
        });
        if let crate::layout::Removal::Hidden { removed } = removal {
            if background.is_none() {
                if let Some(workspace) = removed {
                    self.scene.overview.pan.remove(&workspace);
                }
                self.hidden_mapping_changed();
            } else {
                self.desktop_changed();
            }
            false
        } else if let Some(output) = background {
            self.background_layout_changed(&output);
            false
        } else {
            self.scene.update_active_reach(old, None);
            true
        }
    }

    pub(crate) fn destroy_toplevel(&mut self, surface: &WlSurface) {
        let Some(id) = self.scene.windows.id_for_surface(surface) else {
            return;
        };
        let state = &self.scene.windows.windows[&id];
        self.scene
            .windows
            .surfaces
            .remove(&state.toplevel().wl_surface().id());
        let previous = self.scene.layout.focused_window();
        let mapped = matches!(state.mapping, Mapping::Mapped);
        let before = mapped.then(|| self.scene.before_reflow()).flatten();
        let active = mapped && self.unmap_window(id);
        self.scene.windows.windows.remove(&id);
        if active {
            self.mapping_changed(previous);
            self.scene.after_reflow(before);
        } else {
            self.scene.cancel_reflow(before);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::{reexports::wayland_server::protocol::wl_output::Transform, utils::Rectangle};

    #[test]
    fn cropping_scaling_and_unsetting_a_viewport_require_redraw() {
        let attrs = SurfaceAttributes::default();
        let unset = ViewportCachedState::default();
        let src = Rectangle::new((0.5, 1.0).into(), (40.0, 30.0).into());
        let dst = (80, 60).into();
        for viewport in [
            ViewportCachedState {
                src: Some(src),
                dst: None,
            },
            ViewportCachedState {
                src: None,
                dst: Some(dst),
            },
            ViewportCachedState {
                src: Some(src),
                dst: Some(dst),
            },
        ] {
            let mut root = RootSurface::Plain;
            assert!(!root.update(&attrs, &viewport, false));
            assert!(!root.update(&attrs, &unset, false));
            assert!(root.update(&attrs, &unset, false));
        }
    }

    #[test]
    fn complex_content_does_not_imply_a_changing_surface_tree() {
        let mut attrs = SurfaceAttributes::default();
        let viewport = ViewportCachedState::default();
        let mut root = RootSurface::Plain;
        let mut content = |attrs: &SurfaceAttributes, viewport: &ViewportCachedState| {
            assert!(!root.update(attrs, viewport, false));
            assert!(root != RootSurface::Tree);
        };
        attrs.opaque_region = Some(Default::default());
        content(&attrs, &viewport);
        attrs.opaque_region = None;
        attrs.buffer_scale = 2;
        content(&attrs, &viewport);
        attrs.buffer_scale = 1;
        attrs.buffer_transform = Transform::_90;
        content(&attrs, &viewport);
        attrs.buffer_transform = Transform::Normal;
        let mut scaled = viewport;
        scaled.dst = Some((200, 100).into());
        content(&attrs, &scaled);
        assert!(!root.update(&attrs, &viewport, true));
        assert!(root == RootSurface::Tree);
        assert!(!root.update(&attrs, &viewport, false));
        assert!(root.update(&attrs, &viewport, false));
    }
}
