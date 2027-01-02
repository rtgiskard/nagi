use super::{Projection, Scene};
use crate::layout::{DropTarget, WorkspaceId, WorkspaceView};
use crate::overview::Drag;
use smithay::utils::{Logical, Physical, Point, Rectangle};

type Rect = Rectangle<f64, Logical>;
type Position = Point<f64, Logical>;

pub(crate) struct OverviewDrop {
    pub target: DropTarget,
    pub offset_y: f64,
    pub local: Position,
    pub marker: Option<Rect>,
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

#[derive(Clone, Copy)]
pub(crate) struct WorkspaceCard {
    pub id: WorkspaceId,
    pub rect: Rectangle<i32, Physical>,
    pub visible: Rectangle<i32, Physical>,
    pub radius: f32,
    pub zoom: f64,
}

impl WorkspaceCard {
    pub(crate) fn covers(self, area: Rectangle<i32, Physical>) -> bool {
        let Some(visible) = self.visible.intersection(area).filter(|r| !r.is_empty()) else {
            return false;
        };
        Self::mask_covers(self.rect, self.radius, visible)
    }

    // The caller has already intersected the area with the rectangular clip.
    pub(crate) fn mask_covers(
        rect: Rectangle<i32, Physical>,
        radius: f32,
        visible: Rectangle<i32, Physical>,
    ) -> bool {
        // Keep the shader's half-pixel antialiasing fringe, unlike hit testing.
        radius == 0.
            || visible.contains(rect.loc + rect.size.to_point().downscale(2))
            || Projection::corner_coverage(rect, radius.into(), visible, 0.5)
    }

    pub fn origin(self, origin: Point<i32, Physical>) -> Point<i32, Physical> {
        self.rect.loc + origin.to_f64().upscale(self.zoom).to_i32_round()
    }

    pub(super) fn contains(self, point: Point<f64, Physical>) -> bool {
        let rect = self.rect.to_f64();
        rect.contains(point) && Projection::inside_corners(rect, self.radius.into(), point)
    }
}

#[test]
fn card_culling_keeps_antialiased_pixels() {
    let rect = Rectangle::from_size((100, 100).into());
    let card = WorkspaceCard {
        id: WorkspaceId(1),
        rect,
        visible: rect,
        radius: 10.,
        zoom: 1.,
    };
    let pixel = |x| Rectangle::new((x, 1).into(), (1, 1).into());
    assert!(!card.covers(pixel(3)));
    assert!(card.covers(pixel(4)));
    assert!(!card.contains((4.5, 1.5).into()));
    assert!(card.covers(rect));
}
struct Strip<'a> {
    ws: WorkspaceView<'a>,
    row: f64,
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

    fn physical_viewport(&self, scale: f64) -> Rectangle<i32, Physical> {
        self.viewport.to_physical_precise_round(scale)
    }
}

// Use the same half-open pixel band for drawing, presses and drops.
fn rows(viewport: Rect, scale: f64) -> std::ops::Range<f64> {
    let rect: Rectangle<i32, Physical> = viewport.to_physical_precise_round(scale);
    f64::from(rect.loc.y)..f64::from(rect.loc.y + rect.size.h)
}

