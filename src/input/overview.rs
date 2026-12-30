use super::{
    AxisFrame, AxisSource, ButtonEvent, ButtonState, Duration, Logical, Nagi, Point,
    RegistrationToken, TimeoutAction, Timer, keysyms,
};
use crate::{
    action::Action,
    layout::{FocusDirection, Transfer, WorkspaceId, WorkspaceTarget},
    window::WindowId,
};

type Position = Point<f64, Logical>;
const LEFT: u32 = 0x110;
const RIGHT: u32 = 0x111;

#[derive(Clone, Copy)]
enum Press {
    Select {
        start: Position,
        workspace: WorkspaceId,
        window: Option<(WindowId, Position)>,
    },
    Pan {
        workspace: WorkspaceId,
        last: Position,
    },
}

#[derive(Default)]
pub(super) struct Controls {
    press: Option<Press>,
    scroll: (bool, f64),
    edge: Option<RegistrationToken>,
}

impl Controls {
    pub(super) fn pressed(&self) -> bool {
        self.press.is_some()
    }
}
impl Nagi {
    pub(crate) fn forget_overview_window(&mut self, id: WindowId) {
        if matches!(self.pointer_state.overview.press, Some(Press::Select { window: Some((pressed, _)), .. }) if pressed == id)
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
        let active = self.scene.layout.active_workspace_id();
        if self.scene.overview.pan.remove(&active).is_some() {
            self.scene.invalidate_layout();
            self.request_redraw();
        }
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

    pub(super) fn overview_axis(&mut self, frame: AxisFrame) {
        let shift = self.seat.get_keyboard().unwrap().modifier_state().shift;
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
        let pending = &mut self.pointer_state.overview.scroll;
        if pending.0 != columns || pending.1 * delta < 0. || delta == 0. {
            *pending = (columns, 0.);
        }
        pending.1 += delta;
        if pending.1.abs() < step {
            return;
        }
        pending.1 %= step;
        if columns {
            self.overview_direction(if delta > 0. {
                FocusDirection::Right
            } else {
                FocusDirection::Left
            });
        } else {
            self.overview_step(delta > 0.);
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
        if let Some((id, offset, _)) = self.scene.overview.drag {
            let target = self.scene.overview_drop(point);
            self.cancel_overview_input();
            if let Some(drop) = target {
                let origin = drop.local - offset.downscale(self.scene.overview.scale());
                self.change_workspace(event.serial, |layout| {
                    layout.drop_window(id, drop.target, origin)
                });
            }
            return;
        }
        self.cancel_overview_input();
        let selected = if let Some((id, _)) = window {
            self.scene.overview_hit(point).is_some_and(|w| w.0 == id) && self.focus_window_by_id(id)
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
                window: Some((id, offset)),
                ..
            }) => {
                let delta = point - *start;
                if self.scene.overview.drag.is_none() && delta.x.hypot(delta.y) < 6. {
                    return;
                }
                self.scene.overview.drag = Some((*id, *offset, point));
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
        let (_, _, point) = self.scene.overview.drag?;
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
                    .and_then(|(_, _, p)| state.scene.overview_workspace(p))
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
