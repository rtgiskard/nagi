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
use crate::state::Nagi;

pub(crate) enum WindowCommit {
    Unmapped,
    Mapped,
    Callbacks(Output),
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
    fn resize_to(&mut self, size: Option<Size<i32, Logical>>) {
        if let Some(resize) = &mut self.resize {
            resize.latest = size;
            return;
        }
        let toplevel = self.toplevel();
        toplevel.with_pending_state(|pending| pending.size = size);
        if let Some(serial) = toplevel.send_pending_configure() {
            self.resize = Some(Resize {
                serial,
                latest: size,
            });
        }
    }

    // Inspect the applied commit before Smithay takes its buffer assignment.
    // Compare both sides of a region/transform change without copying regions.
    fn callback_output(&mut self, surface: &WlSurface, settled: bool) -> Option<Output> {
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
            if !settled
                || limits_changed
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
        self.overlap_dirty.set(true);
        true
    }

    fn commit(&mut self, layout: &crate::layout::LayoutState) {
        let toplevel = self.toplevel();
        let surface = toplevel.wl_surface();
        let buffered =
            with_renderer_surface_state(surface, |state| state.buffer().is_some()).unwrap_or(false);
        let committed_serial =
            || toplevel.with_cached_state(|s| s.last_acked.as_ref().map(|c| c.serial));
        match (self.mapping, buffered) {
            (Mapping::AwaitingCommit, false) => {
                let size = if self.modes.active() {
                    self.modes.size(layout)
                } else if toplevel.parent().is_some() {
                    None
                } else {
                    layout.new_window_size(self.limits)
                };
                toplevel.with_pending_state(|state| {
                    self.modes.apply(state);
                    state.states.unset(xdg_toplevel::State::Resizing);
                    state.size = size;
                });
                self.mapping = Mapping::AwaitingBuffer(toplevel.send_configure());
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

impl Nagi {
    pub(crate) fn commit_window(&mut self, id: WindowId, surface: &WlSurface) -> WindowCommit {
        let settled = self.scanout_settled();
        let state = self
            .scene
            .windows
            .windows
            .get_mut(&id)
            .expect("registered surface");
        let was_mapped = matches!(state.mapping, Mapping::Mapped);
        let previous_root = state.root_surface;
        let previous_limits = state.limits;
        let callback_output = state.callback_output(surface, settled);
        on_commit_buffer_handler::<Self>(surface);
        state.commit(&self.scene.layout);
        if let Some(output) = callback_output {
            return WindowCommit::Callbacks(output);
        }
        let mapped = matches!(state.mapping, Mapping::Mapped);
        let limits = state.limits;
        let old = state.geometry;
        let geometry_changed =
            mapped && state.refresh_geometry(state.root_surface == RootSurface::Tree);
        let input_changed = geometry_changed
            || previous_root != RootSurface::Plain
            || state.root_surface != RootSurface::Plain;
        if geometry_changed {
            let geometry = state.geometry;
            let was_candidate = state.render_candidate.get();
            self.window_geometry_changed(id, old, geometry, was_candidate);
        }
        if mapped != was_mapped {
            let previous = self.scene.layout.focused_window();
            if mapped {
                let registry = &self.scene.windows;
                let window = &registry.windows[&id];
                let parent = window
                    .toplevel()
                    .parent()
                    .and_then(|s| registry.id_for_surface(&s))
                    .filter(|&parent| registry.mapped(parent));
                let layout = &mut self.scene.layout;
                let size = if let Some(parent) = parent {
                    let size = window.geometry.unwrap().visual.size.to_f64();
                    layout.insert_floating(id, limits, size, parent);
                    layout.target_size(id)
                } else {
                    layout.insert_window(id, limits);
                    layout.new_window_size(limits)
                };
                // The output and constraints can change after initial configure.
                if size.is_some() {
                    let window = self.scene.windows.windows.get_mut(&id).unwrap();
                    window.resize_to(if window.modes.active() {
                        window.modes.size(layout)
                    } else {
                        size
                    });
                }
                self.scene.windows.refresh_policy(id, parent.is_some());
            } else {
                self.unmap_window(id);
            }
            self.mapping_changed(previous);
        } else if mapped && limits != previous_limits {
            if let Some(target) = self.scene.layout.update_limits(id, limits) {
                match target {
                    crate::layout::Reflow::Column(column) => self.resize_layout(Some(column)),
                    crate::layout::Reflow::Floating => self.resize_window(id),
                }
                self.invalidate_scene();
                self.request_redraw();
            } else if self.scene.overview.visible() {
                // A hidden workspace has no normal target, but new constraints
                // can move its neighbors into or out of the preview.
                self.invalidate_placement();
                self.request_redraw();
            }
        } else if mapped && input_changed {
            self.window_input_changed(id);
        }
        if mapped {
            WindowCommit::Mapped
        } else {
            WindowCommit::Unmapped
        }
    }

    fn window_input_changed(&mut self, id: WindowId) -> bool {
        let redraw = self.scene.affects_frame(id);
        // A stationary pointer can have an implicit grab outside the viewport.
        if redraw
            || self
                .seat
                .get_pointer()
                .is_some_and(|pointer| pointer.is_grabbed())
        {
            self.invalidate_pointer();
        }
        redraw
    }

    pub(crate) fn update_window_tree(&mut self, id: WindowId) -> bool {
        let state = self
            .scene
            .windows
            .windows
            .get_mut(&id)
            .expect("registered window");
        if !matches!(state.mapping, Mapping::Mapped) {
            return false;
        }
        let old = state.geometry;
        state.refresh_geometry(true);
        let geometry = state.geometry;
        let was_candidate = state.render_candidate.get();
        self.window_geometry_changed(id, old, geometry, was_candidate);
        self.window_input_changed(id)
    }

    fn window_geometry_changed(
        &mut self,
        id: WindowId,
        old: Option<WindowGeometry>,
        geometry: Option<WindowGeometry>,
        was_candidate: bool,
    ) {
        self.scene
            .invalidate_window(id, old, geometry, was_candidate);
        if old.map(|g| g.visual.size) != geometry.map(|g| g.visual.size) {
            // A tiled resize can also reconfigure its siblings. Offscreen
            // commits need not trigger a redraw, so never wait for one there.
            if self.resizing() && self.scene.affects_frame(id) {
                self.nagi_shell.drag_changed();
            } else {
                self.desktop_changed();
            }
        }
    }

    pub(crate) fn set_output(&mut self, output: &Output) {
        if !self.scene.is_primary_output(output) {
            self.dismiss_overview();
        }
        self.finish_window_drag();
        let previous = self.scene.bounds().map(|_| self.scene.scale());
        self.scene.set_output(output);
        if previous != Some(self.scene.scale()) {
            for surface in &self.fractional_surfaces {
                crate::protocol::set_surface_scale(surface, self.scene.scale());
            }
        }
        self.resize_layout(None);
        self.refresh_keyboard_root(SERIAL_COUNTER.next_serial());
        self.invalidate_scene();
        self.request_redraw();
    }

    pub(crate) fn resize_window(&mut self, id: WindowId) {
        let window = self.scene.windows.windows.get_mut(&id).unwrap();
        if !window.modes.active() {
            window.resize_to(self.scene.layout.target_size(id));
        }
    }

    pub(crate) fn resize_layout(&mut self, column: Option<usize>) {
        let layout = &self.scene.layout;
        for (id, size) in layout.sizes(column) {
            let window = self
                .scene
                .windows
                .windows
                .get_mut(&id)
                .expect("mapped window");
            if !window.modes.active() {
                window.resize_to(size);
            } else if layout.focused_window() == Some(id) {
                window.resize_to(window.modes.size(layout));
            } else {
                // A transfer or explicit selection can displace the destination's cover.
                window.restore_mode(size);
            }
        }
    }

    pub(crate) fn remove_output(&mut self, output: &Output) {
        if self.scene.is_primary_output(output) {
            self.dismiss_overview();
        }
        self.finish_window_drag();
        self.cancel_output_frame_timer(output);
        self.release_popup(SERIAL_COUNTER.next_serial());
        self.screencopy.cancel_output(output);
        self.session_lock_output_removed(output);
        self.scene.remove_output(output);
        self.refresh_keyboard_root(SERIAL_COUNTER.next_serial());
        self.desktop_changed();
        self.invalidate_pointer();
    }

    pub(crate) fn invalidate_scene(&mut self) {
        self.desktop_changed();
        self.invalidate_placement();
    }

    pub(crate) fn invalidate_placement(&mut self) {
        self.scene.invalidate_layout();
        self.invalidate_pointer();
    }

    pub(crate) fn focus_window_by_id(&mut self, id: WindowId) -> bool {
        if self
            .popup_grab
            .as_ref()
            .is_some_and(|grab| !grab.has_ended())
            || self.scene.exclusive_layer().is_some()
        {
            return false;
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
        let previous = self.scene.layout.focused_window();
        let before = self
            .scene
            .overview
            .open()
            .then(|| self.scene.layout.active_workspace_index());
        if !select(&mut self.scene.layout) {
            return false;
        }
        if let Some(before) = before {
            let layout = &self.scene.layout;
            self.scene
                .overview
                .switch(before, layout.active_workspace_index(), &layout.options);
        }
        // A rejected index must leave an active drag intact. A successful
        // transfer can invalidate the drag even when its window keeps focus.
        self.finish_window_drag();
        self.scene.workspace_changed();
        self.resize_layout(None);
        self.apply_focus(previous, serial);
        self.request_redraw();
        true
    }

    pub(crate) fn change_focus(
        &mut self,
        serial: Serial,
        select: impl FnOnce(&mut crate::layout::LayoutState) -> bool,
    ) -> bool {
        let previous = self.scene.layout.focused_window();
        let view = self.scene.view_x();
        if !select(&mut self.scene.layout) {
            return false;
        }
        self.scene.scroll_from(view);
        self.apply_focus(previous, serial);
        self.request_redraw();
        true
    }

    fn mapping_changed(&mut self, previous: Option<WindowId>) {
        if previous != self.scene.layout.focused_window() {
            self.scene.snap_to_target();
        }
        self.apply_focus(previous, SERIAL_COUNTER.next_serial());
    }

    fn apply_focus(&mut self, previous: Option<WindowId>, serial: Serial) {
        self.invalidate_scene();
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
                .restore_mode(Some(size));
            self.scene.snap_to_target();
        }
        self.focus_selection(serial);
    }

    fn unmap_window(&mut self, id: WindowId) {
        self.forget_window_drag(id);
        self.forget_overview_window(id);
        self.scene.overview.pan.clear();
        let state = self.scene.windows.windows.get_mut(&id).unwrap();
        state.urgent_since = None;
        state.last_focus = None;
        state.tags.clear();
        state.policy = Default::default();
        state.decoration_commit.increment();
        let old = state.geometry.take();
        let was_candidate = state.render_candidate.take();
        self.scene.invalidate_window(id, old, None, was_candidate);
        self.scene.leave(id);
        self.dismiss_window_popups(id);
        if let Some(column) = self.scene.layout.remove_window(id) {
            self.resize_layout(Some(column));
        }
    }

    fn remove_toplevel(&mut self, id: WindowId) -> bool {
        let state = &self.scene.windows.windows[&id];
        self.scene
            .windows
            .surfaces
            .remove(&state.toplevel().wl_surface().id());
        let mapped = matches!(state.mapping, Mapping::Mapped);
        if mapped {
            self.unmap_window(id);
        }
        self.scene.windows.windows.remove(&id);
        mapped
    }

    pub(crate) fn destroy_toplevel(&mut self, surface: &WlSurface) {
        let previous = self.scene.layout.focused_window();
        if let Some(id) = self.scene.windows.id_for_surface(surface)
            && self.remove_toplevel(id)
        {
            self.mapping_changed(previous);
            self.request_redraw();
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
