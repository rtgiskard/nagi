use smithay::{
    backend::renderer::element::RenderElementStates,
    desktop::utils::{
        OutputPresentationFeedback, surface_presentation_feedback_flags_from_states,
        surface_primary_scanout_output, update_surface_primary_scanout_output,
    },
    desktop::utils::{send_frames_surface_tree, with_surfaces_surface_tree},
    input::pointer::CursorImageStatus,
    output::Output,
    reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind,
    utils::{Monotonic, Time},
    wayland::compositor::SurfaceAttributes,
    wayland::presentation::Refresh,
};

use crate::state::Nagi;

impl Nagi {
    pub(crate) fn send_callbacks(&self, output: &Output) {
        let elapsed = self.start_time.elapsed();
        for window in self.scene.feedback_windows(false) {
            window.send_frame(output, elapsed, None, surface_primary_scanout_output);
        }
        if let Some(crate::backend::Backend::Drm(direct)) = &self.backend
            && let Some(surface) = direct.cursor_surface()
        {
            send_frames_surface_tree(
                surface,
                output,
                elapsed,
                None,
                surface_primary_scanout_output,
            );
        }
    }

    pub fn finish_frame(
        &mut self,
        started: std::time::Instant,
        output: &Output,
        render_states: &RenderElementStates,
        submitted_at: Option<Time<Monotonic>>,
    ) {
        let (mut feedback, pending) = collect_feedback(
            &self.scene,
            output,
            render_states,
            &CursorImageStatus::Hidden,
        );
        if let Err(error) = self.finish_tick(
            output,
            started,
            crate::backend::FrameOutcome {
                submitted: submitted_at.is_some(),
                callbacks_pending: pending,
            },
        ) {
            self.fail(error);
        }
        if let Some(time) = submitted_at {
            feedback.presented::<_, Monotonic>(
                time,
                Refresh::fixed(self.scene.period()),
                self.presentation_sequence,
                Kind::empty(),
            );
            self.presentation_sequence = self.presentation_sequence.wrapping_add(1);
        } else {
            feedback.discarded();
        }
    }
}

pub(crate) fn collect_feedback(
    scene: &crate::scene::Scene,
    output: &Output,
    render_states: &RenderElementStates,
    cursor: &CursorImageStatus,
) -> (OutputPresentationFeedback, bool) {
    let mut feedback = OutputPresentationFeedback::new(output);
    let mut pending = false;
    let mut visit =
        |surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
         states: &smithay::wayland::compositor::SurfaceData| {
            let primary = update_surface_primary_scanout_output(
                surface,
                output,
                states,
                None,
                render_states,
                // Only one output can present here. A retired global may
                // still keep the previous output alive for late binds.
                |_, _, presented, _| presented,
            );
            if !pending && primary.as_ref() == Some(output) {
                pending = !states
                    .cached_state
                    .get::<SurfaceAttributes>()
                    .current()
                    .frame_callbacks
                    .is_empty();
            }
        };
    if let CursorImageStatus::Surface(surface) = cursor {
        with_surfaces_surface_tree(surface, &mut visit);
    }
    for window in scene.feedback_windows(true) {
        window.with_surfaces(&mut visit);
        window.take_presentation_feedback(
            &mut feedback,
            surface_primary_scanout_output,
            |surface, _| {
                surface_presentation_feedback_flags_from_states(surface, None, render_states)
            },
        );
    }
    (feedback, pending)
}
