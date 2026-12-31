#[cfg(test)]
mod tests;

use crate::{
    scene::{Hit, SurfaceMapping},
    state::Nagi,
};
use smithay::{
    input::pointer::PointerHandle,
    reexports::wayland_server::{DisplayHandle, protocol::wl_surface::WlSurface},
    utils::{IsAlive, Logical, Point},
    wayland::{
        compositor::{RegionAttributes, SurfaceAttributes, add_post_commit_hook, with_states},
        keyboard_shortcuts_inhibit::{
            KeyboardShortcutsInhibitHandler, KeyboardShortcutsInhibitState,
            KeyboardShortcutsInhibitor, KeyboardShortcutsInhibitorSeat,
        },
        pointer_constraints::{
            ConstraintRemove, PointerConstraint, PointerConstraintsHandler,
            PointerConstraintsState, with_pointer_constraint,
        },
        relative_pointer::RelativePointerManagerState,
    },
};

type Position = Point<f64, Logical>;

pub(crate) struct ClientInput {
    shortcuts: KeyboardShortcutsInhibitState,
    // Smithay tracks protocol objects over their whole lifetime. Only the
    // current focus can own the seat, even if several objects are active.
    inhibitor: Option<KeyboardShortcutsInhibitor>,
    constraint: Option<ActiveConstraint>,
    released: bool,
}

struct ActiveConstraint {
    surface: WlSurface,
    mapping: SurfaceMapping,
    locked: bool,
}

impl ClientInput {
    pub(crate) fn new(display: &DisplayHandle) -> Self {
        RelativePointerManagerState::new::<Nagi>(display);
        PointerConstraintsState::new::<Nagi>(display);
        Self {
            shortcuts: KeyboardShortcutsInhibitState::new::<Nagi>(display),
            inhibitor: None,
            constraint: None,
            released: false,
        }
    }

    pub(crate) fn inhibited(&self) -> bool {
        self.inhibitor
            .as_ref()
            .is_some_and(|i| i.wl_surface().alive())
    }

    pub(crate) fn constrained(&self) -> bool {
        self.constraint.is_some()
    }

    pub(crate) fn locked_target(&self, current: Position) -> Option<(WlSurface, Position)> {
        let capture = self.constraint.as_ref()?;
        capture
            .locked
            .then(|| (capture.surface.clone(), capture.mapping.offset(current)))
    }
}

impl Nagi {
    fn inhibit_shortcuts(&mut self, inhibitor: KeyboardShortcutsInhibitor) {
        // A popup grab can have temporary keyboard focus even though the
        // underlying window is still selected. Its own routing takes priority.
        if self.keyboard_root_surface().as_ref() != Some(inhibitor.wl_surface()) {
            return;
        }
        self.cancel_key_repeat();
        inhibitor.activate();
        self.client_input.inhibitor = Some(inhibitor);
    }

    pub(crate) fn client_input_focus(&mut self, focused: Option<&WlSurface>) {
        // The inhibitor protocol explicitly forbids sending inactive on
        // loss of focus. Drop just the effective grant, not the object.
        self.client_input.inhibitor = None;
        self.client_input.released = false;
        self.deactivate_constraint();
        if !self.session_lock_active()
            && let Some(surface) = focused
        {
            if let Some(inhibitor) = self.seat.keyboard_shortcuts_inhibitor_for_surface(surface) {
                self.inhibit_shortcuts(inhibitor);
            }
            // Focus callbacks run under the keyboard lock; re-evaluate the
            // surface under a stationary pointer outside that callback.
            self.recheck_pointer();
        }
    }

    pub(crate) fn release_client_input(&mut self) -> bool {
        if !self.client_input.constrained() && !self.client_input.inhibited() {
            return false;
        }
        if let Some(inhibitor) = self.client_input.inhibitor.take() {
            inhibitor.inactivate();
        }
        self.deactivate_constraint();
        self.client_input.released = true;
        true
    }

    fn deactivate_constraint(&mut self) {
        if let Some(active) = self.client_input.constraint.take() {
            let pointer = self.seat.get_pointer().unwrap();
            with_pointer_constraint(&active.surface, &pointer, |constraint| {
                if let Some(constraint) = constraint {
                    constraint.deactivate();
                }
            });
        }
    }

    pub(crate) fn pending_constraint(&self, pointer: &PointerHandle<Self>) -> bool {
        !self.client_input.constrained()
            && self.allows_constraint()
            && pointer
                .current_focus()
                .is_some_and(|surface| with_pointer_constraint(&surface, pointer, |c| c.is_some()))
    }

