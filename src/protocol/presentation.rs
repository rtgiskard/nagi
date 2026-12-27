use std::time::Duration;

use smithay::{
    backend::renderer::element::{RenderElementStates, default_primary_scanout_output_compare},
    desktop::utils::{
        OutputPresentationFeedback, surface_presentation_feedback_flags_from_states,
        surface_primary_scanout_output, update_surface_primary_scanout_output,
    },
    output::Output,
    reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind,
    utils::{Monotonic, Time},
    wayland::presentation::Refresh,
};

use crate::state::Nagi;

impl Nagi {
    pub fn finish_frame(
        &mut self,
        output: &Output,
        render_states: &RenderElementStates,
        submitted_at: Option<Time<Monotonic>>,
    ) {
        let mut feedback = OutputPresentationFeedback::new(output);
        let elapsed = self.start_time.elapsed();
        for window in self.space.elements() {
            window.with_surfaces(|surface, states| {
                update_surface_primary_scanout_output(
                    surface,
                    output,
                    states,
                    render_states,
                    default_primary_scanout_output_compare,
                );
            });
            window.take_presentation_feedback(
                &mut feedback,
                surface_primary_scanout_output,
                |surface, _| {
                    surface_presentation_feedback_flags_from_states(surface, render_states)
                },
            );
            // A visible client can request another frame without damaging its buffer.
            window.send_frame(output, elapsed, None, surface_primary_scanout_output);
        }
        if let Some(time) = submitted_at {
            feedback.presented::<_, Monotonic>(
                time,
                Refresh::fixed(Duration::from_micros(16_667)),
                self.presentation_sequence,
                Kind::empty(),
            );
            self.presentation_sequence = self.presentation_sequence.wrapping_add(1);
        } else {
            feedback.discarded();
        }
    }
}
