use smithay::utils::Point;

use super::{LayoutState, Logical, Rectangle, WindowId, bounded};

#[derive(Debug, Copy, Clone, Default, PartialEq, Eq)]
pub(crate) struct Edges {
    pub left: bool,
    pub right: bool,
    pub top: bool,
    pub bottom: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Drag {
    pub id: WindowId,
    floating: bool,
    pub(crate) start: Rectangle<f64, Logical>,
    pub edges: Option<Edges>,
}

impl LayoutState {
    pub(crate) fn is_tiled_move(drag: &Drag) -> bool {
        !drag.floating && drag.edges.is_none()
    }

    fn focused_rect(&self) -> Option<Rectangle<f64, Logical>> {
        if self.floating_active() {
            return Some(self.workspace().floating.last()?.rect);
        }
        let col = self.workspace().columns.get(self.active_column())?;
        let mut rect = col.rect(col.focused, self.area());
        rect.loc.x = self.workspace().screen_x;
        Some(rect)
    }

    #[cfg(test)]
    pub(crate) fn resize_corner(&self, point: Point<f64, Logical>) -> Option<Edges> {
        self.resize_corner_at(point, self.focused_rect()?)
    }

    pub(crate) fn resize_corner_at(
        &self,
        point: Point<f64, Logical>,
        rect: Rectangle<f64, Logical>,
    ) -> Option<Edges> {
        let left = point.x < rect.loc.x + rect.size.w / 2.;
        let top = point.y < rect.loc.y + rect.size.h / 2.;
        Some(Edges {
            left,
            right: !left,
            top,
            bottom: !top,
        })
    }

    #[cfg(test)]
    pub(crate) fn begin_drag(&self, edges: Option<Edges>) -> Option<Drag> {
        self.begin_drag_at(edges, None)
    }

    pub(crate) fn begin_drag_at(
        &self,
        mut edges: Option<Edges>,
        visible: Option<Rectangle<f64, Logical>>,
    ) -> Option<Drag> {
        let id = self.focused_window()?;
        let floating = self.floating_active();
        if let Some(e) = &mut edges {
            if (e.left && e.right) || (e.top && e.bottom) {
                return None;
            }
            // Freeze the usable axes once, for both drag motion and its cursor.
            let (width, height) = if floating {
                let limits = self.workspace().floating.last()?.tile.limits;
                let flexible =
                    |span: f64, min: i32, max: i32| bounded(span, min, max) > f64::from(min.max(1));
                (
                    flexible(self.work_area().size.w, limits.min.w, limits.max.w),
                    flexible(self.work_area().size.h, limits.min.h, limits.max.h),
                )
            } else {
                let col = &self.workspace().columns[self.active_column()];
                (col.can_drag_width(), col.can_drag_height(self.area()))
            };
            e.left &= width;
            e.right &= width;
            e.top &= height;
            e.bottom &= height;
            if *e == Edges::default() {
                return None;
            }
        }
        let mut start = visible.or_else(|| self.focused_rect())?;
        if !floating && edges.is_some() {
            let col = &self.workspace().columns[self.active_column()];
            start.size = col.requested_size(&col.tiles[col.focused]).to_f64();
        }
        Some(Drag {
            id,
            floating,
            start,
            edges,
        })
    }

