use super::{
    AxisFrame, AxisSource, ButtonEvent, ButtonState, Duration, Logical, Nagi, Point,
    RegistrationToken, TimeoutAction, Timer, keysyms,
};
use crate::{
    action::Action,
    layout::{FocusDirection, Transfer, WorkspaceId, WorkspaceTarget},
    window::WindowId,
};
use smithay::reexports::input::Device;

type Position = Point<f64, Logical>;
const LEFT: u32 = 0x110;
const RIGHT: u32 = 0x111;

#[derive(Clone, Copy)]
enum Press {
    Select {
        start: Position,
        workspace: WorkspaceId,
        window: Option<crate::overview::Drag>,
    },
    Pan {
        workspace: WorkspaceId,
        last: Position,
    },
}

#[derive(Default)]
pub(super) struct Controls {
    press: Option<Press>,
    pub(super) scroll: Option<Scroll>,
    swipe: Option<Device>,
    edge: Option<RegistrationToken>,
}

pub(super) struct Scroll {
    device: Option<Device>,
    source: Option<AxisSource>,
    columns: bool,
    step: f64,
    pending: f64,
}

impl Controls {
    pub(super) fn pressed(&self) -> bool {
        self.press.is_some()
    }
}
impl Nagi {
    pub(crate) fn start_device_swipe(&mut self, device: Device) {
        if !self.pointer_state.overview.pressed()
            && self
                .seat
                .get_pointer()
                .is_some_and(|pointer| self.overview_pointer_free(&pointer))
            && !self
                .seat
                .get_touch()
                .is_some_and(|touch| touch.is_grabbed())
            && self.overview_swipe_begin()
        {
            self.pointer_state.overview.swipe = Some(device);
        }
    }

    pub(crate) fn owns_device_swipe(&self, device: &Device) -> bool {
        self.pointer_state.overview.swipe.as_ref() == Some(device)
    }

    pub(crate) fn forget_overview_device(&mut self, device: &Device) {
        if self.owns_device_swipe(device) {
            self.overview_swipe_end(true);
        }
        let scroll = &mut self.pointer_state.overview.scroll;
        if scroll.as_ref().and_then(|s| s.device.as_ref()) == Some(device) {
            *scroll = None;
        }
    }

    pub(crate) fn clear_swipe_device(&mut self) {
        self.pointer_state.overview.swipe = None;
    }

    pub(crate) fn forget_overview_window(&mut self, id: WindowId) {
        if matches!(self.pointer_state.overview.press, Some(Press::Select { window: Some(drag), .. }) if drag.id == id)
        {
            self.cancel_overview_input();
        }
    }

    pub(crate) fn cancel_overview_input(&mut self) {
        let controls = std::mem::take(&mut self.pointer_state.overview);
        if let Some(timer) = controls.edge {
            self.events.remove(timer);
        }
        if self.scene.overview.drag.take().is_some() {
            self.scene.overview.offset_y = 0.;
            self.invalidate_placement();
            self.request_redraw();
        }
    }

    fn overview_step(&mut self, down: bool) {
        self.execute_action(Action::Workspace {
            target: if down {
                WorkspaceTarget::Down
            } else {
                WorkspaceTarget::Up
            },
            transfer: Transfer::Focus,
        });
    }

    fn overview_direction(&mut self, direction: FocusDirection) {
        if !self.execute_action(Action::Focus {
            direction,
            wrap: false,
        }) && matches!(direction, FocusDirection::Up | FocusDirection::Down)
        {
            self.overview_step(direction == FocusDirection::Down);
        }
    }

    pub(super) fn overview_key(&mut self, raw: u32) {
        use FocusDirection::*;
        match raw {
            keysyms::KEY_Escape if self.pointer_state.overview.press.is_some() => {
                self.cancel_overview_input()
            }
            keysyms::KEY_Escape | keysyms::KEY_Return | keysyms::KEY_KP_Enter => {
                self.set_overview(Some(false));
            }
            keysyms::KEY_Left => self.overview_direction(Left),
            keysyms::KEY_Right => self.overview_direction(Right),
            keysyms::KEY_Up => self.overview_direction(Up),
            keysyms::KEY_Down => self.overview_direction(Down),
            keysyms::KEY_Page_Up => self.overview_step(false),
            keysyms::KEY_Page_Down => self.overview_step(true),
            _ => (),
        }
    }
}

