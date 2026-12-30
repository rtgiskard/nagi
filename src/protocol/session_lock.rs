use std::collections::{HashMap, HashSet};

use smithay::{
    output::Output,
    reexports::{
        wayland_protocols::ext::session_lock::v1::server::ext_session_lock_v1::ExtSessionLockV1,
        wayland_server::{
            Resource, protocol::wl_output::WlOutput, protocol::wl_surface::WlSurface,
        },
    },
    utils::{Logical, Size},
    wayland::session_lock::{
        LockSurface, SessionLockHandler, SessionLockManagerState, SessionLocker,
    },
};

use crate::{output::OutputId, state::Nagi};

#[derive(Default)]
pub(crate) struct SessionLock {
    pending: Option<SessionLocker>,
    locked: bool,
    active_lock: Option<ExtSessionLockV1>,
    surfaces: HashMap<OutputId, LockSurface>,
    cleared: HashSet<OutputId>,
}

impl SessionLock {
    pub(crate) fn active(&self) -> bool {
        self.locked || self.pending.is_some()
    }

    pub(crate) fn surface_for(&self, output: &Output) -> Option<&LockSurface> {
        self.surfaces.get(&OutputId(output.name().into()))
    }

    fn owns_surface(&self, surface: &LockSurface) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|locker| locker.ext_session_lock() == surface.ext_session_lock())
            || self
                .active_lock
                .as_ref()
                .is_some_and(|lock| lock == surface.ext_session_lock())
    }

    fn all_outputs_cleared(&self, state: &Nagi) -> bool {
        let outputs = state
            .scene
            .outputs()
            .map(|output| OutputId(output.name().into()));
        all_outputs_cleared(&self.cleared, outputs)
    }

    fn output_size(output: &Output) -> Option<Size<u32, Logical>> {
        let mode = output.current_mode()?;
        let physical = output.current_transform().transform_size(mode.size);
        let logical = physical
            .to_f64()
            .to_logical(output.current_scale().fractional_scale())
            .to_i32_ceil::<i32>();
        (logical.w > 0 && logical.h > 0).then(|| (logical.w as u32, logical.h as u32).into())
    }

    fn try_confirm(&mut self, state: &mut Nagi) {
        if self.locked || !self.all_outputs_cleared(state) {
            return;
        }
        let Some(locker) = self.pending.take() else {
            return;
        };
        self.active_lock = Some(locker.ext_session_lock().clone());
        locker.lock();
        self.locked = true;
        state.focus_session_lock_surface();
    }

    fn frame_submitted(&mut self, state: &mut Nagi, output: &Output, submitted: bool) {
        if !submitted || !self.active() {
            return;
        }
        self.cleared.insert(OutputId(output.name().into()));
        self.try_confirm(state);
    }

    fn remove_output(&mut self, output: &Output) {
        let id = OutputId(output.name().into());
        self.surfaces.remove(&id);
        self.cleared.remove(&id);
    }

    fn remove_surface(&mut self, surface: &WlSurface) -> bool {
        let before = self.surfaces.len();
        self.surfaces
            .retain(|_, lock| lock.wl_surface() != surface && lock.alive());
        before != self.surfaces.len()
    }
}

impl Nagi {
    pub(crate) fn session_lock_active(&self) -> bool {
        self.session_lock.active()
    }

    pub(crate) fn session_lock_surface(&self, output: &Output) -> Option<&LockSurface> {
        self.session_lock.surface_for(output)
    }

    pub(crate) fn session_lock_surfaces_snapshot(&self) -> HashMap<OutputId, LockSurface> {
        self.session_lock.surfaces.clone()
    }

    pub(crate) fn session_lock_prune_dead(&mut self) {
        let pending_dead = self
            .session_lock
            .pending
            .as_ref()
            .is_some_and(|locker| !locker.ext_session_lock().is_alive());
        let active_dead = self
            .session_lock
            .active_lock
            .as_ref()
            .is_some_and(|lock| !lock.is_alive());
        if !pending_dead && !active_dead {
            return;
        }
        let was_locked = self.session_lock.locked;
        self.session_lock.pending = None;
        self.session_lock.locked = false;
        self.session_lock.active_lock = None;
        self.session_lock.surfaces.clear();
        self.session_lock.cleared.clear();
        if was_locked {
            self.refresh_keyboard_root(smithay::utils::SERIAL_COUNTER.next_serial());
        }
        self.invalidate_pointer();
        self.request_redraw();
    }

    pub(crate) fn session_lock_frame_submitted(&mut self, output: &Output, submitted: bool) {
        let mut lock = std::mem::take(&mut self.session_lock);
        lock.frame_submitted(self, output, submitted);
        self.session_lock = lock;
    }

