use super::wayland::Client;
use crate::{
    Result,
    action::{Action, OutputTransfer, WindowTarget},
    layout::{ColumnDisplay, FocusDirection, Resize, Transfer, WorkspaceTarget},
    protocol::nagi_shell::client::{
        nagi_control_v1::{
            self as control, FocusTarget, Mode, NagiControlV1, Request, ResizeKind, State,
        },
        nagi_shell_v1::Capability,
    },
    window,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};

// Each invocation owns a fresh control object and sends exactly one request.
const SERIAL: u32 = 1;

pub(super) fn request(action: Action) -> Option<Request<'static>> {
    use control::{Direction, TagOperation};
    use window::TagAction;
    let serial = SERIAL;
    let focus = |target| Request::FocusWindow {
        serial,
        target: WEnum::Value(target),
    };
    let set_mode = |mode, enabled| Request::SetMode {
        serial,
        mode: WEnum::Value(mode),
        state: WEnum::Value(match enabled {
            Some(true) => State::On,
            Some(false) => State::Off,
            None => State::Toggle,
        }),
    };
    Some(match action {
        Action::CloseFocused => Request::CloseFocused { serial },
        Action::Quit => Request::Quit { serial },
        Action::FocusWindow(WindowTarget::Id(id)) => Request::ActivateToplevel {
            serial,
            identifier: id.to_string(),
        },
        Action::FocusWindow(WindowTarget::Previous) => focus(FocusTarget::Previous),
        Action::FocusWindow(WindowTarget::Urgent) => focus(FocusTarget::Urgent),
        Action::Focus { direction, wrap } => focus(match (direction, wrap) {
            (FocusDirection::Up, false) => FocusTarget::Up,
            (FocusDirection::Down, false) => FocusTarget::Down,
            (FocusDirection::Up, true) => FocusTarget::UpWrap,
            (FocusDirection::Down, true) => FocusTarget::DownWrap,
            (FocusDirection::Left, false) => FocusTarget::Left,
            (FocusDirection::Right, false) => FocusTarget::Right,
            _ => return None,
        }),
        Action::Workspace { target, transfer } => {
            let (target, index) = match target {
                WorkspaceTarget::Up => (control::WorkspaceTarget::Up, 0),
                WorkspaceTarget::Down => (control::WorkspaceTarget::Down, 0),
                WorkspaceTarget::Index(index) => {
                    if matches!(transfer, Transfer::Focus)
                        && let Ok(index) = index.get().try_into()
                    {
                        return Some(Request::ActivateWorkspace { serial, index });
                    }
                    (control::WorkspaceTarget::Index, index.get() as u64)
                }
            };
            Request::Workspace {
                serial,
                target: WEnum::Value(target),
                index_hi: (index >> 32) as u32,
                index_lo: index as u32,
                transfer: WEnum::Value(match transfer {
                    Transfer::Focus => control::Transfer::Focus,
                    Transfer::Window => control::Transfer::Window,
                    Transfer::Column => control::Transfer::Column,
                }),
            }
        }
        Action::Output { target, transfer } => Request::Output {
            serial,
            target,
            transfer: WEnum::Value(match transfer {
                OutputTransfer::Focus => control::OutputTransfer::Focus,
                OutputTransfer::Window => control::OutputTransfer::Window,
                OutputTransfer::Column => control::OutputTransfer::Column,
                OutputTransfer::Workspace => control::OutputTransfer::Workspace,
            }),
        },
        Action::Tag(change) => {
            let (operation, name) = match change {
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
        Action::SetColumnDisplay(display) => Request::SetColumnDisplay {
            serial,
            display: WEnum::Value(match display {
                Some(ColumnDisplay::Normal) => control::ColumnDisplay::Normal,
                Some(ColumnDisplay::Tabbed) => control::ColumnDisplay::Tabbed,
                None => control::ColumnDisplay::Toggle,
            }),
        },
        Action::SetOverview(state) => Request::SetOverview {
            serial,
            state: WEnum::Value(match state {
                Some(false) => control::State::Off,
                Some(true) => control::State::On,
                None => control::State::Toggle,
            }),
        },
        Action::SwitchLayer => Request::SwitchLayer { serial },
        Action::CycleFloating => Request::CycleFloating { serial },
        Action::CenterColumn => Request::CenterColumn { serial },
        Action::ExpandColumn => Request::ExpandColumn { serial },
        Action::Move(direction) => Request::MoveSelection {
            serial,
            direction: WEnum::Value(match direction {
                FocusDirection::Up => Direction::Up,
                FocusDirection::Down => Direction::Down,
                FocusDirection::Left => Direction::Left,
                FocusDirection::Right => Direction::Right,
            }),
        },
        Action::ConsumeOrExpel { right } => Request::ConsumeOrExpel {
            serial,
            direction: WEnum::Value(if right {
                Direction::Right
            } else {
                Direction::Left
            }),
        },
        Action::MoveWorkspace { down } => Request::MoveWorkspace {
            serial,
            direction: WEnum::Value(if down { Direction::Down } else { Direction::Up }),
        },
        Action::SetMode(window::Mode::Fullscreen, enabled) => set_mode(Mode::Fullscreen, enabled),
        Action::SetMode(window::Mode::Maximize, enabled) => set_mode(Mode::Maximized, enabled),
        Action::SetFloating(enabled) => set_mode(Mode::Floating, enabled),
        Action::Resize(change) => {
            let (kind, value) = match change {
                Resize::FullWidth(enabled) => return Some(set_mode(Mode::FullWidth, enabled)),
                Resize::SetWidth(n) => (ResizeKind::WidthPixels, n),
                Resize::SetHeight(n) => (ResizeKind::HeightPixels, n),
                Resize::WidthPercent(n) => (ResizeKind::WidthPercent, n),
                Resize::HeightPercent(n) => (ResizeKind::HeightPercent, n),
                Resize::WidthPixels(n) => (ResizeKind::WidthPixelsDelta, n),
                Resize::HeightPixels(n) => (ResizeKind::HeightPixelsDelta, n),
                Resize::WidthDelta(n) => (ResizeKind::WidthPercentDelta, n),
                Resize::HeightDelta(n) => (ResizeKind::HeightPercentDelta, n),
                Resize::PresetWidth(next) => (ResizeKind::WidthPreset, if next { 1 } else { -1 }),
                Resize::PresetHeight(next) => (ResizeKind::HeightPreset, if next { 1 } else { -1 }),
                Resize::ResetWidth => (ResizeKind::ResetWidth, 0),
                Resize::ResetHeight => (ResizeKind::ResetHeight, 0),
            };
            Request::Resize {
                serial,
                kind: WEnum::Value(kind),
                value,
            }
        }
        Action::Spawn(_) => return None,
    })
}

pub(super) fn send(request: Request<'_>) -> Result<bool> {
    let mut required = Capability::Control;
    if matches!(request, Request::SetOverview { .. }) {
        required |= Capability::Overview;
    }
    if matches!(request, Request::Output { .. }) {
        required |= Capability::Outputs;
    }
    let (mut client, mut queue) = Client::connect(required, None)?;
    let control = client.shell().control(&queue.handle(), ());
    if matches!(&request, Request::Quit { .. }) && control.version() < 3 {
        return Err("nagi_control_v1 quit requires protocol version 3".into());
    }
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
            request(Action::parse("focus-window", Some("up"), None, Some(true)).unwrap()),
            Some(Request::FocusWindow {
                target: WEnum::Value(FocusTarget::UpWrap),
                ..
            })
        ));
        assert!(matches!(
            request(Action::parse("focus-window", Some("00042"), None, None).unwrap()),
            Some(Request::ActivateToplevel { identifier, .. }) if identifier == "42"
        ));
    }

    #[test]
    fn quit_maps_to_the_version_three_control_request() {
        assert!(matches!(
            request(Action::Quit),
            Some(Request::Quit { serial: SERIAL })
        ));
    }

    #[test]
    fn workspace_requests_preserve_target_and_transfer() {
        use control::{Transfer, WorkspaceTarget};
        let mapped = |name, arg| request(Action::parse(name, Some(arg), None, None).unwrap());
        assert!(matches!(
            mapped("focus-workspace", "3"),
            Some(Request::ActivateWorkspace { index: 3, .. })
        ));
        for (command, arg, expected, number, kind) in [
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
    fn tag_requests_preserve_names_and_clear_without_a_name() {
        let mapped = |op, name| request(Action::parse("tag", Some(op), name, None).unwrap());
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
                request(Action::parse(name, Some(arg), None, None).unwrap()),
                Some(Request::Resize { kind: WEnum::Value(kind), value, .. })
                    if kind == expected && value == amount
            ));
        }
    }
}
