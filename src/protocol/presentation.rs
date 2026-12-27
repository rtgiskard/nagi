use crate::state::Nagi;
use smithay::{
    backend::renderer::element::{RenderElementStates, default_primary_scanout_output_compare},
    desktop::utils::{
        OutputPresentationFeedback, surface_presentation_feedback_flags_from_states,
        surface_primary_scanout_output, update_surface_primary_scanout_output,
    },
    output::Output,
    utils::{Clock, Monotonic},
    wayland::presentation::Refresh,
};
use std::time::Duration;
impl Nagi {
    pub fn update_primary_scanout(&self, output: &Output, render_states: &RenderElementStates) {
        self.space.elements().for_each(|window| {
            window.with_surfaces(|surface, states| {
                update_surface_primary_scanout_output(
                    surface,
                    output,
                    states,
                    render_states,
                    default_primary_scanout_output_compare,
                );
            });
        });
    }

    pub fn present_frame(&mut self, output: &Output, render_states: &RenderElementStates) {
        let mut feedback = OutputPresentationFeedback::new(output);
        self.space.elements().for_each(|window| {
            window.take_presentation_feedback(
                &mut feedback,
                surface_primary_scanout_output,
                |surface, _| {
                    surface_presentation_feedback_flags_from_states(surface, render_states)
                },
            );
        });
        feedback.presented::<_, Monotonic>(
            Clock::<Monotonic>::new().now(),
            Refresh::fixed(Duration::from_micros(16_667)),
            self.presentation_sequence,
            smithay::reexports::wayland_protocols::wp::presentation_time::server::
                wp_presentation_feedback::Kind::empty(),
        );
        self.presentation_sequence = self.presentation_sequence.wrapping_add(1);
    }
}
