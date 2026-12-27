use crate::state::Nagi;
use smithay::{
    desktop::Window,
    reexports::wayland_server::Resource,
    utils::{Logical, Size},
    wayland::{seat::WaylandFocus, shell::xdg::ToplevelSurface},
};
impl Nagi {
    pub(crate) fn map_toplevel(&mut self, surface: ToplevelSurface) {
        let wl_surface = surface.wl_surface().clone();
        let id = self.windows.insert(wl_surface);
        self.layout.insert_window(id);
        let window = Window::new_wayland_window(surface);
        self.space.map_element(window, (0, 0), false);
        self.relayout();
        self.focus_window(id);
        self.request_redraw();
    }
    pub fn set_viewport(&mut self, viewport: Size<f64, Logical>) {
        self.layout.set_viewport(viewport);
        self.relayout();
    }

    pub fn relayout(&mut self) {
        let placements = self
            .space
            .elements()
            .filter_map(|window| {
                let surface = window.wl_surface()?;
                let id = self.windows.id_for_surface(&surface)?;
                let geometry = self.layout.geometry(id)?;
                Some((
                    window.clone(),
                    geometry.loc.to_i32_round(),
                    geometry.size.to_i32_round(),
                ))
            })
            .collect::<Vec<_>>();

        for (window, location, size) in placements {
            if let Some(toplevel) = window.toplevel()
                && window.geometry().size != size
            {
                toplevel.with_pending_state(|state| state.size = Some(size));
                toplevel.send_pending_configure();
            }
            self.space.map_element(window, location, false);
        }
        self.space.refresh();
    }

    pub fn sync_window_lifecycle(&mut self) -> bool {
        let dead_elements = self
            .space
            .elements()
            .filter(|window| {
                window.wl_surface().is_some_and(|surface| {
                    !surface.is_alive() || self.windows.id_for_surface(surface.as_ref()).is_none()
                })
            })
            .cloned()
            .collect::<Vec<_>>();
        let removed_elements = !dead_elements.is_empty();
        for window in dead_elements {
            self.space.unmap_elem(&window);
        }

        let mapped = self
            .space
            .elements()
            .filter_map(|window| {
                window
                    .wl_surface()
                    .as_ref()
                    .filter(|surface| surface.as_ref().is_alive())
                    .and_then(|surface| self.windows.id_for_surface(surface.as_ref()))
            })
            .collect::<Vec<_>>();
        let stale = self
            .windows
            .ids()
            .filter(|id| !mapped.contains(id))
            .collect::<Vec<_>>();
        if stale.is_empty() {
            if removed_elements {
                self.space.refresh();
            }
            return removed_elements;
        }

        for id in stale {
            self.layout.remove_window(id);
            self.windows.remove(id);
        }
        self.relayout();
        if let Some(id) = self.layout.focused_window() {
            self.focus_window(id);
        } else if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.set_focus(self, None, smithay::utils::SERIAL_COUNTER.next_serial());
        }
        true
    }
}