impl Controls {
    fn scroll_step(
        &mut self,
        frame: AxisFrame,
        device: Option<Device>,
        shift: bool,
    ) -> Option<FocusDirection> {
        let (x, y, step) = if let Some((x, y)) = frame.v120 {
            (f64::from(x), f64::from(y), 120.)
        } else {
            (
                frame.axis.0,
                frame.axis.1,
                if frame.source == Some(AxisSource::Finger) {
                    60.
                } else {
                    15.
                },
            )
        };
        let horizontal = x.abs() > y.abs();
        let delta = if horizontal { x } else { y };
        let columns = horizontal || shift;
        let scroll = &mut self.scroll;
        let previous = scroll
            .as_ref()
            .filter(|s| {
                s.device == device
                    && s.source == frame.source
                    && s.step == step
                    && s.columns == columns
                    && s.pending * delta > 0.
            })
            .map_or(0., |s| s.pending);
        let total = previous + delta;
        let pending = total % step;
        *scroll = (pending != 0.).then_some(Scroll {
            device,
            source: frame.source,
            columns,
            step,
            pending,
        });
        if total.abs() < step {
            return None;
        }
        Some(match (columns, delta > 0.) {
            (true, true) => FocusDirection::Right,
            (true, false) => FocusDirection::Left,
            (false, true) => FocusDirection::Down,
            (false, false) => FocusDirection::Up,
        })
    }
}

impl Nagi {
    pub(super) fn overview_axis(&mut self, frame: AxisFrame, device: Option<Device>) {
        let shift = self.seat.get_keyboard().unwrap().modifier_state().shift;
        match self
            .pointer_state
            .overview
            .scroll_step(frame, device, shift)
        {
            Some(FocusDirection::Up) => self.overview_step(false),
            Some(FocusDirection::Down) => self.overview_step(true),
            Some(direction) => self.overview_direction(direction),
            None => (),
        }
    }

    pub(super) fn overview_button(&mut self, event: &ButtonEvent, point: Position) {
        if event.state == ButtonState::Pressed {
            if self.pointer_state.overview.press.is_some() {
                return;
            }
            let Some(workspace) = self.scene.overview_workspace(point) else {
                return;
            };
            self.pointer_state.overview.press = match event.button {
                LEFT => Some(Press::Select {
                    start: point,
                    workspace,
                    window: self.scene.overview_hit(point),
                }),
                RIGHT => Some(Press::Pan {
                    workspace,
                    last: point,
                }),
                _ => None,
            };
            return;
        }
        let press = self.pointer_state.overview.press;
        if let Some(Press::Pan { .. }) = press
            && event.button == RIGHT
        {
            self.cancel_overview_input();
            return;
        }
        let Some(Press::Select {
            workspace, window, ..
        }) = press
        else {
            return;
        };
        if event.button != LEFT {
            return;
        }
        if let Some(drag) = self.scene.overview.drag {
            let target = self.scene.overview_drop(point);
            self.cancel_overview_input();
            if let Some(drop) = target {
                let origin = drop.local - drag.offset.downscale(self.scene.overview.scale());
                self.change_workspace(event.serial, |layout| {
                    layout.drop_window(drag.id, drop.target, origin)
                });
            }
            return;
        }
        self.cancel_overview_input();
        let selected = if let Some(drag) = window {
            self.scene
                .overview_hit(point)
                .is_some_and(|w| w.id == drag.id)
                && self.focus_window_by_id(drag.id)
        } else {
            self.scene.overview_workspace(point) == Some(workspace)
                && self.change_workspace(event.serial, |layout| layout.select_workspace(workspace))
        };
        if selected {
            self.set_overview(Some(false));
        }
    }

