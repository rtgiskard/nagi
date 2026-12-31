#[cfg(test)]
mod tests;

use smithay::{
    reexports::{
        calloop::LoopHandle,
        wayland_server::{DisplayHandle, protocol::wl_surface::WlSurface},
    },
    wayland::{
        idle_inhibit::{IdleInhibitHandler, IdleInhibitManagerState},
        idle_notify::{IdleNotifierHandler, IdleNotifierState},
    },
};

use crate::state::Nagi;

pub(crate) struct Idle {
    notifier: IdleNotifierState<Nagi>,
    // Each resource owns one entry, even if its surface already inhibits.
    inhibitors: Vec<WlSurface>,
}

impl Idle {
    pub(crate) fn new(display: &DisplayHandle, events: LoopHandle<'static, Nagi>) -> Self {
        IdleInhibitManagerState::new::<Nagi>(display);
        Self {
            notifier: IdleNotifierState::new(display, events),
            inhibitors: Vec::new(),
        }
    }

    pub(super) fn surface_destroyed(&mut self, surface: &WlSurface) {
        self.inhibitors.retain(|current| current != surface);
    }
}

impl IdleNotifierHandler for Nagi {
    fn idle_notifier_state(&mut self) -> &mut IdleNotifierState<Self> {
        &mut self.idle.notifier
    }
}

impl IdleInhibitHandler for Nagi {
    fn inhibit(&mut self, surface: WlSurface) {
        self.idle.inhibitors.push(surface);
    }

    fn uninhibit(&mut self, surface: WlSurface) {
        let inhibitors = &mut self.idle.inhibitors;
        if let Some(index) = inhibitors.iter().position(|current| *current == surface) {
            inhibitors.swap_remove(index);
        }
    }
}

impl Nagi {
    pub(crate) fn idle_activity(&mut self) {
        self.idle.notifier.notify_activity(&self.seat);
    }

    // Evaluate after the dispatch batch. An inhibitor must not keep the
    // screen awake after its desktop has been hidden behind the lock.
    pub(crate) fn refresh_idle_inhibition(&mut self) {
        let inhibited = !self.session_lock_active()
            && self.idle.inhibitors.iter().any(|surface| {
                self.scene.outputs().any(|output| {
                    !self.output_dark(output) && self.scene.surface_visible_on(surface, output)
                })
            });
        self.idle.notifier.set_is_inhibited(inhibited);
    }
}
