use super::wayland::Client;
use crate::{
    Result,
    layout::{ColumnDisplay, FocusDirection, Resize, ResizeChange, Selection, WorkspaceTarget},
    operation::{
        ColumnOperation, DesiredState, Destination, FocusTarget, Operation, OutputTarget, Transfer,
        WindowMode, WindowTarget,
    },
    protocol::nagi_shell::client::{
        nagi_control_v1::{self as control, Mode, NagiControlV1, Request, ResizeKind, State},
        nagi_shell_v1::Capability,
    },
    window::TagAction,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};

// Each invocation owns a fresh control object and sends exactly one request.
const SERIAL: u32 = 1;

fn request(action: Operation) -> Option<Request<'static>> {
    use control::{Direction, TagOperation};
    let serial = SERIAL;
    let focus = |target| Request::FocusWindow {
        serial,
        target: WEnum::Value(target),
    };
    let state = |enabled| {
        WEnum::Value(match enabled {
            DesiredState::On => State::On,
            DesiredState::Off => State::Off,
            DesiredState::Toggle => State::Toggle,
        })
    };
    let set_mode = |mode, enabled| Request::SetMode {
        serial,
        mode: WEnum::Value(mode),
        state: state(enabled),
    };
    let workspace = |target, transfer| {
        let (target, index) = match target {
            WorkspaceTarget::Up => (control::WorkspaceTarget::Up, 0),
            WorkspaceTarget::Down => (control::WorkspaceTarget::Down, 0),
            WorkspaceTarget::Index(index) => (control::WorkspaceTarget::Index, index.get() as u64),
        };
        Request::Workspace {
            serial,
            target: WEnum::Value(target),
            index_hi: (index >> 32) as u32,
            index_lo: index as u32,
            transfer: WEnum::Value(transfer),
        }
    };
    let output = |target: &OutputTarget, transfer| Request::Output {
        serial,
        target: target.as_str().to_owned(),
        transfer: WEnum::Value(transfer),
    };
    Some(match action {
        Operation::Focus(FocusTarget::Direction { direction, wrap }) => {
            focus(match (direction, wrap) {
                (FocusDirection::Up, false) => control::FocusTarget::Up,
                (FocusDirection::Down, false) => control::FocusTarget::Down,
                (FocusDirection::Up, true) => control::FocusTarget::UpWrap,
                (FocusDirection::Down, true) => control::FocusTarget::DownWrap,
                (FocusDirection::Left, false) => control::FocusTarget::Left,
                (FocusDirection::Right, false) => control::FocusTarget::Right,
                _ => return None,
            })
        }
        Operation::Focus(FocusTarget::Window(id)) => Request::ActivateToplevel {
            serial,
            identifier: id.to_string(),
        },
        Operation::Focus(FocusTarget::Previous) => focus(control::FocusTarget::Previous),
        Operation::Focus(FocusTarget::Urgent) => focus(control::FocusTarget::Urgent),
        Operation::Focus(FocusTarget::Layer) => Request::SwitchLayer { serial },
        Operation::Focus(FocusTarget::Floating) => Request::CycleFloating { serial },
        Operation::Focus(FocusTarget::Workspace(target)) => {
            workspace(target, control::Transfer::Focus)
        }
        Operation::Focus(FocusTarget::Output(target)) => {
            output(&target, control::OutputTransfer::Focus)
        }
        Operation::Close(WindowTarget::Focused) => Request::CloseFocused { serial },
        Operation::Close(WindowTarget::Id(id)) => Request::CloseToplevel {
            serial,
            identifier: id.to_string(),
        },
        Operation::Move(direction) => Request::MoveSelection {
            serial,
            direction: WEnum::Value(match direction {
                FocusDirection::Up => Direction::Up,
                FocusDirection::Down => Direction::Down,
                FocusDirection::Left => Direction::Left,
                FocusDirection::Right => Direction::Right,
            }),
        },
        Operation::Column(ColumnOperation::ConsumeOrExpel { right }) => Request::ConsumeOrExpel {
            serial,
            direction: WEnum::Value(if right {
                Direction::Right
            } else {
                Direction::Left
            }),
        },
        Operation::Column(ColumnOperation::Center) => Request::CenterColumn { serial },
        Operation::Column(ColumnOperation::Expand) => Request::ExpandColumn { serial },
        Operation::Column(ColumnOperation::SetDisplay(display)) => Request::SetColumnDisplay {
            serial,
            display: WEnum::Value(match display {
                Some(ColumnDisplay::Normal) => control::ColumnDisplay::Normal,
                Some(ColumnDisplay::Tabbed) => control::ColumnDisplay::Tabbed,
                None => control::ColumnDisplay::Toggle,
            }),
        },
        Operation::SetWindowMode { mode, state } => set_mode(
            match mode {
                WindowMode::Cover(crate::window::Mode::Fullscreen) => Mode::Fullscreen,
                WindowMode::Cover(crate::window::Mode::Maximize) => Mode::Maximized,
                WindowMode::Floating => Mode::Floating,
            },
            state,
        ),

        Operation::Resize(resize) => {
            let (kind, value) = match resize {
                Resize::FullWidth(state) => return Some(set_mode(Mode::FullWidth, state)),
                Resize::ColumnWidth(ResizeChange::Pixels(n)) => (ResizeKind::WidthPixels, n),
                Resize::WindowHeight(ResizeChange::Pixels(n)) => (ResizeKind::HeightPixels, n),
                Resize::ColumnWidth(ResizeChange::Percent(n)) => (ResizeKind::WidthPercent, n),
                Resize::WindowHeight(ResizeChange::Percent(n)) => (ResizeKind::HeightPercent, n),
                Resize::ColumnWidth(ResizeChange::PixelsDelta(n)) => {
                    (ResizeKind::WidthPixelsDelta, n)
                }
                Resize::WindowHeight(ResizeChange::PixelsDelta(n)) => {
                    (ResizeKind::HeightPixelsDelta, n)
                }
                Resize::ColumnWidth(ResizeChange::PercentDelta(n)) => {
                    (ResizeKind::WidthPercentDelta, n)
                }
                Resize::WindowHeight(ResizeChange::PercentDelta(n)) => {
                    (ResizeKind::HeightPercentDelta, n)
                }
                Resize::ColumnWidth(ResizeChange::Preset(next)) => {
                    (ResizeKind::WidthPreset, if next { 1 } else { -1 })
                }
                Resize::WindowHeight(ResizeChange::Preset(next)) => {
                    (ResizeKind::HeightPreset, if next { 1 } else { -1 })
                }
                Resize::ColumnWidth(ResizeChange::Reset) => (ResizeKind::ResetWidth, 0),
                Resize::WindowHeight(ResizeChange::Reset) => (ResizeKind::ResetHeight, 0),
            };
            Request::Resize {
                serial,
                kind: WEnum::Value(kind),
                value,
            }
        }
        Operation::Tag(operation) => {
            let (operation, name) = match operation {
                TagAction::Add(tag) => (TagOperation::Add, Some(tag.to_string())),
                TagAction::Remove(tag) => (TagOperation::Remove, Some(tag.to_string())),
                TagAction::Toggle(tag) => (TagOperation::Toggle, Some(tag.to_string())),
                TagAction::Clear => (TagOperation::Clear, None),
            };
            Request::Tag {
                serial,
                operation: WEnum::Value(operation),
                name,
            }
        }
        Operation::Transfer(Transfer::Selection {
            selection,
            destination: Destination::Workspace(target),
        }) => match selection {
            Selection::Window => workspace(target, control::Transfer::Window),
            Selection::Column => workspace(target, control::Transfer::Column),
        },
        Operation::ReorderWorkspace { down } => Request::MoveWorkspace {
            serial,
            direction: WEnum::Value(if down { Direction::Down } else { Direction::Up }),
        },
        Operation::Transfer(Transfer::Selection {
            selection,
            destination: Destination::Output(target),
        }) => output(
            &target,
            match selection {
                Selection::Window => control::OutputTransfer::Window,
                Selection::Column => control::OutputTransfer::Column,
            },
        ),
        Operation::Transfer(Transfer::Workspace { output: target }) => {
            output(&target, control::OutputTransfer::Workspace)
        }
        Operation::SetOverview(enabled) => Request::SetOverview {
            serial,
            state: state(enabled),
        },
        Operation::Quit => Request::Quit { serial },
        Operation::ReloadConfig => Request::Reload { serial },
    })
}

