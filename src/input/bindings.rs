use smithay::input::keyboard::{ModifiersState, keysyms};

use super::{Binding, BindingAction, Chord, Key, Keybinds};
use crate::{
    layout::{FocusDirection, OutputItem, Resize, ResizeChange, Selection, WorkspaceTarget},
    operation::{
        ColumnOperation, DesiredState, Destination, FocusTarget, Operation, OutputTarget, Transfer,
        WindowMode, WindowTarget,
    },
};
use std::time::Duration;

pub(super) fn resolve(keys: &Keybinds, mods: &ModifiersState, raw: u32) -> Option<Binding> {
    // Ignore Caps Lock and Num Lock, but never steal alternate-level input.
    if mods.iso_level3_shift || mods.iso_level5_shift {
        return None;
    }
    if let Some(binding) = keys.lookup(mods, raw) {
        return binding.cloned();
    }
    builtin(mods, raw).map(Binding::once)
}

impl Keybinds {
    // Install stateful bindings after decoding so overrides (including unbind)
    // take precedence and only live chords need a cooldown slot.
    pub(crate) fn with_navigation(mut self) -> Self {
        let mut bind = |mods: ModifiersState, key, action, ms| {
            let chord = Chord::new(&mods, key);
            if !self.contains(chord) {
                self.insert(
                    chord,
                    Some(BindingAction::Operation(action)),
                    !chord.is_wheel(),
                    Duration::from_millis(ms),
                );
            }
        };
        let logo = ModifiersState {
            logo: true,
            ..Default::default()
        };
        let shift = ModifiersState {
            shift: true,
            ..logo
        };
        let ctrl = ModifiersState { ctrl: true, ..logo };
        for (down, horizontal, vertical, wheel, direction, target) in [
            (
                false,
                keysyms::KEY_Left,
                keysyms::KEY_Up,
                Key::WheelUp,
                FocusDirection::Left,
                WorkspaceTarget::Up,
            ),
            (
                true,
                keysyms::KEY_Right,
                keysyms::KEY_Down,
                Key::WheelDown,
                FocusDirection::Right,
                WorkspaceTarget::Down,
            ),
        ] {
            let column = Operation::Focus(FocusTarget::Direction {
                direction,
                wrap: false,
            });
            let workspace = Operation::Focus(FocusTarget::Workspace(target));
            bind(logo, wheel, column.clone(), 80);
            bind(ctrl, wheel, workspace.clone(), 80);
            bind(logo, Key::Symbol(horizontal), column, 80);
            bind(logo, Key::Symbol(vertical), workspace, 120);
            bind(
                shift,
                Key::Symbol(horizontal),
                Operation::Move(direction),
                100,
            );
            bind(
                shift,
                Key::Symbol(vertical),
                Operation::Transfer(Transfer::Selection {
                    destination: Destination::Workspace(target),
                    selection: Selection::Window,
                }),
                240,
            );
            bind(
                ctrl,
                Key::Symbol(horizontal),
                Operation::Column(ColumnOperation::ConsumeOrExpel { right: down }),
                100,
            );
            bind(
                ctrl,
                Key::Symbol(vertical),
                Operation::ReorderWorkspace { down },
                100,
            );
        }
        bind(
            ModifiersState {
                alt: true,
                ..Default::default()
            },
            Key::Symbol(keysyms::KEY_Tab),
            Operation::Focus(FocusTarget::Direction {
                direction: FocusDirection::Down,
                wrap: true,
            }),
            100,
        );
        let transparency = Chord::new(&logo, Key::Symbol(keysyms::KEY_h));
        if !self.contains(transparency) {
            self.insert(
                transparency,
                Operation::parse("tag", Some("toggle"), Some("transparent"), None)
                    .map(BindingAction::Operation),
                false,
                Duration::ZERO,
            );
        }
        self
    }
}

