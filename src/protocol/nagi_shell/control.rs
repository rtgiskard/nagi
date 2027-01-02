use super::nagi_control_v1::{self as control, NagiControlV1, Status};
use crate::{
    layout::{
        ColumnDisplay, FocusDirection, OutputItem, Resize, ResizeChange, Selection, WorkspaceId,
        WorkspaceTarget,
    },
    operation::{
        ColumnOperation, DesiredState, Destination, FocusTarget, Operation, Outcome, OutputTarget,
        Transfer, WindowMode, WindowTarget, parse_positive_id,
    },
    state::Nagi,
    window::{Mode, TagAction, WindowId},
};
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, WEnum};

fn control_id(identifier: &str) -> Option<u64> {
    if identifier.starts_with('0') {
        return None;
    }
    parse_positive_id(identifier)
}

fn control_window_id(identifier: &str) -> Option<WindowId> {
    control_id(identifier).map(WindowId::from_raw)
}

fn control_focus(
    target: WEnum<control::FocusTarget>,
    identifier: Option<String>,
) -> Option<Operation> {
    use control::FocusTarget::*;
    let target = target.into_result().ok()?;
    let identifier = identifier.as_deref();
    let operation = match target {
        Up | UpWrap if identifier.is_none() => FocusTarget::Direction {
            direction: FocusDirection::Up,
            wrap: matches!(target, UpWrap),
        },
        Down | DownWrap if identifier.is_none() => FocusTarget::Direction {
            direction: FocusDirection::Down,
            wrap: matches!(target, DownWrap),
        },
        Left if identifier.is_none() => FocusTarget::Direction {
            direction: FocusDirection::Left,
            wrap: false,
        },
        Right if identifier.is_none() => FocusTarget::Direction {
            direction: FocusDirection::Right,
            wrap: false,
        },
        Urgent if identifier.is_none() => FocusTarget::Urgent,
        Previous if identifier.is_none() => FocusTarget::Previous,
        Layer if identifier.is_none() => FocusTarget::Layer,
        Floating if identifier.is_none() => FocusTarget::Floating,
        Toplevel => FocusTarget::Window(control_window_id(identifier?)?),
        Workspace => FocusTarget::WorkspaceId(WorkspaceId(control_id(identifier?)?)),
        Output => FocusTarget::Output(OutputTarget::connector(identifier?)?),
        _ => return None,
    };
    Some(Operation::Focus(operation))
}

fn desired_state(state: control::State) -> DesiredState {
    match state {
        control::State::Off => DesiredState::Off,
        control::State::On => DesiredState::On,
        control::State::Toggle => DesiredState::Toggle,
    }
}

fn control_mode(mode: WEnum<control::Mode>, state: WEnum<control::State>) -> Option<Operation> {
    let state = desired_state(state.into_result().ok()?);
    let mode = match mode.into_result().ok()? {
        control::Mode::Fullscreen => WindowMode::Cover(Mode::Fullscreen),
        control::Mode::Maximized => WindowMode::Cover(Mode::Maximize),
        control::Mode::Floating => WindowMode::Floating,
        control::Mode::FullWidth => {
            return Some(Operation::Resize(Resize::FullWidth(state)));
        }
    };
    Some(Operation::SetWindowMode { mode, state })
}

fn control_tag(operation: WEnum<control::TagOperation>, name: Option<String>) -> Option<Operation> {
    use control::TagOperation::*;
    let operation = match operation.into_result().ok()? {
        Add => TagAction::Add(name?.parse().ok()?),
        Remove => TagAction::Remove(name?.parse().ok()?),
        Toggle => TagAction::Toggle(name?.parse().ok()?),
        Clear if name.is_none() => TagAction::Clear,
        Clear => return None,
    };
    Some(Operation::Tag(operation))
}

fn control_workspace(
    target: WorkspaceTarget,
    transfer: WEnum<control::Transfer>,
) -> Option<Operation> {
    let selection = match transfer.into_result().ok()? {
        control::Transfer::Focus => return Some(Operation::Focus(FocusTarget::Workspace(target))),
        control::Transfer::Window => Selection::Window,
        control::Transfer::Column => Selection::Column,
    };
    Some(Operation::Transfer(Transfer::Selection {
        selection,
        destination: Destination::Workspace(target),
    }))
}

fn control_resize(
    axis: WEnum<control::ResizeAxis>,
    kind: WEnum<control::ResizeKind>,
    value: i32,
) -> Option<Operation> {
    use control::ResizeKind::*;
    let change = match (kind.into_result().ok()?, value) {
        (Pixels, _) => ResizeChange::Pixels(value),
        (Percent, _) => ResizeChange::Percent(value),
        (PixelsDelta, _) => ResizeChange::PixelsDelta(value),
        (PercentDelta, _) => ResizeChange::PercentDelta(value),
        (Preset, -1 | 1) => ResizeChange::Preset(value == 1),
        (Reset, 0) => ResizeChange::Reset,
        _ => return None,
    };
    let resize = match axis.into_result().ok()? {
        control::ResizeAxis::ColumnWidth => Resize::ColumnWidth(change),
        control::ResizeAxis::WindowHeight => Resize::WindowHeight(change),
    };
    resize.valid().then_some(Operation::Resize(resize))
}

fn relative_output(direction: control::OutputDirection) -> OutputTarget {
    use control::OutputDirection::*;
    match direction {
        Next => OutputTarget::Next,
        Previous => OutputTarget::Previous,
        Left => OutputTarget::Direction(FocusDirection::Left),
        Right => OutputTarget::Direction(FocusDirection::Right),
        Up => OutputTarget::Direction(FocusDirection::Up),
        Down => OutputTarget::Direction(FocusDirection::Down),
    }
}

