use super::{Instant, Logical, Motion, Point, Scene, WindowId};
use crate::layout::{Selection, WorkspaceId};

// A slide owns projected anchors, never surfaces or buffers. Keep the row ID
// so a reversal can reclaim its windows without searching the destination.
struct Root {
    workspace: WorkspaceId,
    id: WindowId,
    anchor: Point<f64, Logical>,
    tab_location: Option<(isize, usize)>,
}

pub(crate) struct Departure {
    roots: Vec<Root>,
    offset: f64,
    velocity: f64,
}

pub(super) struct Slide {
    roots: Vec<Root>,
    motion: Motion,
    start_offset: f64,
    offset: f64,
    velocity: f64,
}

impl Scene {
    pub(crate) fn departure(&self, transfer: Option<Selection>) -> Option<Departure> {
        if self.overview.visible() || self.layout.options.animation_duration_ms == 0 {
            return None;
        }
        let state = self.active_state()?;
        let workspace = self.layout.active_workspace_id();
        let mut roots = Vec::new();
        self.desktop_projection(state, |item| {
            roots.push(Root {
                workspace,
                id: item.id,
                tab_location: item.tab_location,
                anchor: item.visual.loc.to_f64().to_logical(state.scale),
            });
        });
        match transfer {
            None => {}
            Some(Selection::Window) => roots.retain(|r| Some(r.id) != self.layout.focused_window()),
            Some(Selection::Column) => {
                let col = self.layout.active_column();
                let moved: std::collections::HashSet<_> = self
                    .layout
                    .stack()
                    .placements_in_columns(col, col + 1)
                    .map(|(id, _)| id)
                    .collect();
                roots.retain(|r| !moved.contains(&r.id));
            }
        }
        let (offset, velocity) = if let Some(slide) = &self.slide {
            slide.project(self, state, |row, item| {
                roots.push(Root {
                    workspace: row,
                    id: item.id,
                    tab_location: item.tab_location,
                    anchor: item.visual.loc.to_f64().to_logical(state.scale),
                });
            });
            (slide.offset, slide.velocity)
        } else {
            (0., 0.)
        };
        Some(Departure {
            roots,
            offset,
            velocity,
        })
    }

    pub(crate) fn begin_slide(&mut self, departure: Option<Departure>, distance: isize) {
        let Some(Departure {
            mut roots,
            offset,
            velocity,
        }) = departure
        else {
            return;
        };
        // A new destination follows the visible composite, not a queue of
        // intervening rows that may never have reached the screen.
        let offset = (offset + distance.signum() as f64).clamp(-1., 1.);
        if offset == 0. || distance == 0 {
            return;
        }
        let destination = self.layout.active_workspace_id();
        roots.retain(|r| r.workspace != destination);
        self.slide = Some(Slide {
            roots,
            motion: Motion::workspace(&self.layout.options, offset, velocity),
            start_offset: offset,
            offset,
            velocity,
        });
        self.refresh_slide_tabs();
    }

    pub(crate) fn refresh_slide_tabs(&mut self) {
        let Some(slide) = &mut self.slide else { return };
        if self.layout.options.tab_indicator.is_none() {
            return;
        }
        let stack = self.layout.stack();
        let mut changed = false;
        for root in &mut slide.roots {
            if let Some((_, column)) = root.tab_location {
                let location = stack.departing_tabs(root.workspace, root.id, column);
                changed |= root.tab_location != location;
                root.tab_location = location;
            }
        }
        // Cached candidates copy the indices. A parked column can disappear
        // between animation samples without changing any input geometry.
        if changed
            && let Some(state) = self
                .outputs
                .states
                .iter_mut()
                .find(|s| Some(&s.id) == self.outputs.active.as_ref())
        {
            state.frame.dirty = true;
        }
    }

    pub(super) fn advance_slide(&mut self, at: Instant) {
        if let Some(slide) = &mut self.slide {
            if let Some((offset, velocity)) = slide.motion.sample(at) {
                slide.offset = offset;
                slide.velocity = velocity;
            } else {
                self.slide = None;
            }
        }
    }

    pub(crate) fn handoff_slide(&mut self) {
        if let Some(slide) = self.slide.take() {
            self.overview
                .resume_switch(slide.motion, slide.offset, slide.velocity);
        }
    }

    pub(crate) fn displacement(&self, id: WindowId) -> Point<f64, Logical> {
        let mut offset = self.reflow.offset(id);
        if let Some(slide) = &self.slide
            && let Some(state) = self.active_state()
        {
            offset.y += slide.offset * f64::from(state.bounds.size.h) / state.scale;
        }
        offset
    }
}

impl Slide {
    pub(super) fn forget(&mut self, id: WindowId) {
        self.roots.retain(|root| root.id != id);
    }

    pub(super) fn project(
        &self,
        scene: &Scene,
        state: &super::OutputState,
        mut visit: impl FnMut(WorkspaceId, super::Projection),
    ) {
        let dy = (self.offset - self.start_offset) * f64::from(state.bounds.size.h) / state.scale;
        for root in &self.roots {
            let mut anchor = root.anchor;
            anchor.y += dy;
            let geometry = scene.windows.projected_window(root.id).geometry;
            if let Some(mut item) =
                geometry.candidate(root.id, anchor, 0., state.scale, state.bounds)
            {
                item.departing = true;
                item.tab_location = root.tab_location;
                visit(root.workspace, item);
            }
        }
    }
}