fn builtin(mods: &ModifiersState, raw: u32) -> Option<Operation> {
    if mods.logo && mods.alt && matches!(raw, keysyms::KEY_Page_Up | keysyms::KEY_Page_Down) {
        return Some(Operation::output(
            if raw == keysyms::KEY_Page_Down {
                OutputTarget::Next
            } else {
                OutputTarget::Previous
            },
            match (mods.ctrl, mods.shift) {
                (false, false) => None,
                (false, true) => Some(OutputItem::Selection(Selection::Window)),
                (true, false) => Some(OutputItem::Selection(Selection::Column)),
                (true, true) => Some(OutputItem::Workspace),
            },
        ));
    }
    if !mods.logo || mods.alt {
        return None;
    }
    use crate::window::Mode;
    use ResizeChange::{PercentDelta, Preset, Reset};
    let width = |change| Operation::Resize(Resize::ColumnWidth(change));
    let height = |change| Operation::Resize(Resize::WindowHeight(change));
    let toggle = |mode| Operation::SetWindowMode {
        mode,
        state: DesiredState::Toggle,
    };
    Some(match (mods.ctrl, mods.shift, raw) {
        (false, false, keysyms::KEY_q) => Operation::Close(WindowTarget::Selected),
        (false, false, keysyms::KEY_u) => Operation::Focus(FocusTarget::Urgent),
        (ctrl, shift, keysyms::KEY_Page_Up | keysyms::KEY_Page_Down) if !ctrl || !shift => {
            let target = if raw == keysyms::KEY_Page_Down {
                WorkspaceTarget::Down
            } else {
                WorkspaceTarget::Up
            };
            if shift || ctrl {
                Operation::Transfer(Transfer::Selection {
                    destination: Destination::Workspace(target),
                    selection: if shift {
                        Selection::Window
                    } else {
                        Selection::Column
                    },
                })
            } else {
                Operation::Focus(FocusTarget::Workspace(target))
            }
        }
        (false, false, keysyms::KEY_bracketleft) => {
            Operation::Column(ColumnOperation::ConsumeOrExpel { right: false })
        }
        (false, false, keysyms::KEY_bracketright) => {
            Operation::Column(ColumnOperation::ConsumeOrExpel { right: true })
        }
        (false, shift, keysyms::KEY_r) => width(Preset(!shift)),
        (true, false, keysyms::KEY_r) => height(Reset),
        (true, true, keysyms::KEY_r) => height(Preset(true)),
        (false, shift, keysyms::KEY_minus | keysyms::KEY_equal) => {
            let change = PercentDelta(if raw == keysyms::KEY_minus { -10 } else { 10 });
            if shift { height(change) } else { width(change) }
        }
        (false, false, keysyms::KEY_f) => {
            Operation::Resize(Resize::FullWidth(DesiredState::Toggle))
        }
        (false, true, keysyms::KEY_f) => toggle(WindowMode::Cover(Mode::Fullscreen)),
        (false, false, keysyms::KEY_m) => toggle(WindowMode::Cover(Mode::Maximize)),
        (false, false, keysyms::KEY_v) => Operation::SetOverview(DesiredState::Toggle),
        (false, false, keysyms::KEY_space) => toggle(WindowMode::Floating),
        (false, false, keysyms::KEY_Tab) => Operation::Focus(FocusTarget::Layer),
        (false, false, keysyms::KEY_g) => Operation::Column(ColumnOperation::SetDisplay(None)),
        (false, false, keysyms::KEY_s) => width(Preset(true)),
        (false, true, keysyms::KEY_s) => height(Preset(true)),
        (false, false, keysyms::KEY_c) => Operation::Column(ColumnOperation::Center),
        (true, false, keysyms::KEY_f) => Operation::Column(ColumnOperation::Expand),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use keysyms::*;

    fn action(mods: &ModifiersState, raw: u32) -> Option<Operation> {
        resolve(&Keybinds::default().with_navigation(), mods, raw).map(|binding| {
            match binding.action {
                BindingAction::Operation(op) => op,
                BindingAction::Spawn(_) => panic!("unexpected spawn binding"),
            }
        })
    }

    #[test]
    fn locks_do_not_change_shortcuts_but_extra_modifiers_belong_to_clients() {
        let mut mods = ModifiersState {
            caps_lock: true,
            num_lock: true,
            ..Default::default()
        };
        let focus = Some(Operation::Focus(FocusTarget::Direction {
            direction: FocusDirection::Left,
            wrap: false,
        }));
        assert_eq!(action(&mods, KEY_Left), None);
        assert_eq!(action(&mods, KEY_Escape), None);
        mods.ctrl = true;
        assert_eq!(action(&mods, KEY_Left), None);
        assert_eq!(action(&mods, KEY_Escape), None);
        mods.logo = true;
        assert_eq!(
            action(&mods, KEY_Left),
            Some(Operation::Column(ColumnOperation::ConsumeOrExpel {
                right: false
            }))
        );
        mods.shift = true;
        assert_eq!(action(&mods, KEY_Left), None);
        mods.ctrl = false;
        mods.shift = false;
        assert_eq!(action(&mods, KEY_Left), focus);
        assert_eq!(action(&mods, KEY_Escape), None);
        mods.alt = true;
        assert_eq!(action(&mods, KEY_Left), None);
        mods.alt = false;
        mods.iso_level3_shift = true;
        assert_eq!(action(&mods, KEY_bracketleft), None);
        mods.iso_level3_shift = false;
        mods.iso_level5_shift = true;
        assert_eq!(action(&mods, KEY_f), None);
    }

    #[test]
    fn shifted_resize_bindings_use_unshifted_keysyms() {
        let mut mods = ModifiersState {
            logo: true,
            caps_lock: true,
            ..Default::default()
        };

        assert_eq!(
            action(&mods, KEY_r),
            Some(Operation::Resize(Resize::ColumnWidth(
                ResizeChange::Preset(true)
            )))
        );
        assert_eq!(
            action(&mods, KEY_equal),
            Some(Operation::Resize(Resize::ColumnWidth(
                ResizeChange::PercentDelta(10)
            )))
        );
        mods.shift = true;
        assert_eq!(
            action(&mods, KEY_r),
            Some(Operation::Resize(Resize::ColumnWidth(
                ResizeChange::Preset(false)
            )))
        );
        assert_eq!(
            action(&mods, KEY_equal),
            Some(Operation::Resize(Resize::WindowHeight(
                ResizeChange::PercentDelta(10)
            )))
        );
        assert_eq!(action(&mods, KEY_bracketright), None);
        mods.ctrl = true;
        assert_eq!(
            action(&mods, KEY_r),
            Some(Operation::Resize(Resize::WindowHeight(
                ResizeChange::Preset(true)
            )))
        );
        assert_eq!(action(&mods, KEY_equal), None);
        mods.shift = false;
        assert_eq!(
            action(&mods, KEY_r),
            Some(Operation::Resize(Resize::WindowHeight(ResizeChange::Reset)))
        );
    }
}
