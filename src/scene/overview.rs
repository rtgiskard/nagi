use super::{Projection, Scene};
use crate::layout::{DropTarget, WorkspaceId, WorkspaceView};
use crate::window::WindowId;
use smithay::utils::{Logical, Physical, Point, Rectangle};

type Rect = Rectangle<f64, Logical>;
type Position = Point<f64, Logical>;

pub(crate) struct OverviewDrop {
    pub target: DropTarget,
    pub local: Position,
    pub marker: Rect,
    pub viewport: Rect,
}

pub(super) fn band(
    mut viewport: Rectangle<i32, Physical>,
    bounds: Rectangle<i32, Physical>,
) -> Option<Rectangle<i32, Physical>> {
    viewport.loc.x = bounds.loc.x;
    viewport.size.w = bounds.size.w;
    viewport.intersection(bounds)
}

struct Strip<'a> {
    ws: WorkspaceView<'a>,
    viewport: Rect,
    zoom: f64,
    pan: f64,
}

impl Strip<'_> {
    fn local(&self, point: Position) -> Position {
        (point - self.viewport.loc).downscale(self.zoom) + Point::from((self.pan, 0.))
    }

    fn project(&self, rect: Rect) -> Rect {
        let origin = rect.loc - Point::from((self.pan, 0.));
        Rectangle::new(
            self.viewport.loc + origin.upscale(self.zoom),
            rect.size.upscale(self.zoom),
        )
    }

    fn contains(&self, y: f64) -> bool {
        (self.viewport.loc.y..self.viewport.loc.y + self.viewport.size.h).contains(&y)
    }
}

impl Scene {
    fn strips(&self) -> impl Iterator<Item = Strip<'_>> {
        let size = self
            .physical_size()
            .unwrap_or_default()
            .to_f64()
            .to_logical(self.scale());
        let zoom = self.overview.scale();
        let scaled = size.upscale(zoom);
        let center = (size.to_point() - scaled.to_point()).downscale(2.);
        let active = self.layout.active_workspace_index() as f64;
        // Keep one neighbor outside either edge for gap drop targets.
        let middle = active - self.overview.offset_y;
        let radius = 0.5 / (zoom * 1.1) + 1.5;
        let first = (middle - radius).floor() as usize;
        let end = (middle + radius).ceil() as usize;
        self.layout
            .workspaces()
            .skip(first)
            .take(end.saturating_sub(first))
            .map(move |ws| {
                let row = ws.index as f64 - 1. - active + self.overview.offset_y;
                let y = center.y + row * scaled.h * 1.1;
                let pan = self.overview.pan.get(&ws.id).copied().unwrap_or(0.)
                    + if ws.active {
                        self.view_x() - self.layout.view_x()
                    } else {
                        0.
                    };
                Strip {
                    viewport: Rectangle::new((center.x, y).into(), scaled),
                    ws,
                    zoom,
                    pan,
                }
            })
    }

    pub(super) fn for_each_preview(&self, mut visit: impl FnMut(Projection)) {
        let Some(output) = self.active_state() else {
            return;
        };
        let width = f64::from(output.bounds.size.w) / output.scale;
        let drag = self.overview.drag;
        if let Some((id, offset, point)) = drag
            && self.windows.mapped(id)
        {
            let scale = output.scale * self.overview.scale();
            let geometry = self.windows.projected_window(id).geometry;
            if let Some(mut item) = geometry.candidate(
                id,
                (point - offset).downscale(self.overview.scale()),
                0.,
                scale,
                output.bounds,
            ) {
                item.dragging = true;
                visit(item);
            }
        }
        for strip in self.strips() {
            let viewport = strip.viewport.to_physical_precise_round(output.scale);
            let Some(clip) = band(viewport, output.bounds) else {
                continue;
            };
            let preview = strip.ws.preview();
            let left = strip.local(Point::default()).x;
            for (id, mut rect, floating) in preview.placements(left, left + width / strip.zoom) {
                if drag.is_some_and(|(window, _, _)| window == id) {
                    continue;
                }
                if floating {
                    rect.loc.x += strip.pan;
                }
                let rect = strip.project(rect);
                let geometry = self.windows.projected_window(id).geometry;
                // A covering client can still have a fullscreen-sized buffer.
                // Fit it into its saved slot without sending a resize configure.
                let size = geometry.visual.size.to_f64();
                let zoom = (rect.size.w / size.w)
                    .min(rect.size.h / size.h)
                    .min(strip.zoom);
                let anchor =
                    rect.loc + (rect.size.to_point() - size.to_point().upscale(zoom)).downscale(2.);
                if let Some(mut item) = geometry.candidate(
                    id,
                    anchor.downscale(zoom),
                    0.,
                    output.scale * zoom,
                    output.bounds,
                ) && item.visual.overlaps(clip)
                {
                    item.viewport = Some(viewport);
                    visit(item);
                }
            }
        }
    }

    pub(crate) fn pan_overview(&mut self, id: WorkspaceId, delta: f64) -> bool {
        let old = self.overview.pan.get(&id).copied().unwrap_or_default();
        let next = self.strips().find(|s| s.ws.id == id).map(|s| {
            s.ws.preview()
                .clamp_pan(old + delta, s.viewport.size.w / s.zoom)
        });
        let Some(next) = next.filter(|&x| x != old) else {
            return false;
        };
        self.overview.pan.insert(id, next);
        true
    }

    pub(crate) fn overview_workspace(&self, point: Position) -> Option<WorkspaceId> {
        self.strips().find(|s| s.contains(point.y)).map(|s| s.ws.id)
    }

    pub(crate) fn overview_hit(&self, point: Position) -> Option<(WindowId, Position)> {
        let bounds = self.active_state()?.bounds;
        let physical = point.to_physical(self.scale());
        let mut found = None;
        let mut test = |item: &Projection| {
            if found.is_none()
                && item.visual.to_f64().contains(physical)
                && item
                    .clip(bounds)
                    .is_none_or(|clip| clip.to_f64().contains(physical))
            {
                found = Some((
                    item.id,
                    point - item.visual.loc.to_f64().to_logical(self.scale()),
                ));
            }
        };
        if !self.projection_dirty
            && let Some(frame) = self.active_frame()
        {
            frame.candidates.iter().for_each(test);
        } else {
            self.for_each_preview(|item| test(&item));
        }
        found
    }

    pub(crate) fn overview_drop(&self, point: Position) -> Option<OverviewDrop> {
        let mut above = None;
        let mut last = None;
        for strip in self.strips() {
            let viewport = strip.viewport;
            let local = (point - viewport.loc).downscale(strip.zoom);
            let mut gap = viewport;
            gap.size.h *= 0.08;
            if point.y < strip.viewport.loc.y {
                let target = match above {
                    None => DropTarget::Above(strip.ws.id),
                    Some(id) => DropTarget::Between(id, strip.ws.id),
                };
                gap.loc.y -= strip.viewport.size.h * 0.09;
                return Some(OverviewDrop {
                    target,
                    local: (local.x, 0.).into(),
                    marker: gap,
                    viewport: gap,
                });
            }
            if strip.contains(point.y) {
                let (target, marker) = strip.ws.preview().drop_target(strip.local(point));
                return Some(OverviewDrop {
                    target,
                    local,
                    marker: strip.project(marker),
                    viewport,
                });
            }
            gap.loc.y += strip.viewport.size.h * 1.01;
            above = Some(strip.ws.id);
            last = Some(OverviewDrop {
                target: DropTarget::Below(strip.ws.id),
                local: (local.x, 0.).into(),
                marker: gap,
                viewport: gap,
            });
        }
        last
    }
}