    fn allows_constraint(&self) -> bool {
        !self.client_input.released
            && !self.session_lock_active()
            && !self.scene.overview.open()
            && self.popup_grab.is_none()
            && self.drag.is_none()
    }

    // The hit already incorporates surface input, stacking and rounded
    // clipping. Use its inverse projection, not an integer window origin.
    pub(crate) fn activate_constraint(
        &mut self,
        pointer: &PointerHandle<Self>,
        hit: &Hit,
        location: Position,
    ) {
        if self.client_input.constrained() || !self.allows_constraint() {
            return;
        }
        let surface = &hit.surface;
        let local = hit.mapping.local(location);
        // with_pointer_constraint holds the surface mutex. Resolve the
        // subsurface root only after releasing it, never inside the closure.
        if !with_pointer_constraint(surface, pointer, |constraint| {
            constraint.is_some_and(|c| {
                c.region()
                    .is_none_or(|region| region.contains(local.to_i32_floor()))
            })
        }) || pointer.current_focus().as_ref() != Some(surface)
            || self.seat.get_keyboard().unwrap().current_focus().as_ref()
                != Some(crate::window::tree_root(surface).as_ref())
        {
            return;
        }
        with_pointer_constraint(surface, pointer, |constraint| {
            let constraint = constraint.unwrap();
            constraint.activate();
            self.client_input.constraint = Some(ActiveConstraint {
                surface: surface.clone(),
                mapping: hit.mapping,
                locked: matches!(&*constraint, PointerConstraint::Locked(_)),
            });
        });
    }

    // Even a callback-only commit can change the constraint region. A lock
    // still in force suppresses wl_pointer.motion, including synthetic ones.
    pub(crate) fn retain_lock(
        &mut self,
        pointer: &PointerHandle<Self>,
        hit: Option<&Hit>,
        current: Position,
    ) -> bool {
        let allowed = self.allows_constraint();
        let Some(active) = self.client_input.constraint.as_mut() else {
            return false;
        };
        if allowed
            && let Some(hit) = hit
            && hit.surface == active.surface
            && with_pointer_constraint(&hit.surface, pointer, |constraint| {
                constraint.is_some_and(|c| {
                    c.region()
                        .is_none_or(|r| r.contains(hit.mapping.local(current).to_i32_floor()))
                })
            })
        {
            active.mapping = hit.mapping;
            return active.locked;
        }
        self.deactivate_constraint();
        false
    }

    pub(crate) fn confine_pointer(
        &self,
        pointer: &PointerHandle<Self>,
        current: Position,
        desired: Position,
    ) -> Position {
        let Some(active) = &self.client_input.constraint else {
            return desired;
        };
        let mapping = active.mapping;
        let mut local = mapping.local(current);
        let mut dest = mapping.local(desired);
        // The input region defaults to the whole surface. Clip large
        // movements to its last addressable coordinate rather than dropping
        // a whole event when the destination is past the far edge.
        if let Some(Some(view)) = smithay::backend::renderer::utils::with_renderer_surface_state(
            &active.surface,
            |state| state.view(),
        ) {
            dest.x = dest.x.clamp(0., f64::from(view.dst.w) - 1. / 256.);
            dest.y = dest.y.clamp(0., f64::from(view.dst.h) - 1. / 256.);
        }
        // Slide along edges. Process each axis against both regions before
        // advancing the other, so a diagonal cannot jump across a hole.
        for vertical in [false, true] {
            let mut next = if vertical { dest.y } else { dest.x };
            if next == if vertical { local.y } else { local.x } {
                continue;
            }
            with_pointer_constraint(&active.surface, pointer, |constraint| {
                if let Some(region) = constraint.as_ref().and_then(|c| c.region()) {
                    next = clip_axis(region, local, next, vertical);
                }
            });
            with_states(&active.surface, |states| {
                if let Some(region) = &states
                    .cached_state
                    .get::<SurfaceAttributes>()
                    .current()
                    .input_region
                {
                    next = clip_axis(region, local, next, vertical);
                }
            });
            let mut candidate = local;
            if vertical {
                candidate.y = next
            } else {
                candidate.x = next
            }
            if candidate != local
                && self
                    .scene
                    .hit(mapping.global(candidate))
                    .is_some_and(|hit| hit.surface == active.surface)
            {
                local = candidate;
            }
        }
        mapping.global(local)
    }
}

