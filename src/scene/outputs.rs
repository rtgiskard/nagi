use smithay::utils::{Logical, Point, Rectangle};

use super::{OutputId, OutputState, Scene};
use crate::operation::OutputTarget;

impl OutputState {
    fn viewport(&self) -> Rectangle<f64, Logical> {
        Rectangle::from_size(self.bounds.size.to_f64().to_logical(self.scale))
    }

    pub(super) fn order(&self) -> (i32, i32, &str) {
        (self.origin.x, self.origin.y, &self.id.0)
    }

    fn center(&self) -> Point<f64, Logical> {
        self.origin.to_f64() + self.viewport().size.to_point().downscale(2.)
    }

    // Output positions are integral, but the final logical pixel may only
    // partially cover the scanout. Don't leave a subpixel moat at a seam.
    fn local_from(&self, from: &Self, p: Point<f64, Logical>) -> Point<f64, Logical> {
        let translate = |p: f64, delta: f64, old: f64, new: f64| {
            if delta == old.ceil() {
                p - old
            } else if -delta == new.ceil() {
                p + new
            } else {
                p - delta
            }
        };
        let delta = self.origin.to_f64() - from.origin.to_f64();
        let old = from.viewport().size;
        let new = self.viewport().size;
        (
            translate(p.x, delta.x, old.w, new.w),
            translate(p.y, delta.y, old.h, new.h),
        )
            .into()
    }
}

impl Scene {
    pub(crate) fn pointer_destination(
        &self,
        p: Point<f64, Logical>,
    ) -> (Option<OutputId>, Point<f64, Logical>) {
        let Some(current) = self.active_state() else {
            return (None, p);
        };
        let viewport = current.viewport();
        if viewport.contains(p) {
            return (None, p);
        }
        if let Some((next, local)) = self
            .outputs
            .states
            .iter()
            .filter(|other| other.id != current.id)
            .filter_map(|other| {
                let local = other.local_from(current, p);
                other.viewport().contains(local).then_some((other, local))
            })
            .min_by_key(|(output, _)| output.order())
        {
            return (Some(next.id.clone()), local);
        }
        // Keep fractional motion all the way to the edge. Clamping a whole
        // pixel early would prevent small deltas crossing the next seam.
        (
            None,
            (
                p.x.clamp(0., viewport.size.w.next_down()),
                p.y.clamp(0., viewport.size.h.next_down()),
            )
                .into(),
        )
    }

    pub(crate) fn connector_id(&self, name: &str) -> Option<OutputId> {
        self.outputs
            .states
            .iter()
            .find(|state| state.id.0.eq_ignore_ascii_case(name))
            .map(|state| state.id.clone())
    }

    pub(crate) fn resolve_output(&self, target: &OutputTarget) -> Option<OutputId> {
        use crate::layout::FocusDirection::*;
        let current = self.active_state()?;
        let others = self
            .outputs
            .states
            .iter()
            .filter(|state| state.id != current.id);
        let destination = match target {
            OutputTarget::Next => others.min_by_key(|s| (s.order() <= current.order(), s.order())),
            OutputTarget::Previous => {
                others.max_by_key(|s| (s.order() < current.order(), s.order()))
            }
            OutputTarget::Direction(direction) => {
                let horizontal = matches!(direction, Left | Right);
                let forward = matches!(direction, Right | Down);
                let center = current.center();
                let source = current.viewport().size;
                others
                    .filter_map(|state| {
                        let delta = state.center() - center;
                        let size = state.viewport().size;
                        let (along, across, span) = if horizontal {
                            (delta.x, delta.y, source.h + size.h)
                        } else {
                            (delta.y, delta.x, source.w + size.w)
                        };
                        if along == 0. || (along > 0.) != forward {
                            return None;
                        }
                        // Prefer a screen sharing a perpendicular interval, then
                        // the closest center. Connector breaks ties deterministically.
                        Some((
                            state,
                            across.abs() * 2. >= span,
                            along * along + across * across,
                        ))
                    })
                    .min_by(|a, b| {
                        a.1.cmp(&b.1)
                            .then_with(|| a.2.total_cmp(&b.2))
                            .then_with(|| a.0.order().cmp(&b.0.order()))
                    })
                    .map(|(state, _, _)| state)
            }
            OutputTarget::Connector(name) => return self.connector_id(name),
        }?;
        Some(destination.id.clone())
    }

    pub(crate) fn scale_for_root(
        &self,
        root: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    ) -> Option<f64> {
        if let [only] = self.outputs.states.as_slice() {
            return Some(only.scale);
        }
        if let Some(id) = self.windows.id_for_surface(root) {
            return if self.windows.mapped(id) {
                self.scale_for_target(self.layout.output_for_window(id))
            } else {
                let (_, output, _) = self.opening_placement(id);
                self.scale_for_target(output.as_ref())
            };
        }
        self.layer_output(root)
            .and_then(|output| self.scale_for(output))
            .or_else(|| self.active_state().map(|s| s.scale))
    }

    pub(crate) fn scale_for_target(&self, target: Option<&OutputId>) -> Option<f64> {
        match target {
            Some(id) => self.outputs.states.iter().find(|s| &s.id == id),
            None => self.active_state(),
        }
        .map(|s| s.scale)
    }

    pub(crate) fn activate_output(&mut self, id: &OutputId) {
        if let Some(old) = self.output().cloned() {
            self.leave_seat_output(&old);
        }
        // The source may still show a scroll offset or a transferred window.
        // Retire it independently of when the destination can next draw.
        for state in &mut self.outputs.states {
            if self.outputs.active.as_ref() == Some(&state.id) || &state.id == id {
                state.frame.invalidate_layout();
            }
        }
        self.outputs.active = Some(id.clone());
        self.layout.bind_output(id.clone());
        self.workspace_changed();
        self.invalidate_surface_input();
        self.projection_dirty = true;
    }

    pub(crate) fn invalidate_background_layout(
        &mut self,
        id: &OutputId,
    ) -> &smithay::output::Output {
        debug_assert_ne!(self.outputs.active.as_ref(), Some(id));
        let state = self
            .outputs
            .states
            .iter_mut()
            .find(|s| &s.id == id)
            .unwrap();
        state.frame.invalidate_layout();
        &state.output
    }

    pub(super) fn leave_seat_output(&mut self, old: &smithay::output::Output) {
        self.leave_input_popups(old);
        for overlay in self.overlays_mut() {
            overlay.leave(old);
            overlay.dirty = true;
        }
    }
}