    pub(super) fn overview_motion(&mut self, point: Position) {
        let zoom = self.scene.overview.scale();
        match &mut self.pointer_state.overview.press {
            Some(Press::Pan { workspace, last }) => {
                let delta = (last.x - point.x) / zoom;
                *last = point;
                if delta == 0. || !self.scene.pan_overview(*workspace, delta) {
                    return;
                }
            }
            Some(Press::Select {
                start,
                window: Some(drag),
                ..
            }) => {
                let delta = point - *start;
                if self.scene.overview.drag.is_none() && delta.x.hypot(delta.y) < 6. {
                    return;
                }
                drag.point = point;
                self.scene.overview.drag = Some(*drag);
                self.update_drag_edge();
            }
            _ => return,
        }
        self.invalidate_placement();
        self.request_redraw();
    }

    // Scroll the preview, not the actual workspace selection. No timer runs
    // with a stationary drag in the interior or after the last reachable row.
    fn drag_edge(&self) -> Option<(f64, f64)> {
        let point = self.scene.overview.drag?.point;
        let size = self.scene.bounds()?.size.to_f64();
        let speed = |p: f64, span: f64| ((p - 28.).min(0.) + (p - span + 28.).max(0.)) / 28.;
        let dx = speed(point.x, size.w);
        let dy = speed(point.y, size.h);
        let current = self.scene.layout.active_workspace_index() as f64;
        let mut y = self.scene.overview.offset_y;
        if dy != 0. {
            let last = self.scene.layout.workspace_count() as f64 - 1.;
            y = (y - 0.045 * dy).clamp(current - last, current);
        }
        (dx != 0. || y != self.scene.overview.offset_y).then_some((dx, y))
    }

    fn update_drag_edge(&mut self) {
        if self.pointer_state.overview.edge.is_some() || self.drag_edge().is_none() {
            return;
        }
        let timer = Timer::from_duration(Duration::from_millis(180));
        let result = self.events.insert_source(timer, move |_, _, state| {
            let Some((dx, y)) = state.drag_edge() else {
                state.pointer_state.overview.edge = None;
                return TimeoutAction::Drop;
            };
            let vertical = state.scene.overview.offset_y != y;
            state.scene.overview.offset_y = y;
            let horizontal = dx != 0.
                && state
                    .scene
                    .overview
                    .drag
                    .and_then(|drag| state.scene.overview_workspace(drag.point))
                    .is_some_and(|ws| state.scene.pan_overview(ws, dx * 30.));
            if !vertical && !horizontal {
                state.pointer_state.overview.edge = None;
                return TimeoutAction::Drop;
            }
            state.invalidate_placement();
            state.request_redraw();
            TimeoutAction::ToDuration(Duration::from_millis(16))
        });
        match result {
            Ok(token) => self.pointer_state.overview.edge = Some(token),
            Err(err) => self.fail(err.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::backend::input::{Axis, InputTime};

    #[test]
    fn overview_scroll_does_not_mix_units_axes_or_stopped_gestures() {
        let mut controls = Controls::default();
        let wheel = |ticks| {
            AxisFrame::new(InputTime::from_millis(0))
                .source(AxisSource::Wheel)
                .v120(Axis::Vertical, ticks)
        };
        let finger = |value| {
            AxisFrame::new(InputTime::from_millis(0))
                .source(AxisSource::Finger)
                .value(Axis::Vertical, value)
        };
        let mut step = |frame, shift| controls.scroll_step(frame, None, shift);
        assert_eq!(step(wheel(100), false), None);
        assert_eq!(step(finger(20.), false), None);
        assert_eq!(step(finger(0.), false), None);
        assert_eq!(step(finger(40.), false), None);
        assert_eq!(step(finger(20.), false), Some(FocusDirection::Down));
        assert_eq!(step(wheel(90), true), None);
        assert_eq!(step(wheel(40), false), None);
        assert_eq!(step(wheel(-80), false), None);
        assert_eq!(step(wheel(-60), false), Some(FocusDirection::Up));
        assert_eq!(step(wheel(-100), false), Some(FocusDirection::Up));
    }
}
