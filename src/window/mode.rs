use super::{Mapping, WindowId, WindowRegistry, WindowState};
use crate::state::Nagi;
use smithay::{
    reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State,
    utils::{Logical, Size},
    wayland::shell::xdg::{ToplevelState, ToplevelSurface},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Maximize,
    Fullscreen,
}

// Fullscreen temporarily overrides maximization, not the underlying tile.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Modes {
    maximized: bool,
    fullscreen: bool,
}

impl Modes {
    pub(super) fn effective(self) -> Option<Mode> {
        if self.fullscreen {
            Some(Mode::Fullscreen)
        } else if self.maximized {
            Some(Mode::Maximize)
        } else {
            None
        }
    }

    pub(super) fn active(self) -> bool {
        self.effective().is_some()
    }

    pub(super) fn size(self, layout: &crate::layout::LayoutState) -> Option<Size<i32, Logical>> {
        if self.fullscreen {
            layout.cover_size()
        } else {
            let size = layout.work_area().size;
            (!size.is_empty()).then(|| size.to_i32_ceil())
        }
    }

    pub(super) fn opening(mut self, policy: &crate::config::windows::OpenPolicy) -> Self {
        self.maximized = policy.maximized.unwrap_or(self.maximized);
        self.fullscreen = policy.fullscreen.unwrap_or(self.fullscreen);
        self
    }

    fn change(&mut self, mode: Mode, enable: Option<bool>) {
        let flag = match mode {
            Mode::Maximize => &mut self.maximized,
            Mode::Fullscreen => &mut self.fullscreen,
        };
        *flag = enable.unwrap_or(!*flag);
    }

    pub(super) fn apply(self, state: &mut ToplevelState) -> bool {
        let mut changed = false;
        let effective = self.effective();
        for (flag, mode) in [
            (State::Fullscreen, Mode::Fullscreen),
            (State::Maximized, Mode::Maximize),
        ] {
            changed |= if effective == Some(mode) {
                state.states.set(flag)
            } else {
                state.states.unset(flag)
            };
        }
        changed
    }
}

impl WindowState {
    pub(super) fn update_tiled_state(&mut self, tiled: bool) {
        let surface = self.toplevel();
        let changed = surface.with_pending_state(|state| {
            let mut changed = false;
            for flag in [
                State::TiledLeft,
                State::TiledRight,
                State::TiledTop,
                State::TiledBottom,
            ] {
                changed |= if tiled {
                    state.states.set(flag)
                } else {
                    state.states.unset(flag)
                };
            }
            changed
        });
        if changed && let Some(resize) = &self.resize {
            let latest = resize.latest;
            surface.with_pending_state(|state| state.size = latest);
            if let Some(serial) = surface.send_pending_configure() {
                self.resize.as_mut().unwrap().serial = serial;
            }
        }
    }
}

impl WindowRegistry {
    pub(crate) fn set_resizing(&mut self, id: WindowId, active: bool) {
        let window = self.windows.get_mut(&id).unwrap();
        // The last configure must clear Resizing with the latest requested
        // size, even when the previous interactive resize is still in flight.
        let queued = if active { None } else { window.resize.take() };
        let surface = window.toplevel();
        surface.with_pending_state(|state| {
            if active {
                state.states.set(State::Resizing);
            } else {
                state.states.unset(State::Resizing);
            }
            if let Some(resize) = queued {
                state.size = resize.latest;
            }
        });
        surface.send_pending_configure();
    }

    pub(crate) fn fullscreen(&self, id: WindowId) -> bool {
        self.windows[&id].modes.fullscreen
    }

    pub(crate) fn mode_enabled(&self, id: WindowId, mode: Mode) -> bool {
        let modes = self.windows[&id].modes;
        match mode {
            Mode::Fullscreen => modes.fullscreen,
            Mode::Maximize => modes.maximized,
        }
    }

    pub(crate) fn covers_output(&self, id: WindowId) -> bool {
        self.windows.get(&id).is_some_and(|s| s.modes.active())
    }
}

impl WindowState {
    pub(super) fn restore_mode(&mut self, size: Option<Size<i32, Logical>>) {
        self.modes = Modes::default();
        self.configure_mode(size);
    }

    // State transitions require a configure even with a size-only request
    // in flight. Its replacement must retire the old queued resize target.
    pub(super) fn configure_mode(&mut self, size: Option<Size<i32, Logical>>) {
        let surface = self.toplevel();
        surface.with_pending_state(|pending| {
            self.modes.apply(pending);
            pending.size = size;
        });
        surface.send_configure();
        // Clients need not commit a new buffer in response to a state change.
        // Only a size-only configure can start the coalescing wait.
        self.resize = None;
    }
}