// A wl_region is an ordered union/difference. Membership can only change
// at a rectangle edge. Check the first pixel across each crossed edge even
// when the endpoint is inside a different component of the region.
fn clip_axis(region: &RegionAttributes, from: Position, to: f64, vertical: bool) -> f64 {
    let (start, other) = if vertical {
        (from.y, from.x)
    } else {
        (from.x, from.y)
    };
    let forward = to > start;
    let mut end = to;
    for (_, rect) in &region.rects {
        let (axis, size, cross, span) = if vertical {
            (rect.loc.y, rect.size.h, rect.loc.x, rect.size.w)
        } else {
            (rect.loc.x, rect.size.w, rect.loc.y, rect.size.h)
        };
        if other < f64::from(cross) || other >= f64::from(cross) + f64::from(span) {
            continue;
        }
        for edge in [f64::from(axis), f64::from(axis) + f64::from(size)] {
            if !(if forward {
                start < edge && edge <= end
            } else {
                end < edge && edge <= start
            }) {
                continue;
            }
            let beyond = if forward { edge } else { edge - 1. };
            let probe = if vertical {
                (other, beyond)
            } else {
                (beyond, other)
            };
            if !region.contains(Position::from(probe).to_i32_floor()) {
                // Stay on the interior side after Wayland fixed conversion.
                end = if forward {
                    (edge - 1. / 256.).max(start)
                } else {
                    (edge + 1e-9).min(start)
                };
            }
        }
    }
    end
}

impl PointerConstraintsHandler for Nagi {
    fn new_constraint(&mut self, surface: &WlSurface, pointer: &PointerHandle<Self>) {
        struct WatchingRegion;
        if with_states(surface, |states| {
            states.data_map.insert_if_missing(|| WatchingRegion)
        }) {
            add_post_commit_hook(surface, |state: &mut Self, _, surface| {
                let pointer = state.seat.get_pointer().unwrap();
                if pointer.current_focus().as_ref() != Some(surface) {
                    return;
                }
                let current = pointer.current_location();
                // No geometry work on every frame of a game with a lock.
                // Ordinary surface/input changes already invalidate the hit.
                let changed = with_pointer_constraint(surface, &pointer, |constraint| {
                    constraint.is_some_and(|c| {
                        let Some(active) = &state.client_input.constraint else {
                            return true;
                        };
                        c.region().is_some_and(|region| {
                            !region.contains(active.mapping.local(current).to_i32_floor())
                        })
                    })
                });
                if changed {
                    state.recheck_pointer();
                }
            });
        }
        if pointer.current_focus().as_ref() == Some(surface) {
            let location = pointer.current_location();
            if let Some(hit) = self.scene.hit(location)
                && hit.surface == *surface
            {
                self.activate_constraint(pointer, &hit, location);
            }
        }
    }

    fn remove_constraint(
        &mut self,
        surface: &WlSurface,
        _: &PointerHandle<Self>,
        removal: ConstraintRemove,
    ) {
        // PointerLeave is called under Smithay's pointer lock. It already
        // deactivated the object and must never cause a reentrant warp.
        let Some(active) = self
            .client_input
            .constraint
            .take_if(|c| c.surface == *surface)
        else {
            return;
        };
        if let ConstraintRemove::Destroyed(PointerConstraint::Locked(lock)) = removal
            && let Some(hint) = lock.cursor_position_hint()
            && self.allows_constraint()
            && surface.alive()
            && let Some(mapping) = self.scene.surface_mapping(&active.surface)
        {
            let position = mapping.global(hint);
            if self
                .scene
                .hit(position)
                .is_some_and(|hit| hit.surface == *surface)
            {
                self.pointer_absolute(smithay::backend::input::InputTime::now(), position);
            }
        }
    }
}

impl KeyboardShortcutsInhibitHandler for Nagi {
    fn keyboard_shortcuts_inhibit_state(&mut self) -> &mut KeyboardShortcutsInhibitState {
        &mut self.client_input.shortcuts
    }

    fn new_inhibitor(&mut self, inhibitor: KeyboardShortcutsInhibitor) {
        if !self.session_lock_active()
            && !self.client_input.released
            && self.seat.get_keyboard().unwrap().current_focus().as_ref()
                == Some(inhibitor.wl_surface())
        {
            self.inhibit_shortcuts(inhibitor);
        }
    }

    fn inhibitor_destroyed(&mut self, inhibitor: KeyboardShortcutsInhibitor) {
        if self.client_input.inhibitor.as_ref() == Some(&inhibitor) {
            self.client_input.inhibitor = None;
        }
    }
}
