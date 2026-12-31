use smithay::input::keyboard::{ModifiersState, keysyms};

use super::{Binding, Chord, Key, Keybinds};
use crate::{
    action::{Action, OutputTransfer, WindowTarget},
    layout::{FocusDirection, Resize, Transfer, WorkspaceTarget},
    window::Mode,
};
use std::time::Duration;

pub(super) fn resolve(keys: &Keybinds, mods: &ModifiersState, raw: u32) -> Option<Binding> {
    // Ignore Caps Lock and Num Lock, but never steal alternate-level input.
    if mods.iso_level3_shift || mods.iso_level5_shift {
        return None;
    }
    if let Some(binding) = keys.lookup(mods, raw) {
        return binding;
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
                    Some(action),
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
            let column = Action::Focus {
                direction,
                wrap: false,
            };
            let workspace = Action::Workspace {
                target,
                transfer: Transfer::Focus,
            };
            bind(logo, wheel, column.clone(), 80);
            bind(ctrl, wheel, workspace.clone(), 80);
            bind(logo, Key::Symbol(horizontal), column, 80);
            bind(logo, Key::Symbol(vertical), workspace, 120);
            bind(shift, Key::Symbol(horizontal), Action::Move(direction), 100);
            bind(
                shift,
                Key::Symbol(vertical),
                Action::Workspace {
                    target,
                    transfer: Transfer::Window,
                },
                240,
            );
            bind(
                ctrl,
                Key::Symbol(horizontal),
                Action::ConsumeOrExpel { right: down },
                100,
            );
            bind(
                ctrl,
                Key::Symbol(vertical),
                Action::MoveWorkspace { down },
                100,
            );
        }
        bind(
            ModifiersState {
                alt: true,
                ..Default::default()
            },
            Key::Symbol(keysyms::KEY_Tab),
            Action::Focus {
                direction: FocusDirection::Down,
                wrap: true,
            },
            100,
        );
        let transparency = Chord::new(&logo, Key::Symbol(keysyms::KEY_h));
        if !self.contains(transparency) {
            self.insert(
                transparency,
                Action::parse("tag", Some("toggle"), Some("transparent"), None),
                false,
                Duration::ZERO,
            );
        }
        self
    }
}

fn builtin(mods: &ModifiersState, raw: u32) -> Option<Action> {
    if mods.logo && mods.alt && matches!(raw, keysyms::KEY_Page_Up | keysyms::KEY_Page_Down) {
        return Some(Action::Output {
            target: if raw == keysyms::KEY_Page_Down {
                "next"
            } else {
                "previous"
            }
            .into(),
            transfer: match (mods.ctrl, mods.shift) {
                (false, false) => OutputTransfer::Focus,
                (false, true) => OutputTransfer::Window,
                (true, false) => OutputTransfer::Column,
                (true, true) => OutputTransfer::Workspace,
            },
        });
    }
    if !mods.logo || mods.alt {
        return None;
    }
    Some(match (mods.ctrl, mods.shift, raw) {
        (false, false, keysyms::KEY_q) => Action::CloseFocused,
        (false, false, keysyms::KEY_u) => Action::FocusWindow(WindowTarget::Urgent),
        (ctrl, shift, keysyms::KEY_Page_Up | keysyms::KEY_Page_Down) if !ctrl || !shift => {
            Action::Workspace {
                target: if raw == keysyms::KEY_Page_Down {
                    WorkspaceTarget::Down
                } else {
                    WorkspaceTarget::Up
                },
                transfer: if shift {
                    Transfer::Window
                } else if ctrl {
                    Transfer::Column
                } else {
                    Transfer::Focus
                },
            }
        }
        (false, false, keysyms::KEY_bracketleft) => Action::ConsumeOrExpel { right: false },
        (false, false, keysyms::KEY_bracketright) => Action::ConsumeOrExpel { right: true },
        (false, shift, keysyms::KEY_r) => Action::Resize(Resize::PresetWidth(!shift)),
        (true, false, keysyms::KEY_r) => Action::Resize(Resize::ResetHeight),
        (true, true, keysyms::KEY_r) => Action::Resize(Resize::PresetHeight(true)),
        (false, false, keysyms::KEY_minus) => Action::Resize(Resize::WidthDelta(-10)),
        (false, false, keysyms::KEY_equal) => Action::Resize(Resize::WidthDelta(10)),
        (false, true, keysyms::KEY_minus) => Action::Resize(Resize::HeightDelta(-10)),
        (false, true, keysyms::KEY_equal) => Action::Resize(Resize::HeightDelta(10)),
        (false, false, keysyms::KEY_f) => Action::Resize(Resize::FullWidth(None)),
        (false, true, keysyms::KEY_f) => Action::SetMode(Mode::Fullscreen, None),
        (false, false, keysyms::KEY_m) => Action::SetMode(Mode::Maximize, None),
        (false, false, keysyms::KEY_v) => Action::SetOverview(None),
        (false, false, keysyms::KEY_space) => Action::SetFloating(None),
        (false, false, keysyms::KEY_Tab) => Action::SwitchLayer,
        (false, false, keysyms::KEY_g) => Action::SetColumnDisplay(None),
        (false, false, keysyms::KEY_s) => Action::Resize(Resize::PresetWidth(true)),
        (false, true, keysyms::KEY_s) => Action::Resize(Resize::PresetHeight(true)),
        (false, false, keysyms::KEY_c) => Action::CenterColumn,
        (true, false, keysyms::KEY_f) => Action::ExpandColumn,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use keysyms::*;

    fn action(mods: &ModifiersState, raw: u32) -> Option<Action> {
        resolve(&Keybinds::default().with_navigation(), mods, raw).map(|binding| binding.action)
    }

    #[test]
    fn locks_do_not_change_shortcuts_but_extra_modifiers_belong_to_clients() {
        let mut mods = ModifiersState {
            caps_lock: true,
            num_lock: true,
            ..Default::default()
        };
        let focus = Some(Action::Focus {
            direction: FocusDirection::Left,
            wrap: false,
        });
        assert_eq!(action(&mods, KEY_Left), None);
        assert_eq!(action(&mods, KEY_Escape), None);
        mods.ctrl = true;
        assert_eq!(action(&mods, KEY_Left), None);
        assert_eq!(action(&mods, KEY_Escape), None);
        mods.logo = true;
        assert_eq!(
            action(&mods, KEY_Left),
            Some(Action::ConsumeOrExpel { right: false })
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
        let resize = |size| Some(Action::Resize(size));
        assert_eq!(action(&mods, KEY_r), resize(Resize::PresetWidth(true)));
        assert_eq!(action(&mods, KEY_equal), resize(Resize::WidthDelta(10)));
        mods.shift = true;
        assert_eq!(action(&mods, KEY_r), resize(Resize::PresetWidth(false)));
        assert_eq!(action(&mods, KEY_equal), resize(Resize::HeightDelta(10)));
        assert_eq!(action(&mods, KEY_bracketright), None);
        mods.ctrl = true;
        assert_eq!(action(&mods, KEY_r), resize(Resize::PresetHeight(true)));
        assert_eq!(action(&mods, KEY_equal), None);
        mods.shift = false;
        assert_eq!(action(&mods, KEY_r), resize(Resize::ResetHeight));
    }
}
