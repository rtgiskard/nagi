use smithay::{
    backend::renderer::element::RenderElementStates,
    desktop::utils::{
        OutputPresentationFeedback, surface_presentation_feedback_flags_from_states,
        surface_primary_scanout_output, update_surface_primary_scanout_output,
    },
    desktop::utils::{
        send_frames_surface_tree, take_presentation_feedback_surface_tree,
        with_surfaces_surface_tree,
    },
    input::pointer::CursorImageStatus,
    output::Output,
    reexports::{
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind,
        wayland_server::Resource,
    },
    utils::{Monotonic, Time},
    wayland::compositor::SurfaceAttributes,
    wayland::presentation::Refresh,
};

use crate::state::Nagi;

impl Nagi {
    pub(crate) fn send_callbacks(&self, output: &Output) {
        let elapsed = self.start_time.elapsed();
        if self.session_lock_active() {
            if let Some(lock) = self.session_lock_surface(output) {
                send_frames_surface_tree(
                    lock.wl_surface(),
                    output,
                    elapsed,
                    None,
                    surface_primary_scanout_output,
                );
                if self.scene.is_active_output(output)
                    && let Some(cursor) = self.scene.cursor_surface()
                    && cursor.id().same_client_as(&lock.wl_surface().id())
                {
                    send_frames_surface_tree(
                        cursor,
                        output,
                        elapsed,
                        None,
                        surface_primary_scanout_output,
                    );
                }
            }
            return;
        }
        for window in self.capture.waiting_windows(&self.scene, output) {
            window.send_frame(output, elapsed, None, |_, _| Some(output.clone()));
        }
        for window in self.scene.callback_windows(output) {
            window.send_frame(output, elapsed, None, surface_primary_scanout_output);
        }
        for panel in self.scene.callback_panels(output) {
            panel.roots(|root| {
                send_frames_surface_tree(
                    root,
                    output,
                    elapsed,
                    None,
                    surface_primary_scanout_output,
                )
            });
        }
        if self.scene.is_active_output(output) {
            if let Some((root, _)) = self.scene.input_popup_tree() {
                send_frames_surface_tree(
                    root,
                    output,
                    elapsed,
                    None,
                    surface_primary_scanout_output,
                );
            }
            for surface in self.scene.overlay_surfaces() {
                send_frames_surface_tree(
                    surface,
                    output,
                    elapsed,
                    None,
                    surface_primary_scanout_output,
                );
            }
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
            &mut self.scene,
            output,
            render_states,
            &CursorImageStatus::Hidden,
            self.session_lock.active(),
            self.session_lock.surface_for(output),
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
                0, // A nested swap provides no hardware refresh sequence.
                Kind::empty(),
            );
        } else {
            feedback.discarded();
        }
    }
}

pub(crate) fn collect_feedback(
    scene: &mut crate::scene::Scene,
    output: &Output,
    render_states: &RenderElementStates,
    cursor: &CursorImageStatus,
    locked: bool,
    lock_surface: Option<&smithay::wayland::session_lock::LockSurface>,
) -> (OutputPresentationFeedback, bool) {
    let mut feedback = OutputPresentationFeedback::new(output);
    let pending = std::cell::Cell::new(false);
    let primary =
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
            if !pending.get() && primary.as_ref() == Some(output) {
                pending.set(
                    !states
                        .cached_state
                        .get::<SurfaceAttributes>()
                        .current()
                        .frame_callbacks
                        .is_empty(),
                );
            }
            primary
        };
    if let CursorImageStatus::Surface(surface) = cursor {
        with_surfaces_surface_tree(surface, |s, states| {
            primary(s, states);
        });
    }
    let flags = |surface: &_, _: &_| {
        surface_presentation_feedback_flags_from_states(surface, None, render_states)
    };
    if locked {
        if let Some(surface) = lock_surface {
            take_presentation_feedback_surface_tree(
                surface.wl_surface(),
                &mut feedback,
                primary,
                flags,
            );
        }
        return (feedback, pending.get());
    }
    if scene.is_active_output(output) {
        if let Some(icon) = scene.drag_icon() {
            take_presentation_feedback_surface_tree(&icon.surface, &mut feedback, primary, flags);
        }
        if let Some((root, _)) = scene.input_popup_tree() {
            take_presentation_feedback_surface_tree(root, &mut feedback, primary, flags);
        }
    }
    for panel in scene.layers.mapped_for(output) {
        panel.roots(|root| {
            take_presentation_feedback_surface_tree(root, &mut feedback, primary, flags)
        });
    }
    for window in scene.take_feedback_windows(output) {
        window.take_presentation_feedback(&mut feedback, primary, flags);
    }
    (feedback, pending.get())
}
