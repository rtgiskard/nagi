use smithay::utils::SERIAL_COUNTER;

use crate::{
    layout::{ColumnDisplay, FocusDirection, Resize, Transfer, WorkspaceTarget},
    state::Nagi,
    window::{Mode, TagAction, WindowId},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WindowTarget {
    Id(WindowId),
    Urgent,
    Previous,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OutputTransfer {
    Focus,
    Window,
    Column,
    Workspace,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Action {
    Tag(TagAction),
    CloseFocused,
    Quit,
    Spawn(crate::input::Program),
    SetMode(Mode, Option<bool>),
    SetFloating(Option<bool>),
    SetOverview(Option<bool>),
    SetColumnDisplay(Option<ColumnDisplay>),
    SwitchLayer,
    CycleFloating,
    Focus {
        direction: FocusDirection,
        wrap: bool,
    },
    FocusWindow(WindowTarget),
    Move(FocusDirection),
    ConsumeOrExpel {
        right: bool,
    },
    Resize(Resize),
    CenterColumn,
    ExpandColumn,
    MoveWorkspace {
        down: bool,
    },
    Workspace {
        target: WorkspaceTarget,
        transfer: Transfer,
    },
    Output {
        target: String,
        transfer: OutputTransfer,
    },
}

impl Action {
    pub(crate) fn output(
        target: impl AsRef<str> + Into<String>,
        transfer: OutputTransfer,
    ) -> Option<Self> {
        let name = target.as_ref();
        if name.is_empty() || name.trim() != name || name.contains(char::is_control) {
            return None;
        }
        Some(Self::Output {
            target: target.into(),
            transfer,
        })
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
                "close-window" => Self::CloseFocused,
                "quit" => Self::Quit,
                "center-column" => Self::CenterColumn,
                "expand-column" => Self::ExpandColumn,
                _ => return None,
            });
        };
        let state = || match arg {
            "on" => Some(Some(true)),
            "off" => Some(Some(false)),
            "toggle" => Some(None),
            _ => None,
        };
        Some(match name {
            "set-column-display" => Self::SetColumnDisplay(match arg {
                "toggle" => None,
                _ => Some(arg.parse().ok()?),
            }),
            "set-floating" => Self::SetFloating(state()?),
            "set-overview" => Self::SetOverview(state()?),
            "set-fullscreen" => Self::SetMode(Mode::Fullscreen, state()?),
            "set-maximized" => Self::SetMode(Mode::Maximize, state()?),
            "set-column-full-width" => Self::Resize(Resize::FullWidth(state()?)),
            "focus-layer" if arg == "toggle" => Self::SwitchLayer,
            "focus-floating" if arg == "next" => Self::CycleFloating,
            "focus-output"
            | "move-window-to-output"
            | "move-column-to-output"
            | "move-workspace-to-output" => {
                let transfer = match name {
                    "focus-output" => OutputTransfer::Focus,
                    "move-window-to-output" => OutputTransfer::Window,
                    "move-column-to-output" => OutputTransfer::Column,
                    _ => OutputTransfer::Workspace,
                };
                return Self::output(arg, transfer);
            }
            "focus-workspace" | "move-window-to-workspace" | "move-column-to-workspace" => {
                let target = match arg {
                    "up" => WorkspaceTarget::Up,
                    "down" => WorkspaceTarget::Down,
                    _ if !arg.starts_with('+') => WorkspaceTarget::Index(arg.parse().ok()?),
                    _ => return None,
                };
                let transfer = match name {
                    "focus-workspace" => Transfer::Focus,
                    "move-window-to-workspace" => Transfer::Window,
                    _ => Transfer::Column,
                };
                Self::Workspace { target, transfer }
            }
            "focus-column" | "move-column" | "consume-or-expel" => {
                let direction = match arg {
                    "left" => Left,
                    "right" => Right,
                    _ => return None,
                };
                match name {
                    "focus-column" => Self::Focus {
                        direction,
                        wrap: false,
                    },
                    "move-column" => Self::Move(direction),
                    _ => Self::ConsumeOrExpel {
                        right: direction == Right,
                    },
                }
            }
            "focus-window" => match arg {
                "up" | "down" => Self::Focus {
                    direction: if arg == "up" { Up } else { Down },
                    wrap: wrap.unwrap_or(false),
                },
                "urgent" => Self::FocusWindow(WindowTarget::Urgent),
                "previous" => Self::FocusWindow(WindowTarget::Previous),
                _ if !arg.starts_with('+') => {
                    let id = arg.parse().ok().filter(|&id| id != 0)?;
                    Self::FocusWindow(WindowTarget::Id(WindowId::from_raw(id)))
                }
                _ => return None,
            },
            "move-workspace" => Self::MoveWorkspace {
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
            "set-column-width" => Self::Resize(size(arg, true)?),
            "set-window-height" => Self::Resize(size(arg, false)?),
            _ => return None,
        })
    }
}

fn size(arg: &str, width: bool) -> Option<Resize> {
    use Resize::*;
    match arg {
        "next" | "previous" => {
            return Some(if width {
                PresetWidth(arg == "next")
            } else {
                PresetHeight(arg == "next")
            });
        }
        "reset" => return Some(if width { ResetWidth } else { ResetHeight }),
        _ => {}
    }
    let percent = arg.strip_suffix('%');
    let n = percent.unwrap_or(arg).parse::<i32>().ok()?;
    let limit = if percent.is_none() {
        100_000
    } else if width {
        1000
    } else {
        100
    };
    if n == 0 || !(-limit..=limit).contains(&n) {
        return None;
    }
    let relative = arg.starts_with(['+', '-']);
    Some(match (width, percent.is_some(), relative) {
        (true, true, true) => WidthDelta(n),
        (false, true, true) => HeightDelta(n),
        (true, true, false) => WidthPercent(n),
        (false, true, false) => HeightPercent(n),
        (true, false, true) => WidthPixels(n),
        (false, false, true) => HeightPixels(n),
        (true, false, false) => SetWidth(n),
        (false, false, false) => SetHeight(n),
    })
}

impl Nagi {
    pub fn execute_action(&mut self, action: Action) -> bool {
        if self.stopping || self.session_lock_active() {
            return false;
        }
        // A layer holding keyboard focus is not permission to close or edit
        // the window still selected underneath it.
        if matches!(self.keyboard_root, Some(crate::scene::Target::Layer(_)))
            && !matches!(
                action,
                Action::Spawn(_)
                    | Action::Quit
                    | Action::Focus { .. }
                    | Action::FocusWindow(_)
                    | Action::SwitchLayer
                    | Action::CycleFloating
                    | Action::SetOverview(_)
                    | Action::Output {
                        transfer: OutputTransfer::Focus,
                        ..
                    }
                    | Action::Workspace {
                        transfer: Transfer::Focus,
                        ..
                    }
            )
        {
            return false;
        }
        // These operations can move an anchor without changing focus.
        if matches!(
            action,
            Action::Move(_)
                | Action::ConsumeOrExpel { .. }
                | Action::CenterColumn
                | Action::ExpandColumn
        ) {
            self.finish_window_drag();
        }
        let before = if self.scene.covering().is_some()
            || (self.scene.layout.floating_active()
                && matches!(
                    &action,
                    Action::SetColumnDisplay(_)
                        | Action::ConsumeOrExpel { .. }
                        | Action::ExpandColumn
                ))
            || matches!(
                &action,
                Action::SetFloating(enable)
                    if *enable == Some(self.scene.layout.floating_active())
                        || self.scene.layout.focused_window().is_none()
            ) {
            None
        } else {
            match action {
                Action::Move(_)
                | Action::ConsumeOrExpel { .. }
                | Action::Resize(_)
                | Action::SetFloating(_)
                | Action::SetColumnDisplay(_)
                | Action::ExpandColumn => self.scene.before_reflow(),
                _ => None,
            }
        };
        match action {
            Action::Tag(change) => return self.change_tags(change),
            Action::Spawn(program) => {
                let mut command = self.keybinds.command(program);
                if let Err(error) = self.launch_application(&mut command) {
                    eprintln!("nagi: launching {:?}: {error}", command.get_program());
                    return false;
                }
                return true;
            }
            Action::Quit => {
                self.request_exit();
                return true;
            }
            Action::SetMode(mode, enable) => {
                return self.scene.layout.focused_window().is_some_and(|id| {
                    enable != Some(self.scene.windows.mode_enabled(id, mode))
                        && self.set_mode(id, mode, enable)
                });
            }
            Action::SetOverview(enable) => return self.set_overview(enable),
            Action::CloseFocused => {
                let Some(id) = self.scene.layout.focused_window() else {
                    return false;
                };
                let Some(toplevel) = self.scene.windows.get(id).toplevel() else {
                    return false;
                };
                toplevel.send_close();
                return true;
            }
            Action::SwitchLayer => {
                return self.change_focus(
                    SERIAL_COUNTER.next_serial(),
                    crate::layout::LayoutState::switch_layer,
                );
            }
            Action::CycleFloating => {
                return self.change_focus(
                    SERIAL_COUNTER.next_serial(),
                    crate::layout::LayoutState::cycle_floating,
                );
            }
            Action::FocusWindow(target) => {
                let id = match target {
                    WindowTarget::Id(id) => Some(id),
                    WindowTarget::Urgent => self.scene.windows.oldest_urgent(),
                    WindowTarget::Previous => {
                        self.scene.windows.previous_window(self.focused_window())
                    }
                };
                return id.is_some_and(|id| self.focus_window_by_id(id));
            }
            Action::Focus { direction, wrap } => {
                return self.change_focus(SERIAL_COUNTER.next_serial(), |layout| {
                    layout.focus_direction(direction, wrap).is_some()
                });
            }
            Action::Move(_)
            | Action::Resize(_)
            | Action::SetFloating(_)
            | Action::SetColumnDisplay(_)
            | Action::ConsumeOrExpel { .. }
            | Action::CenterColumn
            | Action::ExpandColumn
                if self.scene.covering().is_some() =>
            {
                return false;
            }
            Action::SetFloating(enable) => {
                if enable == Some(self.scene.layout.floating_active()) {
                    return false;
                }
                let Some(id) = self.scene.layout.focused_window() else {
                    return false;
                };
                self.finish_window_drag();
                if let Some(column) = self.scene.layout.toggle_floating() {
                    self.resize_layout(Some(column));
                }
                self.resize_window(id);
                self.scene
                    .windows
                    .refresh_policy(id, self.scene.layout.is_floating(id));
                self.scene.workspace_changed();
            }
            Action::Move(direction) if self.scene.layout.floating_active() => {
                if !self.scene.layout.move_float(direction) {
                    return false;
                }
            }
            Action::Resize(change) if self.scene.layout.floating_active() => {
                if !self.scene.layout.resize_float(change) {
                    return false;
                }
                self.finish_window_drag();
                self.resize_window(self.scene.layout.focused_window().unwrap());
            }
            Action::SetColumnDisplay(_)
            | Action::ConsumeOrExpel { .. }
            | Action::CenterColumn
            | Action::ExpandColumn
                if self.scene.layout.floating_active() =>
            {
                return false;
            }
            Action::SetColumnDisplay(display) => {
                if !self.scene.layout.set_column_display(display) {
                    return false;
                }
                self.finish_window_drag();
                self.resize_layout(Some(self.scene.layout.active_column()));
            }
            Action::Move(direction) => {
                if !self.scene.layout.move_focused(direction) {
                    return false;
                }
                if matches!(direction, FocusDirection::Up | FocusDirection::Down) {
                    self.resize_layout(Some(self.scene.layout.active_column()));
                }
            }
            Action::ConsumeOrExpel { right } => {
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
            Action::MoveWorkspace { down } => {
                if !self.scene.layout.move_workspace(down) {
                    return false;
                }
                self.desktop_changed();
                if self.scene.overview.visible() {
                    self.redraw_active_placement();
                }
                return true;
            }
            Action::Output { target, transfer } => {
                return self
                    .scene
                    .resolve_output(&target)
                    .is_some_and(|id| self.navigate_output(&id, transfer));
            }
            Action::Workspace { target, transfer } => {
                if self.scene.exclusive_layer().is_some() {
                    return false;
                }
                return self.navigate_workspace(SERIAL_COUNTER.next_serial(), transfer, |layout| {
                    layout.navigate_workspace(target, transfer)
                });
            }
            Action::CenterColumn => {
                let view = self.scene.layout.view_x();
                if !self.scene.layout.center_column() {
                    return false;
                }
                self.scene.scroll_from(view);
            }
            Action::ExpandColumn => {
                if !self.scene.layout.expand_column() {
                    return false;
                }
                self.resize_layout(Some(self.scene.layout.active_column()));
            }
            Action::Resize(change) => {
                let layout = &mut self.scene.layout;
                let old = layout.active_width();
                if !layout.resize_focused(change) {
                    return false;
                }
                let unchanged_width = !matches!(
                    change,
                    Resize::SetHeight(_)
                        | Resize::HeightPixels(_)
                        | Resize::HeightDelta(_)
                        | Resize::HeightPercent(_)
                        | Resize::PresetHeight(_)
                        | Resize::ResetHeight
                ) && old == layout.active_width();
                self.finish_window_drag();
                if unchanged_width {
                    return true;
                }
                self.resize_layout(Some(self.scene.layout.active_column()));
            }
        }
        self.scene.after_reflow(before);
        self.active_layout_changed();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::Action;

    #[test]
    fn quit_requires_no_arguments() {
        assert_eq!(Action::parse("quit", None, None, None), Some(Action::Quit));
        assert_eq!(Action::parse("quit", Some("now"), None, None), None);
        assert_eq!(Action::parse("quit", None, Some("now"), None), None);
    }
}
