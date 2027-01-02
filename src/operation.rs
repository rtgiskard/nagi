use smithay::utils::SERIAL_COUNTER;

use crate::{
    layout::{
        ColumnDisplay, FocusDirection, OutputItem, Resize, ResizeChange, Selection, Step,
        WorkspaceId, WorkspaceTarget,
    },
    state::Nagi,
    window::{Mode, TagAction, WindowId},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum FocusTarget {
    Member {
        selection: Selection,
        step: Step,
        wrap: bool,
    },
    Window(WindowId),
    Last,
    WorkspaceWrap(Step),
    Urgent,
    Workspace(WorkspaceTarget),
    WorkspaceId(WorkspaceId),
    Output(OutputTarget),
    Layer,
    Floating,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WindowTarget {
    Selected,
    Id(WindowId),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Outcome {
    Applied,
    Unchanged,
    NotFound,
    Rejected,
}

impl Outcome {
    pub(crate) fn applied(self) -> bool {
        self == Self::Applied
    }
    fn changed(changed: bool) -> Self {
        if changed {
            Self::Applied
        } else {
            Self::Unchanged
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum OutputTarget {
    Direction(FocusDirection),
    Next,
    Previous,
    Connector(std::rc::Rc<str>),
}

impl OutputTarget {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        use FocusDirection::*;
        Some(match name {
            "next" => Self::Next,
            "previous" => Self::Previous,
            "up" => Self::Direction(Up),
            "down" => Self::Direction(Down),
            "left" => Self::Direction(Left),
            "right" => Self::Direction(Right),
            _ => return Self::connector(name),
        })
    }

    pub(crate) fn connector(name: &str) -> Option<Self> {
        if name.is_empty() || name.trim() != name || name.contains(char::is_control) {
            return None;
        }
        Some(Self::Connector(name.into()))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Destination {
    Workspace(WorkspaceTarget),
    Output(OutputTarget),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Transfer {
    Selection {
        selection: Selection,
        destination: Destination,
    },
    Workspace {
        output: OutputTarget,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DesiredState {
    On,
    Off,
    Toggle,
}

impl DesiredState {
    pub(crate) fn enabled(self) -> Option<bool> {
        match self {
            Self::On => Some(true),
            Self::Off => Some(false),
            Self::Toggle => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WindowMode {
    Floating,
    Cover(Mode),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ColumnOperation {
    SetDisplay(Option<ColumnDisplay>),
    ConsumeOrExpel(Step),
    Expand,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Operation {
    Focus(FocusTarget),
    Move(Selection, Step),
    MoveFloating(FocusDirection),
    Transfer(Transfer),
    ReorderWorkspace(Step),
    SetWindowMode {
        mode: WindowMode,
        state: DesiredState,
    },
    Resize(Resize),
    Column(ColumnOperation),
    CenterColumn,
    Tag(TagAction),
    Close(WindowTarget),
    SetOverview(DesiredState),
    ReloadConfig,
    Quit,
}

pub(crate) fn parse_positive_id(value: &str) -> Option<u64> {
    (!value.starts_with('+'))
        .then(|| value.parse().ok())
        .flatten()
        .filter(|&id| id != 0)
}

impl Operation {
    pub(crate) fn output(target: OutputTarget, object: Option<OutputItem>) -> Self {
        match object {
            None => Self::Focus(FocusTarget::Output(target)),
            Some(OutputItem::Selection(selection)) => Self::Transfer(Transfer::Selection {
                selection,
                destination: Destination::Output(target),
            }),
            Some(OutputItem::Workspace) => Self::Transfer(Transfer::Workspace { output: target }),
        }
    }

    pub(crate) fn parse(
        name: &str,
        arg: Option<&str>,
        second: Option<&str>,
        wrap: Option<bool>,
    ) -> Option<Self> {
        use FocusDirection::*;
        let step = match arg {
            Some("prev") => Some(Step::Prev),
            Some("next") => Some(Step::Next),
            _ => None,
        };
        if wrap.is_some()
            && (step.is_none()
                || !matches!(name, "focus-window" | "focus-column" | "focus-workspace"))
        {
            return None;
        }
        if name == "tag" {
            return TagAction::parse(arg?, second).map(Self::Tag);
        }
        if second.is_some() {
            return None;
        }
        let Some(arg) = arg else {
            return Some(match name {
                "close-window" => Self::Close(WindowTarget::Selected),
                "quit" => Self::Quit,
                "center-column" => Self::CenterColumn,
                "expand-column" => Self::Column(ColumnOperation::Expand),
                _ => return None,
            });
        };
        let state = || match arg {
            "on" => Some(DesiredState::On),
            "off" => Some(DesiredState::Off),
            "toggle" => Some(DesiredState::Toggle),
            _ => None,
        };
        Some(match name {
            "set-column-display" => Self::Column(ColumnOperation::SetDisplay(match arg {
                "toggle" => None,
                _ => Some(arg.parse().ok()?),
            })),
            "set-floating" => Self::SetWindowMode {
                mode: WindowMode::Floating,
                state: state()?,
            },
            "set-overview" => Self::SetOverview(state()?),
            "set-fullscreen" => Self::SetWindowMode {
                mode: WindowMode::Cover(Mode::Fullscreen),
                state: state()?,
            },
            "set-maximized" => Self::SetWindowMode {
                mode: WindowMode::Cover(Mode::Maximize),
                state: state()?,
            },
            "set-column-full-width" => Self::Resize(Resize::FullWidth(state()?)),
            "focus-layer" if arg == "toggle" => Self::Focus(FocusTarget::Layer),
            "focus-floating" if arg == "next" => Self::Focus(FocusTarget::Floating),
            "focus-output"
            | "move-window-to-output"
            | "move-column-to-output"
            | "move-workspace-to-output" => {
                let object = match name {
                    "focus-output" => None,
                    "move-window-to-output" => Some(OutputItem::Selection(Selection::Window)),
                    "move-column-to-output" => Some(OutputItem::Selection(Selection::Column)),
                    _ => Some(OutputItem::Workspace),
                };
                Self::output(OutputTarget::parse(arg)?, object)
            }
            "focus-workspace" | "move-window-to-workspace" | "move-column-to-workspace" => {
                let target = match step {
                    Some(step) if wrap == Some(true) => {
                        return Some(Self::Focus(FocusTarget::WorkspaceWrap(step)));
                    }
                    Some(step) => WorkspaceTarget::Relative(step),
                    None if !arg.starts_with('+') => WorkspaceTarget::Index(arg.parse().ok()?),
                    _ => return None,
                };
                if name == "focus-workspace" {
                    Self::Focus(FocusTarget::Workspace(target))
                } else {
                    Self::Transfer(Transfer::Selection {
                        destination: Destination::Workspace(target),
                        selection: if name == "move-window-to-workspace" {
                            Selection::Window
                        } else {
                            Selection::Column
                        },
                    })
                }
            }
            "focus-window" if arg == "urgent" => Self::Focus(FocusTarget::Urgent),
            "focus-window" if arg == "last" => Self::Focus(FocusTarget::Last),
            "focus-window" | "focus-column" => Self::Focus(FocusTarget::Member {
                selection: if name == "focus-window" {
                    Selection::Window
                } else {
                    Selection::Column
                },
                step: step?,
                wrap: wrap.unwrap_or(false),
            }),
            "consume-or-expel" => Self::Column(ColumnOperation::ConsumeOrExpel(step?)),
            "move-workspace" => Self::ReorderWorkspace(step?),
            "move-window" => Self::Move(Selection::Window, step?),
            "move-column" => Self::Move(Selection::Column, step?),
            "move-floating" => Self::MoveFloating(match arg {
                "up" => Up,
                "down" => Down,
                "left" => Left,
                "right" => Right,
                _ => return None,
            }),
            "set-column-width" => return size(arg, Resize::ColumnWidth),
            "set-window-height" => return size(arg, Resize::WindowHeight),
            _ => return None,
        })
    }
}

fn size(arg: &str, axis: fn(ResizeChange) -> Resize) -> Option<Operation> {
    use ResizeChange::*;
    let resize = axis(match arg {
        "next" | "previous" => Preset(arg == "next"),
        "reset" => Reset,
        _ => {
            let percent = arg.strip_suffix('%');
            let n = percent.unwrap_or(arg).parse().ok()?;
            match (percent.is_some(), arg.starts_with(['+', '-'])) {
                (true, true) => PercentDelta(n),
                (true, false) => Percent(n),
                (false, true) => PixelsDelta(n),
                (false, false) => Pixels(n),
            }
        }
    });
    resize.valid().then_some(Operation::Resize(resize))
}

impl Nagi {
    fn resize_selection(&mut self, change: Resize) -> bool {
        if self.scene.covering().is_some() || !self.scene.layout.accepts_resize(change) {
            return false;
        }
        let before = self.scene.before_reflow();
        let layout = &mut self.scene.layout;
        if layout.floating_active() {
            if !layout.resize_float(change) {
                self.scene.cancel_reflow(before);
                return false;
            }
            self.cancel_window_drag();
            self.resize_window(self.scene.layout.focused_window().unwrap());
        } else {
            let old = layout.active_width();
            if !layout.resize_focused(change) {
                self.scene.cancel_reflow(before);
                return false;
            }
            let unchanged =
                !matches!(change, Resize::WindowHeight(_)) && old == layout.active_width();
            self.cancel_window_drag();
            if unchanged {
                self.scene.cancel_reflow(before);
                return true;
            }
            self.resize_layout(Some(self.scene.layout.active_column()));
        }
        self.scene.after_reflow(before);
        self.active_layout_changed();
        true
    }

    fn operate_output(&mut self, target: &OutputTarget, object: Option<OutputItem>) -> Outcome {
        match self.scene.resolve_output(target) {
            Some(id) => Outcome::changed(self.navigate_output(&id, object)),
            None if matches!(target, OutputTarget::Connector(_)) => Outcome::NotFound,
            None => Outcome::Unchanged,
        }
    }

    fn activate_workspace(&mut self, id: WorkspaceId) -> Outcome {
        let layout = &self.scene.layout;
        if layout.active_workspace_id() == id {
            return Outcome::Unchanged;
        }
        let local = layout
            .workspaces()
            .find(|ws| ws.id == id)
            .map(|ws| ws.index);
        if let Some(index) = local {
            let target = WorkspaceTarget::Index(index.try_into().unwrap());
            return self.operate_workspace(target, None);
        }
        let target = self
            .scene
            .output_ids()
            .filter(|output| Some(*output) != layout.active_output())
            .find_map(|output| {
                let ws = layout.workspaces_for(output).find(|ws| ws.id == id)?;
                Some((output.clone(), ws.index, ws.active))
            });
        let Some((output, index, active)) = target else {
            return Outcome::NotFound;
        };
        Outcome::changed(if active {
            self.navigate_output(&output, None)
        } else {
            let target = WorkspaceTarget::Index(index.try_into().unwrap());
            self.focus_other_output(&output, |layout| layout.switch_workspace(target, None))
        })
    }

    fn operate_workspace(
        &mut self,
        target: WorkspaceTarget,
        selection: Option<Selection>,
    ) -> Outcome {
        if self.scene.exclusive_layer().is_none()
            && let Some(apply) = self.scene.layout.plan_workspace(target, selection)
            && self.navigate_workspace(SERIAL_COUNTER.next_serial(), selection, |layout| {
                Some(apply(layout))
            })
        {
            return Outcome::Applied;
        }
        self.workspace_failure(target)
    }

    // An index just past the last occupied slot may create a new workspace.
    fn workspace_failure(&self, target: WorkspaceTarget) -> Outcome {
        if let WorkspaceTarget::Index(index) = target
            && index.get() > self.scene.layout.workspace_count()
        {
            Outcome::NotFound
        } else {
            Outcome::Unchanged
        }
    }

    fn focus_target(&mut self, target: &FocusTarget) -> Outcome {
        use FocusTarget as Focus;
        Outcome::changed(match *target {
            Focus::Layer => self.change_focus(
                SERIAL_COUNTER.next_serial(),
                crate::layout::LayoutState::switch_layer,
            ),
            Focus::Floating => self.change_focus(
                SERIAL_COUNTER.next_serial(),
                crate::layout::LayoutState::cycle_floating,
            ),
            Focus::Window(id) => {
                if self.scene.windows.mapped_toplevel(id).is_none() {
                    return Outcome::NotFound;
                }
                self.focus_window_by_id(id)
            }
            Focus::Urgent => self
                .scene
                .windows
                .oldest_urgent()
                .is_some_and(|id| self.focus_window_by_id(id)),
            Focus::Last => self
                .scene
                .windows
                .previous_window(self.focused_window())
                .is_some_and(|id| self.focus_window_by_id(id)),
            Focus::Member {
                selection,
                step,
                wrap,
            } => self.change_focus(SERIAL_COUNTER.next_serial(), |layout| {
                layout.focus_member(selection, step, wrap).is_some()
            }),
            Focus::WorkspaceWrap(step) => {
                // Cycle the published workspaces without creating another empty tail.
                let layout = &self.scene.layout;
                let current = layout.active_workspace_index();
                let count = layout.workspace_count();
                let Some(index) = step.adjacent(current, count, true) else {
                    return Outcome::Unchanged;
                };
                return self.operate_workspace(
                    WorkspaceTarget::Index((index + 1).try_into().unwrap()),
                    None,
                );
            }
            Focus::Output(ref output) => return self.operate_output(output, None),
            Focus::WorkspaceId(id) => return self.activate_workspace(id),
            Focus::Workspace(target) => return self.operate_workspace(target, None),
        })
    }

    pub(crate) fn execute_operation(&mut self, action: &Operation) -> Outcome {
        use Outcome::*;
        if !matches!(action, Operation::ReloadConfig)
            && (self.stopping || self.session_lock_active())
        {
            return Unchanged;
        }
        // Explicit close targets do not depend on the selection under a layer.
        if matches!(self.keyboard_root, Some(crate::scene::Target::Layer(_))) {
            match action {
                Operation::Quit
                | Operation::Close(WindowTarget::Id(_))
                | Operation::ReloadConfig
                | Operation::Focus(_)
                | Operation::SetOverview(_) => {}
                Operation::Transfer(Transfer::Selection {
                    destination: Destination::Workspace(target),
                    ..
                }) => return self.workspace_failure(*target),
                _ => return Unchanged,
            }
        }
        let before = match *action {
            Operation::Move(selection, step) => {
                if self.scene.layout.floating_active() || self.scene.covering().is_some() {
                    return Unchanged;
                }
                let Some(target) = self.scene.layout.move_target(selection, step) else {
                    return Unchanged;
                };
                let tabs = matches!(target, crate::layout::MoveTarget::Window { tabs: true, .. });
                if tabs {
                    self.scene.layout.apply_move(target);
                    self.cancel_window_drag();
                    self.desktop_changed();
                    if self.scene.layout.options.tab_indicator.is_some() {
                        self.request_active_redraw();
                    }
                    return Applied;
                }
                let before = self.scene.before_reflow();
                self.scene.layout.apply_move(target);
                self.cancel_window_drag();
                if matches!(target, crate::layout::MoveTarget::Window { .. }) {
                    self.resize_layout(Some(self.scene.layout.active_column()));
                }
                before
            }
            Operation::MoveFloating(direction) => {
                if !self.scene.layout.floating_active() || self.scene.covering().is_some() {
                    return Unchanged;
                }
                let Some(target) = self.scene.layout.float_move_target(direction) else {
                    return Unchanged;
                };
                let before = self.scene.before_reflow();
                self.scene.layout.move_float(target);
                self.cancel_window_drag();
                before
            }
            Operation::Column(column) => {
                if self.scene.covering().is_some() || self.scene.layout.floating_active() {
                    return Unchanged;
                }
                let Some(edit) = self.scene.layout.column_edit(column) else {
                    return Unchanged;
                };
                let before = self.scene.before_reflow();
                let Some((current, other)) = self.scene.layout.apply_column_edit(edit) else {
                    self.scene.cancel_reflow(before);
                    return Unchanged;
                };
                self.cancel_window_drag();
                self.resize_layout(Some(current));
                if let Some(other) = other {
                    self.resize_layout(Some(other));
                }
                before
            }
            Operation::CenterColumn => {
                if self.scene.covering().is_some() || self.scene.layout.floating_active() {
                    return Unchanged;
                }
                let view = self.scene.layout.view_x();
                if !self.scene.layout.center_column() {
                    return Unchanged;
                }
                self.cancel_window_drag();
                self.scene.scroll_from(view);
                None
            }
            Operation::SetWindowMode { mode, state } => {
                let Some(id) = self.scene.layout.focused_window() else {
                    return Unchanged;
                };
                let enable = state.enabled();
                if let WindowMode::Cover(mode) = mode {
                    return Outcome::changed(
                        enable != Some(self.scene.windows.mode_enabled(id, mode))
                            && self.set_mode(id, mode, enable),
                    );
                }
                if self.scene.covering().is_some()
                    || enable == Some(self.scene.layout.floating_active())
                {
                    return Unchanged;
                }
                let before = self.scene.before_reflow();
                self.cancel_window_drag();
                if let Some(column) = self.scene.layout.toggle_floating() {
                    self.resize_layout(Some(column));
                }
                self.resize_window(id);
                self.scene
                    .windows
                    .refresh_policy(id, self.scene.layout.is_floating(id));
                self.scene.workspace_changed();
                before
            }
            Operation::Resize(change) => return Outcome::changed(self.resize_selection(change)),
            Operation::ReloadConfig => {
                return match crate::reload::apply(self) {
                    Ok(()) => Applied,
                    Err(error) => {
                        eprintln!("nagi: configuration reload rejected: {error}");
                        Rejected
                    }
                };
            }
            Operation::Tag(ref tag) => {
                return Outcome::changed(
                    self.scene
                        .layout
                        .focused_window()
                        .is_some_and(|id| self.change_tags(id, tag)),
                );
            }
            Operation::Quit => {
                self.request_exit();
                return Applied;
            }
            Operation::SetOverview(state) => {
                return Outcome::changed(self.set_overview(state.enabled()));
            }
            Operation::Close(target) => {
                let surface = match target {
                    WindowTarget::Id(id) => {
                        let Some(surface) = self.scene.windows.mapped_toplevel(id) else {
                            return NotFound;
                        };
                        surface
                    }
                    WindowTarget::Selected => {
                        let Some(surface) = self
                            .scene
                            .layout
                            .focused_window()
                            .and_then(|id| self.scene.windows.get(id).toplevel())
                        else {
                            return Unchanged;
                        };
                        surface
                    }
                };
                surface.send_close();
                return Applied;
            }
            Operation::Focus(ref target) => return self.focus_target(target),
            Operation::Transfer(Transfer::Selection {
                selection,
                ref destination,
            }) => {
                return match destination {
                    Destination::Workspace(target) => {
                        self.operate_workspace(*target, Some(selection))
                    }
                    Destination::Output(output) => {
                        self.operate_output(output, Some(OutputItem::Selection(selection)))
                    }
                };
            }
            Operation::Transfer(Transfer::Workspace { ref output }) => {
                return self.operate_output(output, Some(OutputItem::Workspace));
            }
            Operation::ReorderWorkspace(step) => {
                if !self.scene.layout.move_workspace(step) {
                    return Unchanged;
                }
                self.desktop_changed();
                self.scene.refresh_slide_tabs();
                if self.scene.overview.visible() {
                    self.redraw_active_placement();
                }
                return Applied;
            }
        };
        self.scene.after_reflow(before);
        self.active_layout_changed();
        Applied
    }
}

#[cfg(test)]
mod tests {
    use super::Operation;
    use crate::protocol::test_support::Server;
    use smithay::backend::input::{ButtonState, InputTime, KeyState, Keycode};

    #[test]
    fn size_limits_distinguish_absolute_values_and_signed_deltas() {
        for (command, limit) in [("set-column-width", 1000), ("set-window-height", 100)] {
            let accepts = |arg: &str| Operation::parse(command, Some(arg), None, None).is_some();
            for sign in ["", "+", "-"] {
                assert!(accepts(&format!("{sign}{limit}%")));
                assert!(!accepts(&format!("{sign}{}%", limit + 1)));
                assert!(accepts(&format!("{sign}100000")));
                assert!(!accepts(&format!("{sign}100001")));
                assert!(!accepts(&format!("{sign}0")));
            }
            assert!(!accepts("-2147483648"));
        }
    }

    #[test]
    fn workspace_wrap_cycles_existing_slots_without_creating_another() {
        let mut server = Server::new();
        let mut app = server.connect();
        app.editor(&mut server);
        let state = &mut server.nagi;
        state.scene.layout.empty_above_first = true;
        let focus = |state: &mut crate::Nagi, step| {
            let op = Operation::parse("focus-workspace", Some(step), None, Some(true)).unwrap();
            assert!(state.execute_operation(&op).applied());
        };
        let first = state.scene.layout.workspaces().next().unwrap().id;
        let last = state.scene.layout.workspaces().last().unwrap().id;
        assert_ne!(first, last);
        focus(state, "next");
        assert_eq!(state.scene.layout.active_workspace_id(), first);
        focus(state, "prev");
        assert_eq!(state.scene.layout.active_workspace_id(), last);
    }

    #[test]
    fn ordered_moves_do_not_nudge_a_float_or_reorder_tiles_behind_it() {
        let mut server = Server::new();
        let mut app = server.connect();
        for _ in 0..3 {
            app.editor(&mut server);
        }
        let state = &mut server.nagi;
        let run = |state: &mut crate::Nagi, name, arg| {
            state
                .execute_operation(&Operation::parse(name, Some(arg), None, None).unwrap())
                .applied()
        };
        assert!(!run(state, "move-floating", "left"));
        assert!(run(state, "set-floating", "on"));
        let floating = state.scene.layout.focused_window().unwrap();
        let tiled_before: Vec<_> = state.scene.layout.stack().ids().collect();
        let floating_before = state.scene.layout.geometry(floating).unwrap();
        assert!(!run(state, "move-window", "prev"));
        assert!(!run(state, "move-column", "prev"));
        assert!(
            state
                .scene
                .layout
                .stack()
                .ids()
                .eq(tiled_before.iter().copied())
        );
        assert_eq!(state.scene.layout.geometry(floating), Some(floating_before));
        assert!(run(state, "move-floating", "right") || run(state, "move-floating", "left"));
        let floating_after = state.scene.layout.geometry(floating).unwrap();
        assert_ne!(floating_after.loc.x, floating_before.loc.x);
        assert!(
            state
                .scene
                .layout
                .stack()
                .ids()
                .eq(tiled_before.iter().copied())
        );
    }

    #[test]
    fn rejected_move_preserves_active_window_drag() {
        let mut server = Server::new();
        let mut app = server.connect();
        app.editor(&mut server);
        let state = &mut server.nagi;
        let now = InputTime::now();
        let root = state.keyboard_root_surface().unwrap();
        let point = state
            .scene
            .surface_mapping(&root)
            .unwrap()
            .global((90., 32.).into());
        state.pointer_absolute(now, point);
        state.process_keyboard_event(Keycode::from(133u32), KeyState::Pressed, now);
        state.pointer_button(0x111, ButtonState::Pressed, now);
        assert!(state.resizing());

        for (command, arg) in [
            ("move-window", "prev"),
            ("move-column", "prev"),
            ("consume-or-expel", "prev"),
            ("move-floating", "left"),
            ("set-column-display", "normal"),
        ] {
            let action = Operation::parse(command, Some(arg), None, None).unwrap();
            assert!(!state.execute_operation(&action).applied());
            assert!(state.resizing(), "{command} cancelled the grab");
        }
        let width = state.scene.layout.active_width();
        state.pointer_absolute(now, (point.x + 20., point.y).into());
        assert_ne!(state.scene.layout.active_width(), width);
        let action = Operation::parse("set-column-display", Some("tabbed"), None, None).unwrap();
        assert!(state.execute_operation(&action).applied());
        assert!(!state.resizing());

        state.pointer_button(0x111, ButtonState::Released, now);
        state.process_keyboard_event(Keycode::from(133u32), KeyState::Released, now);
    }

    #[test]
    fn quit_requires_no_arguments() {
        assert_eq!(
            Operation::parse("quit", None, None, None),
            Some(Operation::Quit)
        );
        assert_eq!(Operation::parse("quit", Some("now"), None, None), None);
        assert_eq!(Operation::parse("quit", None, Some("now"), None), None);
    }
}
