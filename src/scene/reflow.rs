use super::{Duration, HashMap, Instant, Logical, Motion, Point, Scene, WindowId};
use crate::layout::WorkspaceId;

type Position = Point<f64, Logical>;

pub(crate) struct Anchors {
    workspace: WorkspaceId,
    positions: HashMap<WindowId, Position>,
}

#[derive(Default)]
pub(super) struct Reflow {
    offsets: HashMap<WindowId, Position>,
    snapshot: HashMap<WindowId, Position>,
    motion: Option<Motion>,
    remaining: f64,
    reach: f64,
}

impl Reflow {
    pub(super) fn horizontal_reach(&self) -> f64 {
        self.reach * self.remaining
    }

    pub(super) fn active(&self) -> bool {
        self.motion.is_some()
    }

    pub(super) fn clear(&mut self) {
        self.offsets.clear();
        self.motion = None;
    }

    pub(super) fn advance(&mut self, at: Instant) {
        if let Some(motion) = self.motion {
            if let Some((remaining, _)) = motion.sample(at) {
                self.remaining = remaining;
            } else {
                self.clear();
            }
        }
    }

    pub(super) fn offset(&self, id: WindowId) -> Position {
        if self.active()
            && let Some(offset) = self.offsets.get(&id)
        {
            return offset.upscale(self.remaining);
        }
        Position::default()
    }

    fn target_reach(&self, offsets: &HashMap<WindowId, Position>) -> (bool, f64) {
        let reach = offsets
            .values()
            .map(|offset| offset.x.abs())
            .fold(0.0_f64, f64::max);
        let same_offsets = offsets.iter().all(|(id, offset)| {
            self.offsets
                .get(id)
                .is_some_and(|old| old.upscale(self.remaining) == *offset)
        });
        (
            self.active() && offsets.len() == self.offsets.len() && same_offsets,
            reach,
        )
    }
}

impl Scene {
    pub(crate) fn reflowing(&self) -> bool {
        self.reflow.active()
    }

    // Record logical anchors only at structural changes, never client buffers.
    // Include adjacent columns that can enter the view when a neighbor leaves.
    fn anchors(&self) -> impl Iterator<Item = (WindowId, Position)> + '_ {
        let stack = self.layout.stack();
        let view = self.view_x();
        let width = self
            .active_state()
            .map_or(0., |s| f64::from(s.bounds.size.w) / s.scale);
        let (first, last) = stack.horizontal_column_range(view, view + width);
        stack
            .floating_placements(view)
            .chain(stack.placements_in_columns(first.saturating_sub(2), last + 1))
            .map(move |(id, rect)| (id, rect.loc - Position::from((view, 0.))))
    }

    pub(crate) fn before_reflow(&mut self) -> Option<Anchors> {
        if self.layout.options.animation_duration_ms == 0
            || self.overview.visible()
            || self.active_state().is_none()
            || self.covering().is_some()
        {
            return None;
        }
        let mut positions = std::mem::take(&mut self.reflow.snapshot);
        positions.clear();
        positions.extend(
            self.anchors()
                .map(|(id, p)| (id, p + self.reflow.offset(id))),
        );
        Some(Anchors {
            workspace: self.layout.active_workspace_id(),
            positions,
        })
    }

    // Abandon the tentative edit without affecting motion already in flight.
    pub(crate) fn cancel_reflow(&mut self, before: Option<Anchors>) {
        if let Some(before) = before {
            self.reflow.snapshot = before.positions;
        }
    }

    pub(crate) fn after_reflow(&mut self, before: Option<Anchors>) {
        let Some(mut before) = before else { return };
        if before.workspace != self.layout.active_workspace_id() || self.covering().is_some() {
            self.reflow.snapshot = before.positions;
            self.reflow.clear();
            return;
        }
        let mut offsets = HashMap::with_capacity(self.reflow.offsets.len());
        for (id, target) in self.anchors() {
            if let Some(old) = before.positions.remove(&id)
                && old != target
            {
                offsets.insert(id, old - target);
            }
        }
        let (same_target, reach) = self.reflow.target_reach(&offsets);
        self.reflow.snapshot = before.positions;
        if same_target {
            return;
        }
        self.reflow.reach = reach;
        self.reflow.offsets = offsets;
        self.reflow.remaining = 1.;
        let options = &self.layout.options;
        self.reflow.motion = (!self.reflow.offsets.is_empty()).then(|| {
            Motion::new(
                Instant::now(),
                Duration::from_millis(options.animation_duration_ms.into()).mul_f64(0.8),
                options.animation_curve,
                1.,
                0.,
                0.,
            )
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reflow_keeps_motion_for_the_same_target() {
        let id = WindowId::from_raw(1);
        let mut reflow = Reflow {
            offsets: [(id, Position::from((10., 0.)))].into_iter().collect(),
            snapshot: HashMap::default(),
            motion: Some(Motion::new(
                Instant::now(),
                Duration::from_millis(100),
                crate::config::layout::AnimationCurve::Linear,
                1.,
                0.,
                0.,
            )),
            remaining: 0.5,
            reach: 10.,
        };
        let offsets = [(id, Position::from((5., 0.)))].into_iter().collect();
        assert_eq!(reflow.target_reach(&offsets), (true, 5.));
        reflow.remaining = 0.25;
        assert!(!reflow.target_reach(&offsets).0);
    }

    #[test]
    fn reflow_reach_scans_offsets_after_a_mismatch() {
        let first = WindowId::from_raw(1);
        let second = WindowId::from_raw(2);
        let reflow = Reflow {
            offsets: [(first, Position::from((1., 0.)))].into_iter().collect(),
            ..Default::default()
        };
        let offsets = [
            (first, Position::from((2., 0.))),
            (second, Position::from((100., 0.))),
        ]
        .into_iter()
        .collect();
        assert_eq!(reflow.target_reach(&offsets), (false, 100.));
    }
}