fn control_output(
    target: OutputTarget,
    transfer: WEnum<control::OutputTransfer>,
) -> Option<Operation> {
    let object = match transfer.into_result().ok()? {
        control::OutputTransfer::Focus => None,
        control::OutputTransfer::Window => Some(OutputItem::Selection(Selection::Window)),
        control::OutputTransfer::Column => Some(OutputItem::Selection(Selection::Column)),
        control::OutputTransfer::Workspace => Some(OutputItem::Workspace),
    };
    Some(Operation::output(target, object))
}

impl Nagi {
    pub(super) fn apply_control(&mut self, action: Operation) -> Status {
        let allowed_during_grab = match action {
            Operation::ReloadConfig => true,
            Operation::SetOverview(_) => !self.scene.overview.open(),
            _ => false,
        };
        if !allowed_during_grab
            && self
                .popup_grab
                .as_ref()
                .is_some_and(|grab| !grab.has_ended())
        {
            return Status::NotApplied;
        }
        match self.execute_operation(&action) {
            Outcome::Applied => Status::Applied,
            Outcome::NotFound => Status::NotFound,
            Outcome::Unchanged => Status::NotApplied,
            Outcome::Rejected => Status::Rejected,
        }
    }
}

impl Dispatch<NagiControlV1, ()> for Nagi {
    fn request(
        state: &mut Self,
        _: &Client,
        control: &NagiControlV1,
        request: control::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        use control::{Direction, Request};
        let (serial, action) = match request {
            Request::Focus {
                serial,
                target,
                identifier,
            } => (serial, control_focus(target, identifier)),
            Request::Close { serial, identifier } => (
                serial,
                identifier.map_or(
                    Some(Operation::Close(WindowTarget::Selected)),
                    |identifier| {
                        control_window_id(&identifier)
                            .map(|id| Operation::Close(WindowTarget::Id(id)))
                    },
                ),
            ),
            Request::MoveSelection { serial, direction } => (
                serial,
                direction.into_result().ok().map(|direction| {
                    Operation::Move(match direction {
                        Direction::Up => FocusDirection::Up,
                        Direction::Down => FocusDirection::Down,
                        Direction::Left => FocusDirection::Left,
                        Direction::Right => FocusDirection::Right,
                    })
                }),
            ),
            Request::ConsumeOrExpel { serial, direction } => (
                serial,
                direction.into_result().ok().map(|d| {
                    Operation::Column(ColumnOperation::ConsumeOrExpel {
                        right: d == control::HorizontalDirection::Right,
                    })
                }),
            ),
            Request::CenterColumn { serial } => {
                (serial, Some(Operation::Column(ColumnOperation::Center)))
            }
            Request::ExpandColumn { serial } => {
                (serial, Some(Operation::Column(ColumnOperation::Expand)))
            }
            Request::SetColumnDisplay { serial, display } => (
                serial,
                display.into_result().ok().map(|display| {
                    Operation::Column(ColumnOperation::SetDisplay(match display {
                        control::ColumnDisplay::Normal => Some(ColumnDisplay::Normal),
                        control::ColumnDisplay::Tabbed => Some(ColumnDisplay::Tabbed),
                        control::ColumnDisplay::Toggle => None,
                    }))
                }),
            ),
            Request::SetMode {
                serial,
                mode,
                state,
            } => (serial, control_mode(mode, state)),
            Request::Resize {
                serial,
                axis,
                kind,
                value,
            } => (serial, control_resize(axis, kind, value)),
            Request::Tag {
                serial,
                operation,
                name,
            } => (serial, control_tag(operation, name)),
            Request::MoveWorkspace { serial, direction } => (
                serial,
                direction
                    .into_result()
                    .ok()
                    .map(|d| Operation::ReorderWorkspace {
                        down: d == control::VerticalDirection::Down,
                    }),
            ),
            Request::WorkspaceRelative {
                serial,
                direction,
                transfer,
            } => (
                serial,
                direction.into_result().ok().and_then(|d| {
                    control_workspace(
                        match d {
                            control::VerticalDirection::Up => WorkspaceTarget::Up,
                            control::VerticalDirection::Down => WorkspaceTarget::Down,
                        },
                        transfer,
                    )
                }),
            ),
            Request::WorkspaceIndex {
                serial,
                index,
                transfer,
            } => (
                serial,
                (index as usize)
                    .try_into()
                    .ok()
                    .and_then(|n| control_workspace(WorkspaceTarget::Index(n), transfer)),
            ),
            Request::OutputRelative {
                serial,
                direction,
                transfer,
            } => (
                serial,
                direction
                    .into_result()
                    .ok()
                    .and_then(|d| control_output(relative_output(d), transfer)),
            ),
            Request::OutputNamed {
                serial,
                connector,
                transfer,
            } => (
                serial,
                OutputTarget::connector(&connector).and_then(|t| control_output(t, transfer)),
            ),
            Request::SetOverview { serial, state } => (
                serial,
                state
                    .into_result()
                    .ok()
                    .map(|state| Operation::SetOverview(desired_state(state))),
            ),
            Request::Quit { serial } => (serial, Some(Operation::Quit)),
            Request::Reload { serial } => (serial, Some(Operation::ReloadConfig)),
            Request::Destroy => {
                for sub in &mut state.nagi_shell.subscriptions {
                    if sub.control.as_ref() == Some(control) {
                        sub.control = None;
                        break;
                    }
                }
                return;
            }
        };
        let status = action.map_or(Status::Rejected, |action| state.apply_control(action));
        control.result(serial, status);
    }
}