    /// `delta` is the total logical displacement since the initiating press.
    pub(crate) fn update_drag(&mut self, drag: &Drag, delta: Point<f64, Logical>) -> bool {
        if self.floating_active() != drag.floating || self.focused_window() != Some(drag.id) {
            return false;
        }
        let start = drag.start;
        let work_area = self.work_area();
        let Some(edges) = drag.edges else {
            if !drag.floating {
                return false;
            }
            let item = self.workspace_mut().floating.last_mut().unwrap();
            let mut rect = item.rect;
            rect.loc = start.loc + delta;
            return item.apply_drag(rect, work_area);
        };
        let dx = if edges.left { -delta.x } else { delta.x }.round();
        let dy = if edges.top { -delta.y } else { delta.y }.round();
        let width = start.size.w + dx;
        let height = start.size.h + dy;
        if drag.floating {
            let item = self.workspace_mut().floating.last_mut().unwrap();
            let limits = item.tile.limits;
            let mut rect = item.rect;
            // Restrict growth before moving the origin, so clamping does not
            // push the opposite edge away from its anchor.
            let area = work_area;
            let resize =
                |origin: f64, length: f64, axis: (f64, f64), target: f64, near, min, max| {
                    let (base, span) = axis;
                    let offset = origin - base;
                    let room = if near { offset + length } else { span - offset };
                    let size = bounded(target.min(room).min(span), min, max);
                    let pos = if near {
                        origin + (length - size)
                    } else {
                        origin
                    };
                    (pos, size)
                };
            if edges.left || edges.right {
                (rect.loc.x, rect.size.w) = resize(
                    start.loc.x,
                    start.size.w,
                    (area.loc.x, area.size.w),
                    width,
                    edges.left,
                    limits.min.w,
                    limits.max.w,
                );
            }
            if edges.top || edges.bottom {
                (rect.loc.y, rect.size.h) = resize(
                    start.loc.y,
                    start.size.h,
                    (area.loc.y, area.size.h),
                    height,
                    edges.top,
                    limits.min.h,
                    limits.max.h,
                );
            }
            return item.apply_drag(rect, work_area);
        }

        let index = self.active_column();
        let area = self.area();
        let col = &self.workspace().columns[index];
        let resize_width = (edges.left || edges.right) && width != f64::from(col.requested_width);
        let resize_height = (edges.top || edges.bottom)
            && height != f64::from(col.tiles[col.focused].requested_height);
        let mut changed = resize_width && self.drag_width(width as i32);
        if resize_height {
            changed |= self.workspace_mut().columns[index].drag_height(area, height as i32);
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{Limits, Resize};

    fn layout() -> LayoutState {
        let mut layout = LayoutState::centered_fixture();
        layout.set_viewport((1000., 800.).into());
        layout.insert_window(WindowId::from_raw(1), Limits::default());
        layout
    }

    #[test]
    fn tiled_single_row_can_resize_height_with_the_pointer() {
        let mut l = layout();
        let drag = l
            .begin_drag(Some(Edges {
                bottom: true,
                ..Default::default()
            }))
            .unwrap();
        assert!(l.update_drag(&drag, (0., -100.).into()));
        assert_eq!(l.geometry(WindowId::from_raw(1)).unwrap().size.h, 652.);
    }

    #[test]
    fn floating_resize_keeps_opposite_edges_at_limits_and_after_reversal() {
        let mut l = layout();
        let id = WindowId::from_raw(2);
        let limits = Limits {
            min: (200, 100).into(),
            max: (0, 400).into(),
        };
        l.insert_floating(id, limits, (400., 300.).into(), WindowId::from_raw(1));
        let corner = l.resize_corner((320., 260.).into()).unwrap();
        let drag = l.begin_drag(Some(corner)).unwrap();
        assert!(l.update_drag(&drag, (-900., -900.).into()));
        let rect = l.geometry(id).unwrap();
        assert_eq!(rect.loc, (0., 150.).into());
        assert_eq!(rect.size, (700., 400.).into());
        assert!(!l.update_drag(&drag, (-950., -950.).into()));
        assert!(l.update_drag(&drag, (350., 350.).into()));
        let rect = l.geometry(id).unwrap();
        assert_eq!(rect.loc, (500., 450.).into());
        assert_eq!(rect.size, (200., 100.).into());
        assert!(l.update_drag(&drag, (0., 0.).into()));
        assert_eq!(l.geometry(id).unwrap().loc, (300., 250.).into());
    }

    #[test]
    fn floating_center_and_drag_edges_use_the_usable_rectangle() {
        let mut l = layout();
        let area = Rectangle::new((100.5, 60.25).into(), (860., 720.).into());
        l.set_work_area(area);
        let id = WindowId::from_raw(2);
        l.insert_floating(
            id,
            Limits::default(),
            (400., 300.).into(),
            WindowId::from_raw(1),
        );
        let target = l.focused_view().unwrap().target.unwrap();
        assert_eq!(target.loc, (330.5, 270.25).into());
        let (_, mut projected) = l.stack().floating_placements(-125.).next().unwrap();
        assert_eq!(l.stack().projected_anchor(id, -125.), Some(projected.loc));
        projected.loc.x += 125.;
        assert_eq!(projected, target);

        let corner = l.resize_corner((515., 410.).into()).unwrap();
        assert!(corner.left && corner.top);
        let drag = l.begin_drag(Some(corner)).unwrap();
        assert!(l.update_drag(&drag, (-1000., -1000.).into()));
        let rect = l.geometry(id).unwrap();
        assert_eq!(rect.loc, area.loc);
        assert_eq!(rect.size, (630., 510.).into());
        let drag = l.begin_drag(None).unwrap();
        assert!(l.update_drag(&drag, (1000., 1000.).into()));
        assert_eq!(l.geometry(id).unwrap().loc, (330.5, 270.25).into());
        assert!(l.update_drag(&drag, (0., 0.).into()));
        let drag = l.begin_drag(l.resize_corner((700., 500.).into())).unwrap();
        assert!(l.update_drag(&drag, (1000., 1000.).into()));
        assert_eq!(l.geometry(id), Some(area));
        assert!(
            l.resize_float(Resize::WindowHeight(crate::layout::ResizeChange::Percent(
                50
            )))
        );
        assert_eq!(l.geometry(id).unwrap().size.h, 360.);
    }

    #[test]
    fn floating_move_and_horizontal_drag_preserve_proportional_height() {
        let mut l = layout();
        let id = WindowId::from_raw(1);
        let tiled_move = l.begin_drag(None).unwrap();
        assert!(LayoutState::is_tiled_move(&tiled_move));
        l.toggle_floating();
        l.resize_float(Resize::WindowHeight(crate::layout::ResizeChange::Percent(
            50,
        )));
        let start = l.geometry(id).unwrap();
        let drag = l.begin_drag(None).unwrap();
        assert!(l.update_drag(&drag, (-1000., 1000.).into()));
        assert_eq!(l.geometry(id).unwrap().loc, (0., 400.).into());
        assert!(l.update_drag(&drag, (10.5, 0.).into()));
        let x = start.loc.x + 10.5;
        assert_eq!(l.geometry(id).unwrap().loc, (x, start.loc.y).into());
        let drag = l
            .begin_drag(Some(Edges {
                right: true,
                ..Edges::default()
            }))
            .unwrap();
        assert!(l.update_drag(&drag, (1000., -30.).into()));
        assert_eq!(l.geometry(id).unwrap().size, (1000. - x, 400.).into());
        l.set_viewport((1000., 1000.).into());
        assert_eq!(l.geometry(id).unwrap().size.h, 500.);
    }

    #[test]
    fn resize_and_float_use_requested_width_not_fractional_occupancy() {
        let mut l = LayoutState::default();
        let size = (1000., 800.).into();
        l.set_output_geometry(size, Rectangle::from_size(size), 1.25);
        let id = WindowId::from_raw(1);
        l.insert_window(id, Limits::default());
        l.resize_focused(Resize::width_px(401));
        let drag = l
            .begin_drag(Some(Edges {
                right: true,
                ..Default::default()
            }))
            .unwrap();
        assert!(l.update_drag(&drag, (1., 0.).into()));
        assert_eq!(l.target_size(id).unwrap().w, 402);
        l.resize_focused(Resize::ColumnWidth(
            crate::layout::ResizeChange::PixelsDelta(-1),
        ));
        assert_eq!(l.geometry(id).unwrap().size.w, 400.8);
        l.toggle_floating();
        assert_eq!(l.target_size(id).unwrap().w, 401);
    }

    #[test]
    fn stale_drag_cannot_change_another_selection_or_layer() {
        let mut l = layout();
        let drag = l.begin_drag(l.resize_corner((500., 500.).into())).unwrap();
        l.insert_window(WindowId::from_raw(2), Limits::default());
        let old = l.active_width();
        assert!(!l.update_drag(&drag, (60., 0.).into()));
        assert_eq!(l.active_width(), old);
        let id = WindowId::from_raw(1);
        l.focus_window(id);
        l.toggle_floating();
        let old = l.geometry(id);
        assert!(!l.update_drag(&drag, (60., 0.).into()));
        assert_eq!(l.geometry(id), old);
    }

    #[test]
    fn drag_takeover_starts_at_visible_floating_geometry() {
        let mut l = layout();
        let id = WindowId::from_raw(1);
        l.toggle_floating();
        let target = l.geometry(id).unwrap();
        let visible = Rectangle::new(
            target.loc + Point::<f64, Logical>::from((37.5, -12.25)),
            target.size,
        );
        let drag = l.begin_drag_at(None, Some(visible)).unwrap();
        assert!(l.update_drag(&drag, (0., 0.).into()));
        assert_eq!(l.geometry(id), Some(visible));
    }

    #[test]
    fn scrolled_corner_uses_viewport_and_singleton_allows_height_resize() {
        let mut l = layout();
        for n in 2..=4 {
            l.insert_window(WindowId::from_raw(n), Limits::default());
        }
        let id = WindowId::from_raw(4);
        let rect = l.geometry(id).unwrap();
        let x = rect.loc.x - l.view_x() + rect.size.w - 1.;
        let corner = l.resize_corner((x, 50.).into()).unwrap();
        assert!(corner.right && corner.top);
        let drag = l
            .begin_drag(Some(Edges {
                right: true,
                ..Edges::default()
            }))
            .unwrap();
        assert_eq!(
            drag.edges,
            Some(Edges {
                right: true,
                ..Edges::default()
            })
        );
        assert!(!l.update_drag(&drag, (0.4, 60.).into()));
        assert!(l.update_drag(&drag, (-50., 60.).into()));
        assert_eq!(
            l.geometry(id).unwrap().size,
            (rect.size.w - 50., rect.size.h).into()
        );
    }

    #[test]
    fn fixed_axes_do_not_advertise_or_start_ineffective_resizes() {
        let mut l = layout();
        let id = WindowId::from_raw(1);
        let fixed_width = Limits {
            min: (320, 0).into(),
            max: (320, 0).into(),
        };
        l.update_limits(id, fixed_width);
        let corner = Some(Edges {
            left: true,
            top: true,
            ..Edges::default()
        });
        assert_eq!(
            l.begin_drag(corner).unwrap().edges,
            Some(Edges {
                top: true,
                ..Edges::default()
            })
        );
        l.toggle_floating();
        let drag = l.begin_drag(corner).unwrap();
        assert_eq!(
            drag.edges,
            Some(Edges {
                top: true,
                ..Edges::default()
            })
        );
        assert!(l.update_drag(&drag, (20., 50.).into()));
        assert_eq!(l.geometry(id).unwrap().size.w, 320.);
        l.update_limits(
            id,
            Limits {
                min: (320, 200).into(),
                max: (320, 200).into(),
            },
        );
        assert!(l.begin_drag(corner).is_none());
        assert!(l.begin_drag(None).is_some());
    }

    #[test]
    fn stacked_resize_reserves_sibling_minimum_and_preserves_untouched_width() {
        let mut l = layout();
        let first = WindowId::from_raw(1);
        let second = WindowId::from_raw(2);
        l.update_limits(
            first,
            Limits {
                min: (0, 250).into(),
                ..Limits::default()
            },
        );
        l.insert_window(second, Limits::default());
        assert!(l.consume_or_expel(crate::layout::Step::Prev));
        let drag = l.begin_drag(l.resize_corner((0., 0.).into())).unwrap();
        assert!(l.update_drag(&drag, (0., -700.).into()));
        assert!(!l.update_drag(&drag, (0., -750.).into()));
        assert_eq!(l.geometry(first).unwrap().size.h, 250.);
        assert_eq!(l.geometry(second).unwrap().size.h, 486.);
        let width = l.active_width().unwrap();
        l.set_viewport((1200., 800.).into());
        assert_eq!(l.active_width(), Some(width + 100));
    }
}
