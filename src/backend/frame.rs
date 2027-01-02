use std::time::Instant;

use smithay::{
    backend::renderer::damage::OutputDamageTracker,
    output::Output,
    utils::{Clock, Monotonic, SERIAL_COUNTER},
};

use crate::state::Nagi;

impl Nagi {
    pub(crate) fn advance_animations(&mut self, at: Instant) {
        let overview = self.scene.overview.visible();
        if self.scene.advance(at) {
            self.invalidate_pointer();
            // Panels can accept presses until the last frame of overview,
            // when fullscreen starts hiding them again.
            if overview && !self.scene.overview.visible() {
                self.refresh_keyboard_root(SERIAL_COUNTER.next_serial());
            }
        }
    }
}

pub(super) struct WinitFrame {
    damage: OutputDamageTracker,
    capture_scratch: crate::render::capture::Scratch,
    elements: Vec<crate::render::FrameElement>,
    blur_scratch: Vec<smithay::utils::Rectangle<i32, smithay::utils::Physical>>,
    // A skipped draw keeps the same back buffer, even if importing a
    // client texture made the context surfaceless. Resize forces age zero.
    pending_age: Option<usize>,
}

impl WinitFrame {
    pub(super) fn new(output: &Output) -> Self {
        Self {
            damage: OutputDamageTracker::from_output(output),
            pending_age: Some(0),
            elements: Vec::new(),
            blur_scratch: Vec::new(),
            capture_scratch: Default::default(),
        }
    }

    pub(super) fn invalidate(&mut self) {
        self.pending_age = Some(0);
    }

    fn buffer_age(&mut self, query: impl FnOnce() -> Option<usize>) -> usize {
        self.pending_age.take().or_else(query).unwrap_or(0)
    }

    pub(super) fn draw(&mut self, state: &mut Nagi, output: &Output) -> crate::Result<()> {
        let started = Instant::now();
        state.advance_animations(started + state.scene.period());
        let locked = state.session_lock_active();
        let request = state.session_lock.frame_request(output);
        let lock_surface = state.session_lock.surface_for(output);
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
            let (background, has_xray) = crate::render::append_scene(
                output,
                &mut state.scene,
                renderer,
                &mut self.elements,
                locked,
                lock_surface,
            );
            {
                let mut batch = crate::render::capture::Batch::new(
                    output,
                    renderer,
                    &self.elements,
                    0,
                    background,
                    std::mem::take(&mut self.capture_scratch),
                );
                state.screencopy.draw(&mut batch);
                state
                    .capture
                    .draw(&mut batch, &state.scene, |_, _, _| Ok(()));
                self.capture_scratch = batch.finish();
            }
            #[cfg(feature = "benchmark")]
            let prepared = state.benchmark.as_ref().map(|_| Instant::now());
            let mut result = self.damage.render_output(
                renderer,
                &mut framebuffer,
                if request.is_some() { 0 } else { age },
                &self.elements,
                background,
            );
            #[cfg(feature = "benchmark")]
            if let (Some(metrics), Some(prepared)) = (&mut state.benchmark, prepared) {
                metrics.record_render(started, prepared, Instant::now(), self.elements.len());
            }
            if let Ok(frame) = &mut result {
                crate::render::finish_elements(
                    &mut self.elements,
                    &mut frame.states,
                    &mut self.blur_scratch,
                    has_xray,
                );
            } else {
                self.elements.clear();
            }
            result?
        };
        let damage = result.damage.map(Vec::as_slice);
        let submitted_at = if request.is_some() || damage.is_some_and(|rects| !rects.is_empty()) {
            #[cfg(feature = "benchmark")]
            let before = state.benchmark.as_ref().map(|_| Instant::now());
            backend.submit(damage)?;
            let submitted_at = Clock::<Monotonic>::new().now();
            #[cfg(feature = "benchmark")]
            if let (Some(metrics), Some(start)) = (&mut state.benchmark, before) {
                metrics.record_submission(start, Instant::now(), damage.unwrap_or_default());
            }
            Some(submitted_at)
        } else {
            self.pending_age = Some(age);
            None
        };
        state.finish_frame(started, output, &result.states, submitted_at);
        if submitted_at.is_some()
            && let Some(request) = request
        {
            state.session_lock.presented(output, request);
        }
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
            pending_age: None,
            elements: Vec::new(),
            blur_scratch: Vec::new(),
            capture_scratch: Default::default(),
        };
        frame.pending_age = Some(2);
        assert_eq!(frame.buffer_age(|| None), 2);
        frame.pending_age = Some(2);
        frame.invalidate();
        frame.invalidate();
        assert_eq!(frame.buffer_age(|| panic!("query would latch old size")), 0);
        assert_eq!(frame.buffer_age(|| Some(2)), 2);
        assert_eq!(frame.buffer_age(|| None), 0);
        assert_eq!(frame.buffer_age(|| Some(1)), 1);
    }
}