impl Scene {
    fn workspace_rows(&self) -> impl Iterator<Item = (WorkspaceView<'_>, f64, Rect)> {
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
                (ws, row, Rectangle::new((center.x, y).into(), scaled))
            })
    }

    fn strips(&self) -> impl Iterator<Item = Strip<'_>> {
        let zoom = self.overview.scale();
        self.workspace_rows().map(move |(ws, row, viewport)| {
            // Only window placement needs the pan. Projecting wallpaper must
            // not materialize or reflow a workspace preview.
            let pan = self
                .overview
                .pan
                .get(&ws.id)
                .map_or(0., |&x| ws.preview().clamp_pan(x, viewport.size.w / zoom))
                + if ws.active {
                    self.view_x() - self.layout.view_x()
                } else {
                    0.
                };
            Strip {
                row,
                viewport,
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
        if let Some(Drag {
            id,
            offset,
            point,
            scale,
        }) = drag
            && self.windows.mapped(id)
        {
            let geometry = self.windows.projected_window(id).geometry;
            if let Some(mut item) = geometry.candidate(
                id,
                (point - offset).downscale(scale),
                0.,
                output.scale * scale,
                output.bounds,
            ) {
                item.dragging = true;
                visit(item);
            }
        }
        let active = self.layout.active_workspace_index() as isize;
        for strip in self.strips() {
            let viewport = strip.physical_viewport(output.scale);
            let Some(clip) = band(viewport, output.bounds) else {
                continue;
            };
            let preview = strip.ws.preview();
            let left = strip.local(Point::default()).x;
            for (id, mut rect, floating, tabs) in
                preview.placements(left, left + width / strip.zoom)
            {
                if drag.is_some_and(|drag| drag.id == id) {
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
                    item.tab_location =
                        tabs.map(|column| (strip.ws.index as isize - 1 - active, column));
                    visit(item);
                }
            }
        }
    }

    pub(crate) fn overview_workspace_rects(
        &self,
    ) -> impl Iterator<Item = (Rect, bool, WorkspaceId)> + '_ {
        self.workspace_rows()
            .map(|(ws, _, viewport)| (viewport, ws.active, ws.id))
    }

    pub(crate) fn workspace_cards(&self) -> impl Iterator<Item = WorkspaceCard> + '_ {
        let bounds = Rectangle::from_size(self.physical_size().unwrap_or_default());
        self.workspace_cards_with_neighbors()
            .filter_map(move |mut c| {
                c.visible = c.rect.intersection(bounds).filter(|r| !r.is_empty())?;
                Some(c)
            })
    }

    pub(crate) fn workspace_cards_with_neighbors(
        &self,
    ) -> impl Iterator<Item = WorkspaceCard> + '_ {
        let scale = self.scale();
        let zoom = self.overview.scale();
        let radius = self.overview.options.corner_radius * scale as f32 * self.overview.reveal();
        self.overview_workspace_rects()
            .filter_map(move |(viewport, _, id)| {
                let rect = viewport.to_physical_precise_round(scale);
                (!rect.is_empty()).then_some(WorkspaceCard {
                    visible: rect,
                    id,
                    rect,
                    radius,
                    zoom,
                })
            })
    }

    pub(crate) fn pan_overview(&mut self, id: WorkspaceId, delta: f64) -> bool {
        let old = self.overview.pan.get(&id).copied().unwrap_or_default();
        let next = self.strips().find(|s| s.ws.id == id).map(|s| {
            let preview = s.ws.preview();
            let width = s.viewport.size.w / s.zoom;
            preview.clamp_pan(preview.clamp_pan(old, width) + delta, width)
        });
        let Some(next) = next.filter(|&x| x != old) else {
            return false;
        };
        self.overview.pan.insert(id, next);
        true
    }

    pub(crate) fn overview_workspace(&self, point: Position) -> Option<WorkspaceId> {
        let scale = self.scale();
        let y = point.y * scale;
        self.workspace_rows()
            .find_map(|(ws, _, viewport)| rows(viewport, scale).contains(&y).then_some(ws.id))
    }

    pub(crate) fn overview_hit(&self, point: Position) -> Option<Drag> {
        let output = self.active_state()?;
        let physical = point.to_physical(output.scale);
        let mut found = None;
        let mut test = |item: &Projection| {
            if found.is_none()
                && item.visual.to_f64().contains(physical)
                && item
                    .clip(output.bounds)
                    .is_none_or(|clip| clip.to_f64().contains(physical))
            {
                let radius = self.windows.status(item.id).corner_radius * item.scale as f32;
                if !item.accepts_root(physical, f64::from(radius), true) {
                    return;
                }
                found = Some(Drag {
                    id: item.id,
                    point,
                    offset: point - item.visual.loc.to_f64().to_logical(output.scale),
                    scale: item.scale / output.scale,
                });
            }
        };
        if !self.projection_dirty {
            output.frame.candidates.iter().for_each(test);
        } else {
            self.for_each_preview(|item| test(&item));
        }
        found
    }

    pub(crate) fn overview_drop(&self, point: Position) -> Option<OverviewDrop> {
        let scale = self.scale();
        let y = point.y * scale;
        let mut above = None;
        let mut last = None;
        for strip in self.strips() {
            let viewport = strip.viewport;
            // Preserve the release position even if extracting the last window
            // removes a workspace and renumbers the destination.
            let offset_y = strip.row;
            let local = (point - viewport.loc).downscale(strip.zoom);
            let mut gap = viewport;
            gap.size.h *= 0.08;
            let rows = rows(viewport, scale);
            if y < rows.start {
                let target = match above {
                    None => DropTarget::Above(strip.ws.id),
                    Some(id) => DropTarget::Between(id, strip.ws.id),
                };
                gap.loc.y -= strip.viewport.size.h * 0.09;
                return Some(OverviewDrop {
                    target,
                    offset_y: offset_y - 0.5,
                    local: (local.x, 0.).into(),
                    marker: Some(gap),
                    viewport: gap,
                });
            }
            if y < rows.end {
                let (target, marker) = if self
                    .overview
                    .drag
                    .is_some_and(|drag| self.layout.is_floating(drag.id))
                {
                    (DropTarget::Column(strip.ws.id, None), None)
                } else {
                    let (target, marker) = strip.ws.preview().drop_target(strip.local(point));
                    (target, Some(strip.project(marker)))
                };
                return Some(OverviewDrop {
                    target,
                    offset_y,
                    local,
                    marker,
                    viewport,
                });
            }
            gap.loc.y += strip.viewport.size.h * 1.01;
            above = Some(strip.ws.id);
            last = Some(OverviewDrop {
                target: DropTarget::Below(strip.ws.id),
                offset_y: offset_y + 0.5,
                local: (local.x, 0.).into(),
                marker: Some(gap),
                viewport: gap,
            });
        }
        last
    }
}