impl Nagi {
    pub(crate) fn client_fullscreen(
        &mut self,
        surface: ToplevelSurface,
        output: Option<&smithay::output::Output>,
    ) {
        let Some(id) = self.scene.windows.id_for_surface(surface.wl_surface()) else {
            return;
        };
        let preferred = output
            .and_then(|output| self.scene.output_id(output))
            .cloned();
        if !self.scene.windows.mapped(id) {
            self.scene
                .windows
                .windows
                .get_mut(&id)
                .unwrap()
                .fullscreen_output = preferred;
        } else if let Some(output) = preferred
            && self.focused_window() == Some(id)
            && self.scene.layout.focused_window() == Some(id)
            && self.scene.layout.active_output() != Some(&output)
        {
            // An output argument is a preference, not authority to activate a
            // background client or break a seat grab. Fall back to this output.
            self.navigate_output(
                &output,
                Some(crate::layout::OutputItem::Selection(
                    crate::layout::Selection::Window,
                )),
            );
        }
        self.set_mode(id, Mode::Fullscreen, Some(true));
    }

    pub(crate) fn client_mode(&mut self, surface: ToplevelSurface, mode: Mode, enable: bool) {
        if let Some(id) = self.scene.windows.id_for_surface(surface.wl_surface()) {
            self.set_mode(id, mode, Some(enable));
        }
    }

    pub(crate) fn set_mode(&mut self, id: WindowId, mode: Mode, enable: Option<bool>) -> bool {
        let focused = self.scene.layout.focused_window() == Some(id);
        if focused {
            self.cancel_window_drag();
        }
        let window = self.scene.windows.windows.get_mut(&id).unwrap();
        let mapped = matches!(window.mapping, Mapping::Mapped);
        if mapped && !focused && enable == Some(true) {
            // A background request is not permission to activate a window.
            window.toplevel().send_configure();
            return false;
        }
        let old = window.modes;
        window.modes.change(mode, enable);
        window.update_tiled_state(!self.scene.layout.is_floating(id) && !window.modes.active());
        if !window.modes.fullscreen {
            window.fullscreen_output = None;
        }
        if matches!(window.mapping, Mapping::AwaitingCommit) {
            return true;
        }
        if !mapped {
            // A repeated fullscreen request can change the target even when
            // the mode flags are identical and no buffer has arrived yet.
            let (_, output, _) = self.scene.opening_placement(id);
            self.set_opening_scale(
                self.scene.windows.windows[&id].toplevel().wl_surface(),
                output.as_ref(),
            );
            let window = self.scene.windows.windows.get_mut(&id).unwrap();
            let size = |layout: &mut crate::layout::LayoutState| {
                if window.modes.active() {
                    window.modes.size(layout)
                } else {
                    layout.new_window_size(window.limits)
                }
            };
            let layout = &mut self.scene.layout;
            window.configure_mode(match output {
                Some(output) => layout.with_output(&output, size),
                None => size(layout),
            });
            return true;
        }
        if old.effective() == window.modes.effective() {
            if enable.is_some() {
                window.toplevel().send_configure();
            }
            return true;
        }
        let (background, size) = self.scene.layout.with_window(id, |layout| {
            if window.modes.active() {
                window.modes.size(layout)
            } else {
                layout.target_size(id)
            }
        });
        window.configure_mode(size);
        if focused {
            self.scene.snap_to_target();
            self.refresh_keyboard_root(smithay::utils::SERIAL_COUNTER.next_serial());
        }
        if let Some(output) = background {
            self.background_layout_changed(&output);
        } else {
            self.active_layout_changed();
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn maximization_respects_panels_but_fullscreen_owns_the_output() {
        let mut layout = crate::layout::LayoutState::default();
        layout.set_viewport((1000., 800.).into());
        layout.set_work_area(smithay::utils::Rectangle::new(
            (20., 36.).into(),
            (980., 764.).into(),
        ));
        let mut modes = Modes::default();
        modes.change(Mode::Maximize, None);
        assert_eq!(modes.size(&layout), Some((980, 764).into()));
        modes.change(Mode::Fullscreen, None);
        assert_eq!(modes.size(&layout), Some((1000, 800).into()));
        modes.change(Mode::Fullscreen, None);
        assert_eq!(modes.size(&layout), Some((980, 764).into()));
    }

    #[test]
    fn exiting_fullscreen_restores_maximization_until_the_client_unsets_it() {
        let mut modes = Modes::default();
        let mut state = ToplevelState::default();
        modes.change(Mode::Maximize, Some(true));
        modes.change(Mode::Fullscreen, None);
        modes.apply(&mut state);
        assert!(state.states.contains(State::Fullscreen));
        assert!(!state.states.contains(State::Maximized));
        modes.change(Mode::Fullscreen, Some(false));
        modes.apply(&mut state);
        assert!(!state.states.contains(State::Fullscreen));
        assert!(state.states.contains(State::Maximized));
        modes.change(Mode::Maximize, None);
        modes.apply(&mut state);
        assert!(!state.states.contains(State::Maximized));
    }
}
