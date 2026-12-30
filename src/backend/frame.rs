use std::time::Instant;

use smithay::{
    backend::renderer::damage::OutputDamageTracker,
    output::Output,
    utils::{Clock, Monotonic},
};

use crate::state::Nagi;

pub(super) struct WinitFrame {
    damage: OutputDamageTracker,
    elements: Vec<crate::render::FrameElement>,
    invalidated: bool,
}

impl WinitFrame {
    pub(super) fn new(output: &Output) -> Self {
        Self {
            damage: OutputDamageTracker::from_output(output),
            invalidated: true,
            elements: Vec::new(),
        }
    }

    pub(super) fn invalidate(&mut self) {
        self.invalidated = true;
    }

    fn buffer_age(&mut self, query: impl FnOnce() -> Option<usize>) -> usize {
        if std::mem::take(&mut self.invalidated) {
            0
        } else {
            query().unwrap_or(0)
        }
    }

    pub(super) fn draw(&mut self, state: &mut Nagi, output: &Output) -> crate::Result<()> {
        if let Some(metrics) = &mut state.benchmark {
            metrics.record_redraw();
        }
        let started = Instant::now();
        if state.scene.advance() {
            state.invalidate_pointer();
        }
        let locked = state.session_lock_active();
        let lock_surface = state.session_lock_surface(output).cloned();
        let Some(super::Backend::Winit(backend)) = &mut state.backend else {
            unreachable!("Winit redraw without a window");
        };
        // Smithay 0.7's GLES bind borrows the surface but only render makes it
        // current. Query the previous binding before borrowing it again. Never
        // latch a back buffer before bind has applied a pending resize.
        let age = self.buffer_age(|| {
            if backend.egl_surface().is_current() {
                backend.buffer_age()
            } else {
                None
            }
        });
        let result = {
            let (renderer, mut framebuffer) = backend.bind()?;
            crate::render::append_scene(
                output,
                &mut state.scene,
                renderer,
                &mut self.elements,
                locked,
                lock_surface.as_ref(),
            );
            let background = crate::render::background(&state.scene);
            state
                .screencopy
                .draw(output, renderer, &self.elements, background);
            let result = self.damage.render_output(
                renderer,
                &mut framebuffer,
                age,
                &self.elements,
                background,
            );
            self.elements.clear();
            result?
        };
        let submitted_at = if locked
            || result
                .damage
                .as_ref()
                .is_some_and(|damage| !damage.is_empty())
        {
            backend.submit(result.damage.map(|damage| &**damage))?;
            let measured_at = state.benchmark.as_ref().map(|_| Instant::now());
            let submitted_at = Clock::<Monotonic>::new().now();
            if let (Some(metrics), Some(at)) = (&mut state.benchmark, measured_at) {
                metrics.record_submission(at, &result.states, state.scene.candidate_ids());
            }
            Some(submitted_at)
        } else {
            None
        };
        state.finish_frame(started, output, &result.states, submitted_at);
        state.session_lock_frame_submitted(output, submitted_at.is_some());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::utils::Transform;

    #[test]
    fn resize_repaints_once_before_reusing_back_buffers() {
        let mut frame = WinitFrame {
            damage: OutputDamageTracker::new((800, 600), 1.0, Transform::Normal),
            invalidated: false,
            elements: Vec::new(),
        };
        frame.invalidate();
        frame.invalidate();
        assert_eq!(frame.buffer_age(|| panic!("query would latch old size")), 0);
        assert_eq!(frame.buffer_age(|| Some(2)), 2);
        assert_eq!(frame.buffer_age(|| None), 0);
        assert_eq!(frame.buffer_age(|| Some(1)), 1);
    }
}
