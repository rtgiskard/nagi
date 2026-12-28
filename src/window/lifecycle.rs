use smithay::{
    backend::renderer::utils::{on_commit_buffer_handler, with_renderer_surface_state},
    desktop::utils::surface_primary_scanout_output,
    output::Output,
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    utils::{Logical, SERIAL_COUNTER, Serial, Size},
    wayland::{
        compositor::{SurfaceAttributes, with_states},
        presentation::PresentationFeedbackCachedState,
        shell::xdg::XdgToplevelSurfaceData,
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
        let output = with_states(surface, |states| {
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
                || !callbacks_only
                || !self.rendered.get()
                || attrs.buffer.is_some()
                || attrs.buffer_delta.is_some()
                || !attrs.damage.is_empty()
                || attrs.frame_callbacks.is_empty()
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
        })?;
        // Window::geometry accesses surface state, so query outside with_states.
        (self.geometry?.visual == self.window.geometry()).then_some(output)
    }

    // Content, opacity, sampling and input can change without moving the root.
    // Popups have their own invalidation; child positions cannot be inferred
    // from the root's bounds even when the overall box stays the same.
    fn refresh_geometry(&mut self, tree: bool) -> bool {
        let previous_bounds = (!tree).then(|| self.window.bbox());
        self.window.on_commit();
        let visual = self.window.geometry();
        if let Some(bounds) = previous_bounds
            && bounds == self.window.bbox()
            && self.geometry.is_some_and(|old| old.visual == visual)
        {
            return false;
        }
        self.geometry = Some(WindowGeometry {
            visual,
            bounds: self.window.bbox_with_popups(),
        });
        self.overlap_dirty.set(true);
        true
    }

    fn commit(&mut self, layout: &crate::layout::LayoutState) {
        let toplevel = self.toplevel();
        let surface = toplevel.wl_surface();
        let buffered =
            with_renderer_surface_state(surface, |state| state.buffer().is_some()).unwrap_or(false);
        match (self.mapping, buffered) {
            (Mapping::AwaitingCommit, false) => {
                toplevel.with_pending_state(|state| {
                    state.size = layout.new_window_size().map(|size| size.to_i32_round());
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
                let committed = with_states(surface, |states| {
                    states
                        .data_map
                        .get::<XdgToplevelSurfaceData>()
                        .expect("xdg toplevel data")
                        .lock()
                        .expect("xdg toplevel state")
                        .current_serial
                });
                if committed.is_some_and(|serial| serial >= resize.serial) {
                    let latest = resize.latest;
                    self.resize = None;
                    self.resize_to(latest);
                }
            }
            (Mapping::Mapped, false) => {
                self.window.set_activated(false);
                toplevel.reset_initial_configure_sent();
                self.mapping = Mapping::AwaitingCommit;
                self.rendered.set(false);
                self.resize = None;
                self.measured_size = None;
            }
            (_, true) => {
                // Smithay retains the last ack across null-buffer commits. A previous
                // mapping's ack cannot authorize a buffer in this sequence.
                let ack = with_states(surface, |states| {
                    let mut role = states
                        .data_map
                        .get::<XdgToplevelSurfaceData>()
                        .expect("xdg toplevel data")
                        .lock()
                        .expect("xdg toplevel state");
                    if !self.mapping.accepts_buffer(role.current_serial) {
                        role.configured = false;
                    }
                    role.configured
                });
                if ack {
                    self.mapping = Mapping::Mapped;
                } else {
                    toplevel.ensure_configured();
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
        let callback_output = state.callback_output(surface, settled);
        on_commit_buffer_handler::<Self>(surface);
        state.commit(&self.scene.layout);
        if let Some(output) = callback_output {
            return WindowCommit::Callbacks(output);
        }
        let mapped = matches!(state.mapping, Mapping::Mapped);
        if mapped && !was_mapped {
            // The output may have changed since the initial configure.
            state.resize_to(
                self.scene
                    .layout
                    .new_window_size()
                    .map(|s| s.to_i32_round()),
            );
        }
        let old = state.geometry;
        if mapped && state.refresh_geometry(state.root_surface == RootSurface::Tree) {
            let geometry = state.geometry;
            self.scene.invalidate_window(old, geometry);
        }
        if mapped != was_mapped {
            let previous = self.scene.layout.focused_window();
            if mapped {
                self.scene.layout.insert_window(id);
            } else {
                self.unmap_window(id);
            }
            self.mapping_changed(previous);
        } else if mapped {
            self.invalidate_pointer();
        }
        if mapped {
            WindowCommit::Mapped
        } else {
            WindowCommit::Unmapped
        }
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
        self.scene.invalidate_window(old, geometry);
        self.invalidate_pointer();
        if self.benchmark.is_some() {
            self.scene.windows.measure_resize(id);
        }
        true
    }

    pub(crate) fn set_output(&mut self, output: &Output) {
        let previous = self.scene.bounds().map(|_| self.scene.scale());
        self.scene.set_output(output);
        if previous != Some(self.scene.scale()) {
            for surface in &self.fractional_surfaces {
                crate::protocol::set_surface_scale(surface, self.scene.scale());
            }
        }
        let size = self
            .scene
            .layout
            .new_window_size()
            .map(|s| s.to_i32_round());
        for id in self.scene.layout.ids() {
            self.scene
                .windows
                .windows
                .get_mut(&id)
                .expect("mapped window")
                .resize_to(size);
        }
        self.invalidate_scene();
    }

    pub(crate) fn remove_output(&mut self, output: &Output) {
        self.cancel_frame_timer();
        self.scene.remove_output(output);
        self.invalidate_pointer();
    }

    pub(crate) fn invalidate_scene(&mut self) {
        self.scene.invalidate_layout();
        self.invalidate_pointer();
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
        for id in [previous, focused].into_iter().flatten() {
            if let Some(state) = self.scene.windows.windows.get(&id)
                && matches!(state.mapping, Mapping::Mapped)
            {
                state.window.set_activated(Some(id) == focused);
                state.toplevel().send_pending_configure();
            }
        }
        if let Some(keyboard) = self.seat.get_keyboard() {
            let surface = focused.map(|id| {
                self.scene.windows.windows[&id]
                    .toplevel()
                    .wl_surface()
                    .clone()
            });
            keyboard.set_focus(self, surface, serial);
        }
    }

    fn unmap_window(&mut self, id: WindowId) {
        let old = self
            .scene
            .windows
            .windows
            .get_mut(&id)
            .unwrap()
            .geometry
            .take();
        self.scene.invalidate_window(old, None);
        self.scene.leave(id);
        self.scene.layout.remove_window(id);
        if let Some(metrics) = &mut self.benchmark {
            metrics.remove_window(id);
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

    pub fn sync_window_lifecycle(&mut self) -> bool {
        let previous = self.scene.layout.focused_window();
        let dead = self
            .scene
            .windows
            .windows
            .iter()
            .filter_map(|(&id, state)| (!state.toplevel().alive()).then_some(id))
            .collect::<Vec<_>>();
        let mut changed = false;
        for id in dead {
            changed |= self.remove_toplevel(id);
        }
        if changed {
            self.mapping_changed(previous);
        }
        changed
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
