use super::{Duration, HashMap, Instant, Motion, Scene, WindowId};
use crate::config::layout::AnimationCurve;

#[derive(Default)]
pub(super) struct Effects {
    opening: HashMap<WindowId, Opening>,
    focus: HashMap<WindowId, Fade>,
}

struct Opening {
    fade: Fade,
    buffer: crate::render::OpeningBuffer,
}

impl Opening {
    fn new(start: Instant, duration: u32) -> Self {
        Self {
            fade: Fade::new(start, duration, 0., 1.),
            buffer: Default::default(),
        }
    }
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
        self.opening.retain(|_, opening| opening.fade.advance(at));
        self.focus.retain(|_, fade| fade.advance(at));
    }

    pub(super) fn opening(&self, id: WindowId) -> Option<(&crate::render::OpeningBuffer, f32)> {
        self.opening
            .get(&id)
            .map(|opening| (&opening.buffer, opening.fade.value))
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
            self.effects
                .opening
                .insert(id, Opening::new(Instant::now(), duration));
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
            let (_, policy, status) = self.windows.render_window(id);
            // The old tab becomes inactive immediately, even mid-fade.
            if Some(id) == previous
                && self.effects.focus.contains_key(&id)
                && !self.layout.stack().focus_visible(id, false)
            {
                self.effects.focus.remove(&id);
                continue;
            }
            if status.urgent {
                continue;
            }
            let decoration_changes = crate::render::stroke(policy, true, false, None, 1.)
                != crate::render::stroke(policy, false, false, None, 1.);
            let ring = &policy.focus_ring;
            let tab_changes = !decoration_changes
                && self.layout.options.tab_indicator.is_some()
                && status.allows_tabs()
                && ring.active != crate::config::paint::Paint::Solid(ring.inactive_color);
            if !(decoration_changes || tab_changes)
                || !self.layout.stack().focus_visible(id, !decoration_changes)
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
    fn switching_back_to_an_urgent_tab_retires_the_hidden_fade() {
        use crate::layout::{ColumnDisplay, Step};
        let mut server = crate::protocol::test_support::Server::new();
        let mut app = server.connect();
        app.editor(&mut server);
        let first = server.nagi.scene.layout.focused_window().unwrap();
        app.editor(&mut server);
        let scene = &mut server.nagi.scene;
        let second = scene.layout.focused_window().unwrap();
        assert!(scene.layout.consume_or_expel(Step::Prev));
        assert!(scene.layout.set_column_display(Some(ColumnDisplay::Tabbed)));
        server.settle_motion();
        let scene = &mut server.nagi.scene;
        scene.layout.options.tab_indicator = Some(Default::default());
        scene.layout.options.animation_duration_ms = 100;
        assert!(scene.layout.focus_window(first));
        scene.fade_focus(Some(second));
        assert!(scene.animating());
        assert!(scene.windows.mark_urgent(second));
        assert!(scene.layout.focus_window(second));
        scene.fade_focus(Some(first));
        assert!(!scene.animating());
    }

    #[test]
    fn reveal_finishes_without_moving_input() {
        let mut scene = Scene::default();
        let id = WindowId::from_raw(1);
        let start = Instant::now();
        scene.effects.opening.insert(id, Opening::new(start, 150));
        let epoch = scene.geometry_epoch();
        scene.advance(start + Duration::from_millis(50));
        let (_, progress) = scene.effects.opening(id).unwrap();
        assert!(progress > 0. && progress < 1.);
        scene.advance(start + Duration::from_millis(150));
        assert!(scene.effects.opening(id).is_none());
        assert_eq!(scene.geometry_epoch(), epoch);
        assert!(!scene.animating());
    }
}
