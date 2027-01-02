use smithay::utils::SERIAL_COUNTER;

use crate::{
    layout::{
        ColumnDisplay, FocusDirection, OutputItem, Resize, ResizeChange, Selection, WorkspaceId,
        WorkspaceTarget,
    },
    state::Nagi,
    window::{Mode, TagAction, WindowId},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum FocusTarget {
    Direction {
        direction: FocusDirection,
        wrap: bool,
    },
    Window(WindowId),
    Previous,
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
    ConsumeOrExpel { right: bool },
    Center,
    Expand,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Operation {
    Focus(FocusTarget),
    Move(FocusDirection),
    Transfer(Transfer),
    ReorderWorkspace {
        down: bool,
    },
    SetWindowMode {
        mode: WindowMode,
        state: DesiredState,
    },
    Resize(Resize),
    Column(ColumnOperation),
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
        if wrap.is_some() && !matches!((name, arg), ("focus-window", Some("up" | "down"))) {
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
                "center-column" => Self::Column(ColumnOperation::Center),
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
                let target = match arg {
                    "up" => WorkspaceTarget::Up,
                    "down" => WorkspaceTarget::Down,
                    _ if !arg.starts_with('+') => WorkspaceTarget::Index(arg.parse().ok()?),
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
            "focus-column" | "move-column" | "consume-or-expel" => {
                let direction = match arg {
                    "left" => Left,
                    "right" => Right,
                    _ => return None,
                };
                match name {
                    "focus-column" => Self::Focus(FocusTarget::Direction {
                        direction,
                        wrap: false,
                    }),
                    "move-column" => Self::Move(direction),
                    _ => Self::Column(ColumnOperation::ConsumeOrExpel {
                        right: direction == Right,
                    }),
                }
            }
            "focus-window" => match arg {
                "up" | "down" => Self::Focus(FocusTarget::Direction {
                    direction: if arg == "up" { Up } else { Down },
                    wrap: wrap.unwrap_or(false),
                }),
                "urgent" => Self::Focus(FocusTarget::Urgent),
                "previous" => Self::Focus(FocusTarget::Previous),
                _ => {
                    let id = parse_positive_id(arg)?;
                    Self::Focus(FocusTarget::Window(WindowId::from_raw(id)))
                }
            },
            "move-workspace" => Self::ReorderWorkspace {
                down: match arg {
                    "up" => false,
                    "down" => true,
                    _ => return None,
                },
            },
            "move-window" => Self::Move(match arg {
                "up" => Up,
                "down" => Down,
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
        if self.scene.covering().is_some()
            || (matches!(change, Resize::FullWidth(_)) && self.scene.layout.floating_active())
        {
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
        if matches!(target, WorkspaceTarget::Index(index) if index.get() == self.scene.layout.active_workspace_view().index)
        {
            return Outcome::Unchanged;
        }
        if self.scene.exclusive_layer().is_none()
            && self.navigate_workspace(SERIAL_COUNTER.next_serial(), selection, |layout| {
                layout.navigate_workspace(target, selection)
            })
        {
            return Outcome::Applied;
        }
        self.workspace_failure(target)
    }

    // An index just past the last occupied slot may create a new workspace.
    fn workspace_failure(&self, target: WorkspaceTarget) -> Outcome {
        if let WorkspaceTarget::Index(index) = target
            && !self
                .scene
                .layout
                .workspaces()
                .any(|ws| ws.index == index.get())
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
            Focus::Previous => self
                .scene
                .windows
                .previous_window(self.focused_window())
                .is_some_and(|id| self.focus_window_by_id(id)),
            Focus::Direction { direction, wrap } => self
                .change_focus(SERIAL_COUNTER.next_serial(), |layout| {
                    layout.focus_direction(direction, wrap).is_some()
                }),
            Focus::Output(ref output) => return self.operate_output(output, None),
            Focus::WorkspaceId(id) => return self.activate_workspace(id),
            Focus::Workspace(target) => return self.operate_workspace(target, None),
        })
    }

    fn edit_column(&mut self, column: ColumnOperation) -> bool {
        use ColumnOperation as Column;
        match column {
            Column::SetDisplay(display) => {
                if !self.scene.layout.set_column_display(display) {
                    return false;
                }
                self.cancel_window_drag();
                self.resize_layout(Some(self.scene.layout.active_column()));
            }
            Column::ConsumeOrExpel { right } => {
                let layout = &mut self.scene.layout;
                let split = layout.active_rows() > 1;
                if !layout.consume_or_expel(right) {
                    return false;
                }
                let current = layout.active_column();
                self.resize_layout(Some(current));
                if split {
                    self.resize_layout(Some(if right { current - 1 } else { current + 1 }));
                }
            }
            Column::Center => {
                let view = self.scene.layout.view_x();
                if !self.scene.layout.center_column() {
                    return false;
                }
                self.scene.scroll_from(view);
            }
            Column::Expand => {
                if !self.scene.layout.expand_column() {
                    return false;
                }
                self.resize_layout(Some(self.scene.layout.active_column()));
            }
        }
        true
    }

    pub(crate) fn execute_operation(&mut self, action: &Operation) -> Outcome {
        use ColumnOperation as Column;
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
            Operation::Move(direction) => {
                self.cancel_window_drag();
                if self.scene.covering().is_some() {
                    return Unchanged;
                }
                let before = self.scene.before_reflow();
                if self.scene.layout.floating_active() {
                    if !self.scene.layout.move_float(direction) {
                        self.scene.cancel_reflow(before);
                        return Unchanged;
                    }
                } else {
                    if !self.scene.layout.move_focused(direction) {
                        self.scene.cancel_reflow(before);
                        return Unchanged;
                    }
                    if matches!(direction, FocusDirection::Up | FocusDirection::Down) {
                        self.resize_layout(Some(self.scene.layout.active_column()));
                    }
                }
                before
            }
            Operation::Column(column) => {
                if !matches!(column, Column::SetDisplay(_)) {
                    self.cancel_window_drag();
                }
                if self.scene.covering().is_some() || self.scene.layout.floating_active() {
                    return Unchanged;
                }
                let before = if matches!(column, Column::Center) {
                    None
                } else {
                    self.scene.before_reflow()
                };
                if !self.edit_column(column) {
                    self.scene.cancel_reflow(before);
                    return Unchanged;
                }
                before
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
            Operation::ReorderWorkspace { down } => {
                if !self.scene.layout.move_workspace(down) {
                    return Unchanged;
                }
                self.desktop_changed();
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
    fn quit_requires_no_arguments() {
        assert_eq!(
            Operation::parse("quit", None, None, None),
            Some(Operation::Quit)
        );
        assert_eq!(Operation::parse("quit", Some("now"), None, None), None);
        assert_eq!(Operation::parse("quit", None, Some("now"), None), None);
    }
}
