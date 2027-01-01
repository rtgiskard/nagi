use super::{Duration, HashMap, Instant, Motion, Scene, WindowId};
use crate::config::layout::AnimationCurve;

#[derive(Default)]
pub(super) struct Effects {
    opening: HashMap<WindowId, Fade>,
    focus: HashMap<WindowId, Fade>,
}

struct Fade {
    motion: Motion,
    value: f32,
}

impl Fade {
    fn new(start: Instant, duration: u32, from: f32, to: f32) -> Self {
        Self {
            motion: Motion::new(
                start,
                Duration::from_millis(duration.into()),
                AnimationCurve::EaseOut,
                from.into(),
                to.into(),
                0.,
            ),
            value: from,
        }
    }

    fn advance(&mut self, at: Instant) -> bool {
        let Some((value, _)) = self.motion.sample(at) else {
            return false;
        };
        self.value = value as f32;
        true
    }
}

impl Effects {
    pub(super) fn active(&self) -> bool {
        !self.opening.is_empty() || !self.focus.is_empty()
    }

    pub(super) fn advance(&mut self, at: Instant) {
        self.opening.retain(|_, fade| fade.advance(at));
        self.focus.retain(|_, fade| fade.advance(at));
    }

    pub(super) fn opacity(&self, id: WindowId) -> f32 {
        self.opening.get(&id).map_or(1., |fade| fade.value)
    }

    pub(super) fn emphasis(&self, id: WindowId) -> Option<f32> {
        self.focus.get(&id).map(|fade| fade.value)
    }
}

impl Scene {
    pub(crate) fn forget_effects(&mut self, id: WindowId) {
        self.effects.opening.remove(&id);
        self.effects.focus.remove(&id);
    }

    pub(crate) fn reveal(&mut self, id: WindowId) {
        let duration = self.layout.options.animation_duration_ms.min(150);
        if duration > 0
            && !self.overview.visible()
            && self.covering().is_none()
            && self
                .window_redraw_output(id)
                .is_some_and(|o| self.is_active_output(o))
            && self
                .layout
                .stack()
                .projected_anchor(id, self.view_x())
                .is_some()
        {
            // Start legible. The strip may already be moving beneath the new window.
            self.effects
                .opening
                .insert(id, Fade::new(Instant::now(), duration, 0.65, 1.));
        }
    }

    pub(crate) fn fade_focus(&mut self, previous: Option<WindowId>) {
        let focused = self.layout.focused_window();
        let duration = self.layout.options.animation_duration_ms.min(100);
        if previous == focused
            || duration == 0
            || self.overview.visible()
            || self.active_state().is_none()
        {
            return;
        }
        let now = Instant::now();
        for id in previous.into_iter().chain(focused) {
            if self.windows.mapped_toplevel(id).is_none() {
                continue;
            }
            let (_, policy, urgent) = self.windows.render_window(id);
            if urgent
                || !(policy.focus_ring.enabled || policy.border.enabled)
                || crate::render::stroke(policy, true, false, None, 1.)
                    == crate::render::stroke(policy, false, false, None, 1.)
                || self
                    .layout
                    .stack()
                    .projected_anchor(id, self.view_x())
                    .is_none()
            {
                continue;
            }
            let to = f32::from(focused == Some(id));
            let from = self.effects.emphasis(id).unwrap_or(1. - to);
            if from == to {
                self.effects.focus.remove(&id);
            } else {
                self.effects
                    .focus
                    .insert(id, Fade::new(now, duration, from, to));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reveal_finishes_without_moving_input() {
        let mut scene = Scene::default();
        let id = WindowId::from_raw(1);
        let start = Instant::now();
        scene
            .effects
            .opening
            .insert(id, Fade::new(start, 150, 0.65, 1.));
        let epoch = scene.geometry_epoch();
        scene.advance(start + Duration::from_millis(50));
        assert!((0.65..1.).contains(&scene.effects.opacity(id)));
        scene.advance(start + Duration::from_millis(150));
        assert_eq!(scene.effects.opacity(id), 1.);
        assert_eq!(scene.geometry_epoch(), epoch);
        assert!(!scene.animating());
    }
}
