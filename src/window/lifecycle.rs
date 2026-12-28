use smithay::{
    backend::renderer::utils::with_renderer_surface_state,
    output::Output,
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    utils::{Logical, SERIAL_COUNTER, Serial, Size},
    wayland::{compositor::with_states, shell::xdg::XdgToplevelSurfaceData},
};

use super::{Mapping, Resize, SubsurfaceCount, WindowGeometry, WindowId, WindowState};
use crate::state::Nagi;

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
                self.previous.set(false);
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
    pub(crate) fn commit_window(&mut self, id: WindowId) -> bool {
        let state = self
            .scene
            .windows
            .windows
            .get_mut(&id)
            .expect("registered surface");
        let was_mapped = matches!(state.mapping, Mapping::Mapped);
        state.commit(&self.scene.layout);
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
        if mapped {
            let tree = with_states(state.toplevel().wl_surface(), |states| {
                states
                    .data_map
                    .get::<SubsurfaceCount>()
                    .is_some_and(|count| count.0.get() != 0)
            });
            if state.refresh_geometry(tree) {
                self.scene.invalidate_window();
            }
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
        mapped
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
        state.refresh_geometry(true);
        self.scene.invalidate_window();
        self.invalidate_pointer();
        if self.benchmark.is_some() {
            self.scene.windows.measure_resize(id);
        }
        true
    }

    pub(crate) fn set_output(&mut self, output: &Output) {
        self.scene.set_output(output);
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
        self.scene.windows.windows.get_mut(&id).unwrap().geometry = None;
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
