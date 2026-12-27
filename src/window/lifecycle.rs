use smithay::{
    backend::renderer::utils::with_renderer_surface_state,
    output::Output,
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    utils::{SERIAL_COUNTER, Serial},
    wayland::{compositor::with_states, shell::xdg::XdgToplevelSurfaceData},
};

use super::{Mapping, WindowId, WindowState};
use crate::state::Nagi;

impl WindowState {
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
            (Mapping::AwaitingBuffer(_), false) | (Mapping::Mapped, true) => {}
            (Mapping::Mapped, false) => {
                self.window.set_activated(false);
                toplevel.reset_initial_configure_sent();
                self.mapping = Mapping::AwaitingCommit;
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
        if mapped {
            state.window.on_commit();
        }
        if mapped != was_mapped {
            let previous = self.scene.layout.focused_window();
            if mapped {
                self.scene.layout.insert_window(id);
            } else {
                self.unmap_window(id);
            }
            self.relayout(previous, SERIAL_COUNTER.next_serial());
        } else if mapped {
            self.invalidate_scene();
        }
        mapped
    }

    pub(crate) fn update_subsurface(&mut self, id: WindowId) {
        let state = &self.scene.windows.windows[&id];
        if matches!(state.mapping, Mapping::Mapped) {
            state.window.on_commit();
            if self.benchmark.is_some() {
                self.scene.windows.measure_resize(id);
            }
        }
    }

    pub(crate) fn set_output(&mut self, output: &Output) {
        self.scene.set_output(output);
        self.relayout(
            self.scene.layout.focused_window(),
            SERIAL_COUNTER.next_serial(),
        );
    }

    pub(crate) fn remove_output(&mut self, output: &Output) {
        self.space.unmap_output(output);
        self.space.refresh();
        self.scene.remove_output();
        self.invalidate_pointer();
    }

    pub(crate) fn invalidate_scene(&mut self) {
        self.space.refresh();
        self.scene.invalidate_layout();
        self.invalidate_pointer();
    }

    pub(crate) fn focus_window_with_serial(&mut self, id: WindowId, serial: Serial) -> bool {
        let previous = self.scene.layout.focused_window();
        if previous == Some(id) || !self.scene.layout.focus_window(id) {
            return false;
        }
        self.apply_focus(previous, serial);
        self.request_redraw();
        true
    }

    fn relayout(&mut self, previous: Option<WindowId>, serial: Serial) {
        let focused = self.scene.layout.focused_window();
        for (id, geometry) in self.scene.layout.placements() {
            let toplevel = self.scene.windows.windows[&id].toplevel();
            toplevel.with_pending_state(|pending| {
                let size = geometry.size.to_i32_round();
                pending.size = (size.w > 0 && size.h > 0).then_some(size);
            });
            // Combine activation and size into one configure for the focus pair.
            if previous == focused || (Some(id) != previous && Some(id) != focused) {
                toplevel.send_pending_configure();
            }
        }
        self.apply_focus(previous, serial);
    }

    pub(crate) fn apply_focus(&mut self, previous: Option<WindowId>, serial: Serial) {
        let focused = self.scene.layout.focused_window();
        let view = smithay::utils::Point::from((self.scene.layout.view_x(), 0.));
        // Space stacks the last mapped window on top.
        for (id, geometry) in self.scene.layout.placements().rev() {
            self.space.map_element(
                self.scene.windows.get(id).clone(),
                (geometry.loc - view).to_i32_round(),
                false,
            );
        }
        self.invalidate_scene();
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
        self.space.unmap_elem(self.scene.windows.get(id));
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
            self.relayout(previous, SERIAL_COUNTER.next_serial());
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
            self.relayout(previous, SERIAL_COUNTER.next_serial());
        }
        changed
    }
}
