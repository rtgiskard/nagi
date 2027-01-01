use super::{Duration, Instant, Logical, Motion, Point, Scene, WindowId};
use crate::{config::layout::AnimationCurve, layout::WorkspaceId};

// Keep only visible roots, not surfaces or buffers. An outgoing workspace
// can be removed from the stack as soon as the selection changes.
pub(crate) struct Departure {
    workspace: WorkspaceId,
    index: usize,
    roots: Vec<(WindowId, Point<f64, Logical>)>,
    offset: f64,
    velocity: f64,
}

pub(super) struct Slide {
    departure: Departure,
    motion: Motion,
    start_offset: f64,
}

impl Scene {
    pub(crate) fn departure(&self) -> Option<Departure> {
        if self.overview.visible() || self.layout.options.animation_duration_ms == 0 {
            return None;
        }
        let state = self.active_state()?;
        let mut roots = Vec::new();
        self.for_each_projection(state, |item| {
            roots.push((item.id, item.visual.loc.to_f64().to_logical(state.scale)));
        });
        let (offset, velocity) = self
            .slide
            .as_ref()
            .map_or((0., 0.), |s| (s.departure.offset, s.departure.velocity));
        Some(Departure {
            workspace: self.layout.active_workspace_id(),
            index: self.layout.active_workspace_index(),
            roots,
            offset,
            velocity,
        })
    }

    pub(crate) fn begin_slide(&mut self, departure: Option<Departure>) {
        let Some(mut departure) = departure else {
            return;
        };
        if self.layout.active_workspace_id() == departure.workspace {
            return;
        }
        let direction = if self.layout.active_workspace_index() > departure.index {
            1.
        } else {
            -1.
        };
        // A transferred window belongs exclusively to its new workspace.
        departure.roots.retain(|(id, _)| {
            self.layout
                .stack()
                .projected_anchor(*id, self.view_x())
                .is_none()
        });
        departure.offset += direction;
        if departure.offset == 0. {
            return;
        }
        let opts = &self.layout.options;
        let mut duration = Duration::from_millis(opts.animation_duration_ms.into());
        if opts.animation_curve == AnimationCurve::Spring {
            duration = duration.mul_f64(0.8_f64.sqrt());
        }
        let motion = Motion::new(
            Instant::now(),
            duration,
            opts.animation_curve,
            departure.offset,
            0.,
            departure.velocity,
        );
        self.slide = Some(Slide {
            start_offset: departure.offset,
            departure,
            motion,
        });
    }

    pub(super) fn advance_slide(&mut self, at: Instant) {
        if let Some(slide) = &mut self.slide {
            if let Some((offset, velocity)) = slide.motion.sample(at) {
                slide.departure.offset = offset;
                slide.departure.velocity = velocity;
            } else {
                self.slide = None;
            }
        }
    }

    pub(super) fn displacement(&self, id: WindowId) -> Point<f64, Logical> {
        let mut offset = self.reflow.offset(id);
        if let Some(slide) = &self.slide
            && let Some(state) = self.active_state()
        {
            offset.y += slide.departure.offset * f64::from(state.bounds.size.h) / state.scale;
        }
        offset
    }
}

impl Slide {
    pub(super) fn forget(&mut self, id: WindowId) {
        self.departure.roots.retain(|(old, _)| *old != id);
    }

    pub(super) fn outgoing(
        &self,
        scene: &Scene,
        state: &super::OutputState,
        mut visit: impl FnMut(super::Projection),
    ) {
        let dy = (self.departure.offset - self.start_offset) * f64::from(state.bounds.size.h)
            / state.scale;
        for &(id, mut anchor) in &self.departure.roots {
            anchor.y += dy;
            let geometry = scene.windows.projected_window(id).geometry;
            if let Some(mut item) = geometry.candidate(id, anchor, 0., state.scale, state.bounds) {
                item.departing = true;
                visit(item);
            }
        }
    }
}
