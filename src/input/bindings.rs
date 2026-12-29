use smithay::input::keyboard::{ModifiersState, keysyms};

use crate::{
    action::{Action, WindowTarget},
    config::keybinds::Binding,
    layout::{FocusDirection, Resize, Transfer, WorkspaceTarget},
    window::Mode,
};

pub(super) fn resolve(
    keys: &crate::config::keybinds::Keybinds,
    mods: &ModifiersState,
    raw: u32,
) -> Option<Binding> {
    // Ignore Caps Lock and Num Lock, but never steal alternate-level input.
    if mods.iso_level3_shift || mods.iso_level5_shift {
        return None;
    }
    if let Some(binding) = keys.lookup(mods, raw) {
        return binding;
    }
    builtin(mods, raw).map(Binding::once)
}

fn builtin(mods: &ModifiersState, raw: u32) -> Option<Action> {
    if !mods.logo || mods.alt {
        return None;
    }
    let direction = match raw {
        keysyms::KEY_Left => Some(FocusDirection::Left),
        keysyms::KEY_Right => Some(FocusDirection::Right),
        keysyms::KEY_Up => Some(FocusDirection::Up),
        keysyms::KEY_Down => Some(FocusDirection::Down),
        _ => None,
    };
    if let Some(direction) = direction {
        return match (mods.ctrl, mods.shift) {
            (false, false) => Some(Action::Focus {
                direction,
                wrap: false,
            }),
            (true, false) => Some(Action::Move(direction)),
            _ => None,
        };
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
        (false, false, keysyms::KEY_v) => Action::SetFloating(None),
        (false, false, keysyms::KEY_space) => Action::SwitchLayer,
        (false, false, keysyms::KEY_Tab) => Action::CycleFloating,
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
        resolve(&Default::default(), mods, raw).map(|binding| binding.action)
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
            Some(Action::Move(FocusDirection::Left))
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
