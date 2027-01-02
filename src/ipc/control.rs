use super::wayland::Client;
use crate::{
    Result,
    layout::{
        ColumnDisplay, FocusDirection, Resize, ResizeChange, Selection, Step, WorkspaceTarget,
    },
    operation::{
        ColumnOperation, DesiredState, Destination, FocusTarget, Operation, OutputTarget, Transfer,
        WindowMode, WindowTarget,
    },
    protocol::nagi_shell::client::{
        nagi_control_v1::{
            self as control, Mode, NagiControlV1, Request, ResizeKind, State, Status,
        },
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
    let focus = |target, identifier| Request::Focus {
        serial,
        target: WEnum::Value(target),
        identifier,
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
    let wire_step = |step| {
        WEnum::Value(match step {
            Step::Prev => control::Step::Prev,
            Step::Next => control::Step::Next,
        })
    };
    let workspace = |target, transfer| {
        let transfer = WEnum::Value(transfer);
        Some(match target {
            WorkspaceTarget::Index(i) => Request::WorkspaceIndex {
                serial,
                index: u32::try_from(i.get()).ok()?,
                transfer,
            },
            WorkspaceTarget::Relative(step) => Request::WorkspaceRelative {
                serial,
                step: wire_step(step),
                transfer,
            },
        })
    };
    let output = |target: &OutputTarget, transfer| {
        use control::OutputDirection as D;
        let transfer = WEnum::Value(transfer);
        let direction = match target {
            OutputTarget::Connector(name) => {
                return Request::OutputNamed {
                    serial,
                    connector: name.to_string(),
                    transfer,
                };
            }
            OutputTarget::Next => D::Next,
            OutputTarget::Previous => D::Previous,
            OutputTarget::Direction(d) => match d {
                FocusDirection::Up => D::Up,
                FocusDirection::Down => D::Down,
                FocusDirection::Left => D::Left,
                FocusDirection::Right => D::Right,
            },
        };
        Request::OutputRelative {
            serial,
            direction: WEnum::Value(direction),
            transfer,
        }
    };
    Some(match action {
        Operation::Focus(FocusTarget::Member {
            selection,
            step,
            wrap,
        }) => focus(
            match (selection, step, wrap) {
                (Selection::Window, Step::Prev, false) => control::FocusTarget::WindowPrev,
                (Selection::Window, Step::Prev, true) => control::FocusTarget::WindowPrevWrap,
                (Selection::Window, Step::Next, false) => control::FocusTarget::WindowNext,
                (Selection::Window, Step::Next, true) => control::FocusTarget::WindowNextWrap,
                (Selection::Column, Step::Prev, false) => control::FocusTarget::ColumnPrev,
                (Selection::Column, Step::Prev, true) => control::FocusTarget::ColumnPrevWrap,
                (Selection::Column, Step::Next, false) => control::FocusTarget::ColumnNext,
                (Selection::Column, Step::Next, true) => control::FocusTarget::ColumnNextWrap,
            },
            None,
        ),
        Operation::Focus(FocusTarget::Window(id)) => {
            focus(control::FocusTarget::Toplevel, Some(id.to_string()))
        }
        Operation::Focus(FocusTarget::Last) => focus(control::FocusTarget::Last, None),
        Operation::Focus(FocusTarget::Urgent) => focus(control::FocusTarget::Urgent, None),
        Operation::Focus(FocusTarget::Layer) => focus(control::FocusTarget::Layer, None),
        Operation::Focus(FocusTarget::Floating) => focus(control::FocusTarget::Floating, None),
        Operation::Focus(FocusTarget::WorkspaceId(id)) => {
            focus(control::FocusTarget::Workspace, Some(id.0.to_string()))
        }
        Operation::Focus(FocusTarget::Workspace(target)) => {
            workspace(target, control::Transfer::Focus)?
        }
        Operation::Focus(FocusTarget::WorkspaceWrap(step)) => focus(
            match step {
                Step::Prev => control::FocusTarget::WorkspacePrevWrap,
                Step::Next => control::FocusTarget::WorkspaceNextWrap,
            },
            None,
        ),
        Operation::Focus(FocusTarget::Output(OutputTarget::Connector(name))) => {
            focus(control::FocusTarget::Output, Some(name.to_string()))
        }
        Operation::Focus(FocusTarget::Output(target)) => {
            output(&target, control::OutputTransfer::Focus)
        }
        Operation::Close(WindowTarget::Selected) => Request::Close {
            serial,
            identifier: None,
        },
        Operation::Close(WindowTarget::Id(id)) => Request::Close {
            serial,
            identifier: Some(id.to_string()),
        },
        Operation::Move(selection, step) => Request::MoveSelection {
            serial,
            selection: WEnum::Value(match selection {
                Selection::Window => control::Selection::Window,
                Selection::Column => control::Selection::Column,
            }),
            step: wire_step(step),
        },
        Operation::MoveFloating(direction) => Request::MoveFloating {
            serial,
            direction: WEnum::Value(match direction {
                FocusDirection::Up => Direction::Up,
                FocusDirection::Down => Direction::Down,
                FocusDirection::Left => Direction::Left,
                FocusDirection::Right => Direction::Right,
            }),
        },
        Operation::Column(ColumnOperation::ConsumeOrExpel(step)) => Request::ConsumeOrExpel {
            serial,
            step: wire_step(step),
        },
        Operation::CenterColumn => Request::CenterColumn { serial },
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
            let (axis, change) = match resize {
                Resize::FullWidth(state) => return Some(set_mode(Mode::FullWidth, state)),
                Resize::ColumnWidth(c) => (control::ResizeAxis::ColumnWidth, c),
                Resize::WindowHeight(c) => (control::ResizeAxis::WindowHeight, c),
            };
            let (kind, value) = match change {
                ResizeChange::Pixels(v) => (ResizeKind::Pixels, v),
                ResizeChange::Percent(v) => (ResizeKind::Percent, v),
                ResizeChange::PixelsDelta(v) => (ResizeKind::PixelsDelta, v),
                ResizeChange::PercentDelta(v) => (ResizeKind::PercentDelta, v),
                ResizeChange::Preset(next) => (ResizeKind::Preset, if next { 1 } else { -1 }),
                ResizeChange::Reset => (ResizeKind::Reset, 0),
            };
            Request::Resize {
                serial,
                axis: WEnum::Value(axis),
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
            Selection::Window => workspace(target, control::Transfer::Window)?,
            Selection::Column => workspace(target, control::Transfer::Column)?,
        },
        Operation::ReorderWorkspace(step) => Request::MoveWorkspace {
            serial,
            step: wire_step(step),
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

pub(super) fn send(action: Operation) -> Result<Status> {
    let request = request(action).ok_or_else(super::invalid)?;
    let (mut client, mut queue) = Client::connect(Capability::Control, None)?;
    let control = client.shell().control(&queue.handle(), ());
    // Never retry an unacknowledged action: it may already have taken effect.
    control.send_request(request)?;
    client.wait(&mut queue, |client| client.data.is_some())?;
    Ok(client.data.expect("received control result"))
}

impl Dispatch<NagiControlV1, ()> for Client<Option<Status>> {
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
        } else if let Some(status) = result(event) {
            match status {
                WEnum::Value(s) => client.data = Some(s),
                WEnum::Unknown(_) => client.error = Some("unknown control result status"),
            }
        }
    }
}
fn result(event: control::Event) -> Option<WEnum<Status>> {
    match event {
        control::Event::Result {
            serial: SERIAL,
            status,
        } => Some(status),
        _ => None,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{layout::WorkspaceId, window::WindowId};
    #[test]
    fn only_the_requested_serial_can_report_an_outcome() {
        let reply = |serial, status| result(control::Event::Result { serial, status });
        assert_eq!(reply(2, WEnum::Value(Status::Applied)), None);
        for s in [
            Status::Applied,
            Status::NotApplied,
            Status::Rejected,
            Status::NotFound,
        ] {
            assert_eq!(reply(SERIAL, WEnum::Value(s)), Some(WEnum::Value(s)));
        }
        assert_eq!(reply(SERIAL, WEnum::Unknown(99)), Some(WEnum::Unknown(99)));
    }
    #[test]
    fn symbolic_focus_targets_keep_their_cli_meaning() {
        use control::FocusTarget as Target;
        for (arg, wrap, expected) in [
            ("prev", None, Target::WindowPrev),
            ("next", None, Target::WindowNext),
            ("prev", Some(true), Target::WindowPrevWrap),
            ("next", Some(true), Target::WindowNextWrap),
            ("urgent", None, Target::Urgent),
            ("last", None, Target::Last),
        ] {
            assert!(matches!(
                super::super::parse_action("focus-window", Some(arg), None, wrap).and_then(request),
                Some(Request::Focus { target: WEnum::Value(target), identifier: None, .. }) if target == expected
            ));
        }
    }

    #[test]
    fn focus_and_close_share_the_semantic_wire_requests() {
        use control::FocusTarget as Target;
        let focus = |operation| request(operation).expect("focus request");
        assert!(matches!(
            focus(Operation::Focus(FocusTarget::Layer)),
            Request::Focus {
                target: WEnum::Value(Target::Layer),
                identifier: None,
                ..
            }
        ));
        assert!(matches!(
            focus(Operation::Focus(FocusTarget::Floating)),
            Request::Focus {
                target: WEnum::Value(Target::Floating),
                identifier: None,
                ..
            }
        ));
        assert!(matches!(
            focus(Operation::Focus(FocusTarget::Window(WindowId::from_raw(42)))),
            Request::Focus { target: WEnum::Value(Target::Toplevel), identifier: Some(id), .. } if id == "42"
        ));
        assert!(matches!(
            focus(Operation::Focus(FocusTarget::WorkspaceId(WorkspaceId(7)))),
            Request::Focus { target: WEnum::Value(Target::Workspace), identifier: Some(id), .. } if id == "7"
        ));
        assert!(matches!(
            focus(Operation::Close(WindowTarget::Selected)),
            Request::Close {
                identifier: None,
                ..
            }
        ));
    }

    #[test]
    fn named_output_focus_preserves_connector_identity() {
        let request = request(Operation::Focus(FocusTarget::Output(
            OutputTarget::connector("DP-1").unwrap(),
        )))
        .expect("output focus request");
        assert!(matches!(
            request,
            Request::Focus {
                target: WEnum::Value(control::FocusTarget::Output),
                identifier: Some(identifier),
                ..
            } if identifier == "DP-1"
        ));
    }

    #[test]
    fn session_ids_are_explicit_and_not_binding_arguments() {
        fn parse(name: &str, arg: &str) -> Option<Request<'static>> {
            super::super::parse_action(name, Some(arg), None, None).and_then(request)
        }
        assert!(matches!(
            parse("focus-workspace", "id:00017"),
            Some(Request::Focus { target: WEnum::Value(control::FocusTarget::Workspace), identifier: Some(identifier), .. }) if identifier == "17"
        ));
        assert!(matches!(
            parse("focus-window", "00042"),
            Some(Request::Focus { target: WEnum::Value(control::FocusTarget::Toplevel), identifier: Some(identifier), .. }) if identifier == "42"
        ));
        assert!(matches!(
            parse("close-window", "0042"),
            Some(Request::Close { identifier: Some(identifier), .. }) if identifier == "42"
        ));
        for id in ["", "0", "+1", "-1", "18446744073709551616"] {
            assert!(parse("focus-workspace", &format!("id:{id}")).is_none());
            assert!(parse("focus-window", id).is_none());
            assert!(parse("close-window", id).is_none());
        }
        assert!(Operation::parse("focus-workspace", Some("id:17"), None, None).is_none());
        assert!(Operation::parse("focus-window", Some("42"), None, None).is_none());
        assert!(Operation::parse("close-window", Some("42"), None, None).is_none());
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
        use control::Transfer;
        let mapped = |name, arg| request(Operation::parse(name, Some(arg), None, None).unwrap());
        assert!(matches!(
            mapped("focus-workspace", "next"),
            Some(Request::WorkspaceRelative {
                step: WEnum::Value(control::Step::Next),
                transfer: WEnum::Value(Transfer::Focus),
                ..
            })
        ));
        assert!(matches!(
            mapped("move-window-to-workspace", "prev"),
            Some(Request::WorkspaceRelative {
                step: WEnum::Value(control::Step::Prev),
                transfer: WEnum::Value(Transfer::Window),
                ..
            })
        ));
        assert!(matches!(
            mapped("move-column-to-workspace", "4294967295"),
            Some(Request::WorkspaceIndex {
                index: u32::MAX,
                transfer: WEnum::Value(Transfer::Column),
                ..
            })
        ));
        #[cfg(target_pointer_width = "64")]
        assert!(mapped("focus-workspace", "4294967296").is_none());
    }
    #[test]
    fn workspace_reordering_is_not_a_workspace_transfer() {
        assert!(matches!(
            request(Operation::parse("move-workspace", Some("next"), None, None).unwrap()),
            Some(Request::MoveWorkspace {
                step: WEnum::Value(control::Step::Next),
                ..
            })
        ));
        assert!(
            matches!(request(Operation::parse("move-workspace-to-output",Some("DP-2"),None,None).unwrap()),Some(Request::OutputNamed{transfer:WEnum::Value(control::OutputTransfer::Workspace),connector,..}) if connector=="DP-2")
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
            ("set-column-width", "800", ResizeKind::Pixels, 800),
            ("set-column-width", "+800", ResizeKind::PixelsDelta, 800),
            ("set-window-height", "-10%", ResizeKind::PercentDelta, -10),
            ("set-column-width", "previous", ResizeKind::Preset, -1),
            ("set-window-height", "reset", ResizeKind::Reset, 0),
        ] {
            assert!(matches!(
                request(Operation::parse(name, Some(arg), None, None).unwrap()),
                Some(Request::Resize { axis:WEnum::Value(axis),kind: WEnum::Value(kind), value, .. })
                    if kind == expected && value == amount && (axis==control::ResizeAxis::ColumnWidth)==(name=="set-column-width")
            ));
        }
    }
}
