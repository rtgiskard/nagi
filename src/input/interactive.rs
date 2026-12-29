use super::{ButtonGrab, Nagi};
use crate::{
    layout::{Drag, Edges},
    window::WindowId,
};
use smithay::{
    input::pointer::{ButtonEvent, Focus, GrabStartData, PointerHandle},
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel::ResizeEdge,
        wayland_server::protocol::wl_seat::WlSeat,
    },
    utils::{Logical, Point, Serial},
    wayland::shell::xdg::ToplevelSurface,
};

pub(super) struct WindowDrag {
    id: WindowId,
    drag: Drag,
    resizing: bool,
}

impl super::PointerState {
    pub(crate) fn resizing(&self) -> bool {
        self.window_drag.as_ref().is_some_and(|grab| grab.resizing)
    }
}

impl Nagi {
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
            let mut point = location;
            // Click-to-focus may have just started a scroll. Pick the corner
            // under the pointer, not the one at the end of the animation.
            if !self.scene.layout.floating_active() {
                point.x += self.scene.view_x() - self.scene.layout.view_x();
            }
            let Some(corner) = self.scene.layout.resize_corner(point) else {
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
            self.drag_window(pointer.current_location() - origin);
        }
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
        let Some(drag) = self.scene.layout.begin_drag(edges) else {
            return false;
        };
        self.popup_trigger = None;
        self.pointer_state.hit = None;
        // The compositor owns the remaining chord, even if the window vanishes.
        start.focus = None;
        pointer.set_grab(self, ButtonGrab::Window(start), serial, Focus::Clear);
        self.pointer_state.window_drag = Some(WindowDrag {
            id,
            drag,
            resizing: edges.is_some(),
        });
        if edges.is_some() {
            self.scene.windows.set_resizing(id, true);
        }
        if !self.scene.layout.floating_active() && self.scene.scrolling() {
            self.scene.snap_to_target();
            self.invalidate_scene();
            self.request_redraw();
        }
        true
    }

    pub(super) fn drag_window(&mut self, delta: Point<f64, Logical>) {
        let Some(grab) = &self.pointer_state.window_drag else {
            return;
        };
        let layout = &mut self.scene.layout;
        if !layout.update_drag(&grab.drag, delta) {
            return;
        }
        if grab.resizing {
            let id = grab.id;
            let column = layout.active_column();
            if layout.floating_active() {
                self.resize_window(id);
            } else {
                self.resize_layout(Some(column));
            }
        }
        self.subscriptions.drag_changed();
        self.invalidate_placement();
        self.request_redraw();
    }

    pub(crate) fn finish_window_drag(&mut self) {
        if let Some(grab) = self.pointer_state.window_drag.take() {
            self.subscriptions.flush_drag();
            if grab.resizing {
                self.scene.windows.set_resizing(grab.id, false);
            }
        }
    }

    pub(crate) fn forget_window_drag(&mut self, id: WindowId) {
        if self
            .pointer_state
            .window_drag
            .as_ref()
            .is_some_and(|grab| grab.id == id)
        {
            self.pointer_state.window_drag = None;
        }
    }
}
