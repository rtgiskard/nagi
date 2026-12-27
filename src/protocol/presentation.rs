use std::time::Duration;

use smithay::{
    backend::renderer::element::{RenderElementStates, default_primary_scanout_output_compare},
    desktop::{
        Space, Window,
        utils::{
            OutputPresentationFeedback, surface_presentation_feedback_flags_from_states,
            surface_primary_scanout_output, update_surface_primary_scanout_output,
        },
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
        let mut feedback = collect_feedback(
            &self.space,
            output,
            render_states,
            self.start_time.elapsed(),
        );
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

pub(crate) fn collect_feedback(
    space: &Space<Window>,
    output: &Output,
    render_states: &RenderElementStates,
    elapsed: Duration,
) -> OutputPresentationFeedback {
    let mut feedback = OutputPresentationFeedback::new(output);
    for window in space.elements() {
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
            |surface, _| surface_presentation_feedback_flags_from_states(surface, render_states),
        );
        window.send_frame(output, elapsed, None, surface_primary_scanout_output);
    }
    feedback
}