pub(super) fn send(action: Operation) -> Result<bool> {
    let request = request(action).ok_or("action is not supported by Wayland")?;
    let (mut client, mut queue) = Client::connect(Capability::Control, None)?;
    let control = client.shell().control(&queue.handle(), ());
    // Never retry an unacknowledged action: it may already have taken effect.
    control.send_request(request)?;
    client.wait(&mut queue, |client| client.data.is_some())?;
    Ok(client.data.expect("received control result"))
}

impl Dispatch<NagiControlV1, ()> for Client<Option<bool>> {
    fn event(
        client: &mut Self,
        _: &NagiControlV1,
        event: control::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, control::Event::Removed) {
            client.error = Some("nagi_control_v1 removed before reply");
        } else if let Some(applied) = result(event) {
            client.data = Some(applied);
        }
    }
}

fn result(event: control::Event) -> Option<bool> {
    match event {
        control::Event::Result {
            serial: SERIAL,
            status,
        } => Some(status == WEnum::Value(control::Status::Applied)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use control::Status;

    #[test]
    fn only_the_requested_serial_can_report_an_outcome() {
        let result_for = |serial, status| result(control::Event::Result { serial, status });
        assert_eq!(result_for(2, WEnum::Value(Status::Applied)), None);
        assert_eq!(
            result_for(SERIAL, WEnum::Value(Status::Applied)),
            Some(true)
        );
        for status in [Status::NotApplied, Status::Rejected, Status::NotFound] {
            assert_eq!(result_for(SERIAL, WEnum::Value(status)), Some(false));
        }
        assert_eq!(result_for(SERIAL, WEnum::Unknown(99)), Some(false));
    }

    #[test]
    fn focus_keeps_wrap_and_canonicalizes_window_ids() {
        assert!(matches!(
            request(Operation::parse("focus-window", Some("up"), None, Some(true)).unwrap()),
            Some(Request::FocusWindow {
                target: WEnum::Value(control::FocusTarget::UpWrap),
                ..
            })
        ));
        assert!(matches!(
            request(Operation::parse("focus-window", Some("00042"), None, None).unwrap()),
            Some(Request::ActivateToplevel { identifier, .. }) if identifier == "42"
        ));
    }

    #[test]
    fn quit_requests_a_correlated_result() {
        assert!(matches!(
            request(Operation::Quit),
            Some(Request::Quit { serial: SERIAL })
        ));
    }

    #[test]
    fn workspace_requests_preserve_target_and_transfer() {
        use control::{Transfer, WorkspaceTarget};
        let mapped = |name, arg| request(Operation::parse(name, Some(arg), None, None).unwrap());
        for (command, arg, expected, number, kind) in [
            (
                "focus-workspace",
                "3",
                WorkspaceTarget::Index,
                3,
                Transfer::Focus,
            ),
            (
                "focus-workspace",
                "down",
                WorkspaceTarget::Down,
                0,
                Transfer::Focus,
            ),
            (
                "move-window-to-workspace",
                "up",
                WorkspaceTarget::Up,
                0,
                Transfer::Window,
            ),
            (
                "move-column-to-workspace",
                "3",
                WorkspaceTarget::Index,
                3,
                Transfer::Column,
            ),
            #[cfg(target_pointer_width = "64")]
            (
                "focus-workspace",
                "4294967298",
                WorkspaceTarget::Index,
                4294967298,
                Transfer::Focus,
            ),
        ] {
            assert!(matches!(mapped(command, arg), Some(Request::Workspace {
                target: WEnum::Value(target), index_hi, index_lo, transfer: WEnum::Value(transfer), ..
            }) if target == expected && transfer == kind && (u64::from(index_hi) << 32 | u64::from(index_lo)) == number));
        }
    }

    #[test]
    fn workspace_reordering_is_not_a_workspace_transfer() {
        assert!(matches!(
            request(Operation::parse("move-workspace", Some("down"), None, None).unwrap()),
            Some(Request::MoveWorkspace {
                direction: WEnum::Value(control::Direction::Down),
                ..
            })
        ));
        assert!(
            matches!(request(Operation::parse("move-workspace-to-output",Some("DP-2"),None,None).unwrap()),Some(Request::Output{transfer:WEnum::Value(control::OutputTransfer::Workspace),target,..}) if target=="DP-2")
        );
    }

    #[test]
    fn tag_requests_preserve_names_and_clear_without_a_name() {
        let mapped = |op, name| request(Operation::parse("tag", Some(op), name, None).unwrap());
        assert!(
            matches!(mapped("toggle", Some("two words")), Some(Request::Tag {
            operation: WEnum::Value(control::TagOperation::Toggle), name: Some(name), ..
        }) if name == "two words")
        );
        assert!(matches!(
            mapped("clear", None),
            Some(Request::Tag {
                operation: WEnum::Value(control::TagOperation::Clear),
                name: None,
                ..
            })
        ));
    }

    #[test]
    fn full_width_and_floating_keep_explicit_state_separate_from_toggle() {
        for (name, mode) in [
            ("set-column-full-width", Mode::FullWidth),
            ("set-floating", Mode::Floating),
        ] {
            for (arg, expected) in [
                ("on", State::On),
                ("off", State::Off),
                ("toggle", State::Toggle),
            ] {
                assert!(
                    matches!(request(Operation::parse(name, Some(arg), None, None).unwrap()),
                    Some(Request::SetMode {mode: WEnum::Value(actual), state: WEnum::Value(state), ..}) if actual == mode && state == expected)
                );
            }
        }
    }

    #[test]
    fn resize_keeps_units_sign_and_preset_direction() {
        for (name, arg, expected, amount) in [
            ("set-column-width", "800", ResizeKind::WidthPixels, 800),
            (
                "set-column-width",
                "+800",
                ResizeKind::WidthPixelsDelta,
                800,
            ),
            (
                "set-window-height",
                "-10%",
                ResizeKind::HeightPercentDelta,
                -10,
            ),
            ("set-column-width", "previous", ResizeKind::WidthPreset, -1),
            ("set-window-height", "reset", ResizeKind::ResetHeight, 0),
        ] {
            assert!(matches!(
                request(Operation::parse(name, Some(arg), None, None).unwrap()),
                Some(Request::Resize { kind: WEnum::Value(kind), value, .. })
                    if kind == expected && value == amount
            ));
        }
    }
}
