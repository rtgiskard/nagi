use super::{ButtonGrab, Nagi};
use crate::{layout::Edges, window::WindowId};
use smithay::{
    input::pointer::{
        ButtonEvent, CursorIcon, CursorImageStatus, Focus, GrabStartData, PointerHandle,
    },
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel::ResizeEdge,
        wayland_server::protocol::wl_seat::WlSeat,
    },
    utils::{Logical, Point, Rectangle, Serial},
    wayland::shell::xdg::ToplevelSurface,
};

fn drag_icon(edges: Option<Edges>) -> CursorIcon {
    use CursorIcon::*;
    let Some(e) = edges else { return Grabbing };
    match (e.left || e.right, e.top || e.bottom) {
        (true, true) if e.left == e.top => NwseResize,
        (true, true) => NeswResize,
        (true, false) => EwResize,
        (false, true) => NsResize,
        (false, false) => unreachable!("empty resize rejected by layout"),
    }
}

impl Nagi {
    pub(crate) fn resizing(&self) -> bool {
        self.pointer_state
            .window_drag
            .as_ref()
            .is_some_and(|drag| drag.edges.is_some())
    }

    pub(super) fn window_button(
        &mut self,
        pointer: &PointerHandle<Self>,
        event: &ButtonEvent,
    ) -> bool {
        const LEFT: u32 = 0x110;
        const RIGHT: u32 = 0x111;
        if !matches!(event.button, LEFT | RIGHT)
            || self.drag.is_some()
            || self.popup_grab.is_some()
            || self.scene.covering().is_some()
        {
            return false;
        }
        let Some(hit) = self.pointer_state.hit.as_ref() else {
            return false;
        };
        let mods = self.seat.get_keyboard().unwrap().modifier_state();
        if !mods.logo
            || mods.ctrl
            || mods.shift
            || mods.alt
            || mods.iso_level3_shift
            || mods.iso_level5_shift
        {
            return false;
        }
        let Some(crate::scene::Target::Window(id)) = hit.target else {
            return false;
        };
        if self.scene.exclusive_layer().is_some() {
            return false;
        }
        self.focus_input_target(Some(crate::scene::Target::Window(id)), event.serial);
        let location = pointer.current_location();
        let edges = if event.button == RIGHT {
            let Some(rect) = self.visible_window_rect(id) else {
                return false;
            };
            let Some(corner) = self.scene.layout.resize_corner_at(location, rect) else {
                return false;
            };
            Some(corner)
        } else {
            None
        };
        self.begin_window_drag(
            pointer,
            GrabStartData {
                focus: None,
                button: event.button,
                location,
            },
            event.serial,
            id,
            edges,
        )
    }