    pub(crate) fn session_lock_surface_commit(&mut self, surface: &WlSurface) {
        if self
            .session_lock
            .surfaces
            .values()
            .any(|lock| lock.wl_surface() == surface)
        {
            if self.session_lock.locked {
                self.focus_session_lock_surface();
            }
            self.request_redraw();
        }
    }

    pub(crate) fn focus_session_lock_surface(&mut self) {
        let Some(output) = self.scene.output() else {
            return;
        };
        let Some(surface) = self
            .session_lock
            .surface_for(output)
            .filter(|surface| surface.with_cached_state(|state| state.last_acked.is_some()))
        else {
            return;
        };
        self.seat
            .get_keyboard()
            .expect("keyboard device")
            .set_focus(
                self,
                Some(surface.wl_surface().clone()),
                smithay::utils::SERIAL_COUNTER.next_serial(),
            );
    }

    pub(crate) fn session_lock_surface_destroyed(&mut self, surface: &WlSurface) {
        if self.session_lock.remove_surface(surface) {
            self.request_redraw();
        }
    }

    pub(crate) fn session_lock_output_removed(&mut self, output: &Output) {
        self.session_lock.remove_output(output);
    }

    pub(crate) fn session_lock_blocked_input(&mut self) {
        self.block_input();
    }
}

fn all_outputs_cleared(
    cleared: &HashSet<OutputId>,
    outputs: impl IntoIterator<Item = OutputId>,
) -> bool {
    let mut any = false;
    for output in outputs {
        any = true;
        if !cleared.contains(&output) {
            return false;
        }
    }
    any
}

impl SessionLockHandler for Nagi {
    fn lock_state(&mut self) -> &mut SessionLockManagerState {
        &mut self.session_lock_state
    }

    fn lock(&mut self, confirmation: SessionLocker) {
        // Smithay drops a rejected locker and reports failure to its client.
        if self.session_lock.active() {
            return;
        }
        self.session_lock.pending = Some(confirmation);
        self.dismiss_overview();
        self.session_lock.cleared.clear();
        self.screencopy.cancel();
        self.session_lock_blocked_input();
        self.request_redraw();
    }

    fn unlock(&mut self) {
        self.session_lock.pending = None;
        self.session_lock.locked = false;
        self.session_lock.active_lock = None;
        self.session_lock.surfaces.clear();
        self.session_lock.cleared.clear();
        self.refresh_keyboard_root(smithay::utils::SERIAL_COUNTER.next_serial());
        self.invalidate_pointer();
        self.request_redraw();
    }

    fn new_surface(&mut self, surface: LockSurface, output: WlOutput) {
        if !self.session_lock.owns_surface(&surface) {
            return;
        }
        let Some(output) = Output::from_resource(&output) else {
            return;
        };
        if !self.scene.outputs().any(|candidate| candidate == &output) {
            return;
        }
        if let Some(size) = SessionLock::output_size(&output) {
            surface.with_pending_state(|state| state.size = Some(size));
        }
        surface.send_configure();
        self.session_lock
            .surfaces
            .insert(OutputId(output.name().into()), surface);
        self.request_redraw();
    }

    fn ack_configure(
        &mut self,
        surface: WlSurface,
        _configure: smithay::wayland::session_lock::LockSurfaceConfigure,
    ) {
        self.session_lock_surface_commit(&surface);
    }

    fn lock_destroyed(&mut self, lock: &ExtSessionLockV1) {
        let pending = self
            .session_lock
            .pending
            .as_ref()
            .is_some_and(|pending| pending.ext_session_lock() == lock);
        if pending {
            self.session_lock.pending = None;
            self.session_lock.active_lock = None;
            self.session_lock.surfaces.clear();
            self.session_lock.cleared.clear();
            self.refresh_keyboard_root(smithay::utils::SERIAL_COUNTER.next_serial());
            self.invalidate_pointer();
            self.request_redraw();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(name: &str) -> OutputId {
        OutputId(name.into())
    }

    #[test]
    fn confirmation_waits_for_every_active_output() {
        let outputs = [id("DP-1"), id("DP-2")];
        let mut cleared = HashSet::new();
        assert!(!all_outputs_cleared(&cleared, outputs.iter().cloned()));
        cleared.insert(id("DP-1"));
        assert!(!all_outputs_cleared(&cleared, outputs.iter().cloned()));
        cleared.insert(id("DP-2"));
        assert!(all_outputs_cleared(&cleared, outputs.iter().cloned()));
    }

    #[test]
    fn confirmation_requires_an_active_output() {
        assert!(!all_outputs_cleared(
            &HashSet::new(),
            std::iter::empty::<OutputId>(),
        ));
    }
}
