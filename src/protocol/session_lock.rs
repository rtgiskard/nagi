use smithay::{
    backend::input::InputTime,
    output::Output,
    reexports::{
        wayland_protocols::ext::session_lock::v1::server::ext_session_lock_v1::ExtSessionLockV1,
        wayland_server::{
            Resource, backend::ObjectId, protocol::wl_output::WlOutput,
            protocol::wl_surface::WlSurface,
        },
    },
    utils::{Logical, SERIAL_COUNTER, Size},
    wayland::session_lock::{
        LockSurface, SessionLockHandler, SessionLockManagerState, SessionLocker,
    },
};

use crate::state::Nagi;

#[derive(Default)]
enum Phase {
    #[default]
    Unlocked,
    Pending(SessionLocker),
    Locked(ExtSessionLockV1),
    // A disconnected owner cannot authorize an unlock or transfer ownership.
    Abandoned,
}

#[derive(Default)]
pub(crate) struct SessionLock {
    phase: Phase,
    // Compare the actual outputs, not connector names reused after hotplug.
    surfaces: Vec<(Output, LockSurface)>,
    cleared: Vec<Output>,
}

impl SessionLock {
    pub(crate) fn active(&self) -> bool {
        !matches!(self.phase, Phase::Unlocked)
    }

    pub(crate) fn confirmed(&self) -> bool {
        matches!(self.phase, Phase::Locked(_) | Phase::Abandoned)
    }

    pub(super) fn output_for_root(&self, root: &WlSurface) -> Option<&Output> {
        self.surfaces
            .iter()
            .find_map(|(output, lock)| (lock.wl_surface() == root).then_some(output))
    }

    fn owner(&self) -> Option<&ExtSessionLockV1> {
        match &self.phase {
            Phase::Pending(locker) => Some(locker.ext_session_lock()),
            Phase::Locked(lock) => Some(lock),
            _ => None,
        }
    }

    pub(crate) fn surface_for(&self, output: &Output) -> Option<&LockSurface> {
        self.surfaces
            .iter()
            .find(|(o, _)| o == output)
            .map(|(_, s)| s)
    }

    pub(crate) fn frame_request(&self, output: &Output) -> Option<ObjectId> {
        match &self.phase {
            Phase::Pending(locker) if !self.cleared.contains(output) => {
                Some(locker.ext_session_lock().id())
            }
            _ => None,
        }
    }

    // A flip submitted before locking (or for a cancelled request) is not evidence.
    pub(crate) fn presented(&mut self, output: &Output, request: ObjectId) {
        if self.frame_request(output).as_ref() == Some(&request) {
            self.cleared.push(output.clone());
        }
    }

    fn all_outputs_cleared(&self, state: &Nagi) -> bool {
        let mut outputs = state.scene.outputs().peekable();
        outputs.peek().is_some()
            && outputs.all(|output| state.output_dark(output) || self.cleared.contains(output))
    }

    // Smithay keeps the role resource private but clears the configure history
    // on destruction, even when the wl_surface and its buffer survive.
    fn role_alive(lock: &LockSurface) -> bool {
        lock.alive()
            && smithay::wayland::compositor::with_states(lock.wl_surface(), |states| {
                let role = states
                    .data_map
                    .get::<smithay::wayland::session_lock::LockSurfaceData>()
                    .unwrap()
                    .lock()
                    .unwrap();
                role.last_acked.is_some() || !role.pending_configures.is_empty()
            })
    }

    fn configure(output: &Output, surface: &LockSurface) {
        let Some(mode) = output.current_mode() else {
            return;
        };
        let scale = output.current_scale().fractional_scale();
        super::set_tree_scale(surface.wl_surface(), || Some(scale));
        let physical = output.current_transform().transform_size(mode.size);
        let logical = physical.to_f64().to_logical(scale).to_i32_ceil::<i32>();
        let size: Size<u32, Logical> = (logical.w as u32, logical.h as u32).into();
        surface.with_pending_state(|state| state.size = Some(size));
        surface.send_configure();
    }
}

impl Nagi {
    pub(crate) fn session_lock_active(&self) -> bool {
        self.session_lock.active()
    }

    pub(crate) fn session_lock_surface(&self, output: &Output) -> Option<&LockSurface> {
        self.session_lock.surface_for(output)
    }

    pub(crate) fn lock_input_surface(&self) -> Option<WlSurface> {
        if !matches!(self.session_lock.phase, Phase::Locked(_)) {
            return None;
        }
        let surface = self.session_lock.surface_for(self.scene.output()?)?;
        (surface.alive() && surface.with_committed_state(|s| s.is_some()))
            .then(|| surface.wl_surface().clone())
    }