    pub(crate) fn request_window_drag(
        &mut self,
        surface: ToplevelSurface,
        seat: WlSeat,
        serial: Serial,
        edge: Option<ResizeEdge>,
    ) {
        if !self.seat.owns(&seat)
            || self.drag.is_some()
            || self.popup_grab.is_some()
            || self.pointer_state.buttons.len() != 1
        {
            return;
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let Some(start) = self.press_start(&pointer, serial) else {
            return;
        };
        let Some(id) = self.scene.windows.id_for_surface(surface.wl_surface()) else {
            return;
        };
        if self.scene.windows.owner(&start.focus.as_ref().unwrap().0) != Some(id) {
            return;
        }
        let edges = if let Some(edge) = edge {
            use ResizeEdge::{
                Bottom, BottomLeft, BottomRight, Left, Right, Top, TopLeft, TopRight,
            };
            if edge == ResizeEdge::None {
                return;
            }
            Some(Edges {
                left: matches!(edge, Left | TopLeft | BottomLeft),
                right: matches!(edge, Right | TopRight | BottomRight),
                top: matches!(edge, Top | TopLeft | TopRight),
                bottom: matches!(edge, Bottom | BottomLeft | BottomRight),
            })
        } else {
            None
        };
        let origin = start.location;
        if self.begin_window_drag(&pointer, start, serial, id, edges) {
            // A decoration can cross its drag threshold before sending move.
            self.drag_window(origin, pointer.current_location());
        }
    }

    fn visible_window_rect(&self, id: WindowId) -> Option<Rectangle<f64, Logical>> {
        let mut rect = self.scene.layout.geometry(id)?;
        rect.loc += self.scene.displacement(id);
        if !self.scene.layout.floating_active() {
            rect.loc.x -= self.scene.view_x();
        }
        Some(rect)
    }

    fn begin_window_drag(
        &mut self,
        pointer: &PointerHandle<Self>,
        mut start: GrabStartData<Self>,
        serial: Serial,
        id: WindowId,
        edges: Option<Edges>,
    ) -> bool {
        if self.focused_window() != Some(id) || self.scene.covering().is_some() {
            return false;
        }
        let visible = self.visible_window_rect(id);
        let Some(drag) = self.scene.layout.begin_drag_at(edges, visible) else {
            return false;
        };
        self.input_trigger = None;
        self.pointer_state.hit = None;
        self.scene.interactive_drag = None;
        self.scene.interactive_drop = None;
        // The compositor owns the remaining chord, even if the window vanishes.
        start.focus = None;
        pointer.set_grab(self, ButtonGrab::Window(start), serial, Focus::Clear);
        self.set_pointer_image(CursorImageStatus::Named(drag_icon(drag.edges)));
        self.pointer_state.window_drag = Some(drag);
        if drag.edges.is_some() {
            self.scene.windows.set_resizing(id, true);
        }
        if self.scene.reflowing() || (!self.scene.layout.floating_active() && self.scene.moving()) {
            self.scene.snap_to_target();
            self.active_layout_changed();
        }
        true
    }

    pub(super) fn drag_window(&mut self, origin: Point<f64, Logical>, point: Point<f64, Logical>) {
        let delta = point - origin;
        let Some(grab) = self.pointer_state.window_drag else {
            return;
        };
        if crate::layout::LayoutState::is_tiled_move(&grab) {
            const START_THRESHOLD: f64 = 8.;
            if self.scene.interactive_drag.is_none()
                && delta.x * delta.x + delta.y * delta.y < START_THRESHOLD * START_THRESHOLD
            {
                return;
            }
            self.scene.interactive_drag = Some(crate::overview::Drag {
                id: grab.id,
                offset: origin - grab.start.loc,
                point,
                scale: 1.,
            });
            self.scene.interactive_drop = Some(self.scene.layout.drop_target(point).1);
            self.redraw_active_placement();
            return;
        }
        let layout = &mut self.scene.layout;
        if !layout.update_drag(&grab, delta) {
            return;
        }
        if grab.edges.is_some() {
            let id = grab.id;
            let column = layout.active_column();
            if layout.floating_active() {
                self.resize_window(id);
            } else {
                self.resize_layout(Some(column));
            }
        }
        self.nagi_shell.drag_changed();
        self.redraw_active_placement();
    }

    pub(super) fn end_window_drag(&mut self, commit: bool) {
        let Some(grab) = self.pointer_state.window_drag.take() else {
            return;
        };
        if let Some(drag) = self.scene.interactive_drag.take() {
            self.scene.interactive_drop = None;
            let layout = &mut self.scene.layout;
            if commit
                && layout.drop_window(
                    grab.id,
                    layout.drop_target(drag.point).0,
                    drag.point - drag.offset,
                )
            {
                self.resize_layout(None);
                self.active_layout_changed();
            } else {
                self.redraw_active_placement();
            }
        }
        if grab.edges.is_some() {
            self.scene.windows.set_resizing(grab.id, false);
        }
        self.set_pointer_image(CursorImageStatus::default_named());
        self.nagi_shell.flush_drag();
    }

    pub(crate) fn cancel_window_drag(&mut self) {
        self.end_window_drag(false);
    }

    pub(crate) fn forget_window_drag(&mut self, id: WindowId) {
        if self
            .pointer_state
            .window_drag
            .as_ref()
            .is_some_and(|grab| grab.id == id)
        {
            self.cancel_window_drag();
        }
    }
}