    pub(crate) fn refresh_session_lock(&mut self) {
        match &self.session_lock.phase {
            Phase::Unlocked | Phase::Abandoned => return,
            Phase::Pending(locker) if !locker.ext_session_lock().is_alive() => {
                self.unlock();
                return;
            }
            Phase::Locked(lock) if !lock.is_alive() => {
                self.session_lock.phase = Phase::Abandoned;
                self.session_lock.surfaces.clear();
                self.block_input();
                self.request_redraw();
                return;
            }
            Phase::Pending(_) if self.session_lock.all_outputs_cleared(self) => {
                let Phase::Pending(locker) = std::mem::take(&mut self.session_lock.phase) else {
                    unreachable!()
                };
                self.session_lock.phase = Phase::Locked(locker.ext_session_lock().clone());
                self.session_lock.cleared.clear();
                locker.lock();
            }
            _ => {}
        }
        let focus = self.lock_input_surface();
        let keyboard = self.seat.get_keyboard().expect("keyboard device");
        if keyboard.current_focus() != focus {
            keyboard.set_focus(self, focus, SERIAL_COUNTER.next_serial());
        }
        // Lock activation and output changes clear or replace pointer focus;
        // establish the lock owner before a stationary axis/button event.
        if let Some(pointer) = self.seat.get_pointer()
            && pointer.current_focus() != self.lock_input_surface()
        {
            self.lock_motion(pointer.current_location(), InputTime::now());
        }
    }

    pub(crate) fn configure_lock_output(&self, output: &Output) {
        if let Some(surface) = self.session_lock.surface_for(output) {
            SessionLock::configure(output, surface);
        }
    }

    fn retain_lock_surfaces(&mut self, keep: impl Fn(&Output, &LockSurface) -> bool) -> bool {
        let surfaces = &mut self.session_lock.surfaces;
        let before = surfaces.len();
        let mut lost_target = false;
        surfaces.retain(|(output, role)| {
            let retain = keep(output, role);
            lost_target |= !retain && self.scene.is_active_output(output);
            retain
        });
        // A lock surface owns every input stream while it is presented. Retiring
        // only the role can leave a pointer grab, keyboard hold, or touch contact
        // targeting a dead surface until the backend happens to send a release.
        if lost_target && matches!(self.session_lock.phase, Phase::Locked(_)) {
            self.block_input();
        }
        before != self.session_lock.surfaces.len()
    }

    pub(super) fn lock_role_destroyed(&mut self) {
        // Retire before a resize can repopulate the history or a nested redraw
        // can sample the old buffer, both possible before finish_dispatch.
        if self.retain_lock_surfaces(|_, lock| SessionLock::role_alive(lock)) {
            self.request_redraw();
        }
    }

    pub(crate) fn session_lock_surface_destroyed(&mut self, surface: &WlSurface) {
        if self.retain_lock_surfaces(|_, lock| lock.wl_surface() != surface) {
            self.request_redraw();
        }
    }

    pub(crate) fn session_lock_output_removed(&mut self, output: &Output) {
        self.retain_lock_surfaces(|o, _| o != output);
        self.session_lock.cleared.retain(|o| o != output);
    }
}

impl SessionLockHandler for Nagi {
    fn lock_state(&mut self) -> &mut SessionLockManagerState {
        &mut self.session_lock_state
    }

    fn lock(&mut self, confirmation: SessionLocker) {
        if self.session_lock.active() {
            return;
        }
        self.session_lock.phase = Phase::Pending(confirmation);
        self.sync_text_input();
        self.dismiss_overview();
        self.screencopy.cancel();
        self.capture.cancel();
        self.block_input();
        self.request_redraw();
    }

    fn unlock(&mut self) {
        // Release keys held at unlock before restoring any desktop focus.
        self.block_input();
        self.session_lock = SessionLock::default();
        self.refresh_keyboard_root(SERIAL_COUNTER.next_serial());
        self.sync_text_input();
        self.invalidate_pointer();
        self.request_redraw();
    }

    fn new_surface(&mut self, surface: LockSurface, output: WlOutput) {
        if self.session_lock.owner() != Some(surface.ext_session_lock()) {
            return;
        }
        let Some(output) = Output::from_resource(&output) else {
            return;
        };
        if !self.scene.outputs().any(|candidate| candidate == &output) {
            return;
        }
        SessionLock::configure(&output, &surface);
        self.retain_lock_surfaces(|o, _| o != &output);
        self.session_lock.surfaces.push((output, surface));
        self.request_redraw();
    }

    fn lock_destroyed(&mut self, lock: &ExtSessionLockV1) {
        if matches!(&self.session_lock.phase, Phase::Pending(p) if p.ext_session_lock() == lock) {
            self.unlock();
        }
    }
}

#[cfg(test)]
mod tests;
