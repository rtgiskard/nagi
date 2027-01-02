use smithay::input::keyboard::{ModifiersState, keysyms};

use super::{Binding, BindingAction, Chord, Key, Keybinds};
use crate::{
    layout::{Selection, Step, WorkspaceTarget},
    operation::{DesiredState, FocusTarget, Operation, WindowMode, WindowTarget},
};
use std::time::Duration;

pub(super) fn resolve(keys: &Keybinds, mods: &ModifiersState, raw: u32) -> Option<Binding> {
    // Ignore Caps Lock and Num Lock, but never steal alternate-level input.
    if mods.iso_level3_shift || mods.iso_level5_shift {
        return None;
    }
    keys.lookup(mods, raw).flatten().cloned()
}

impl Keybinds {
    // Install defaults after decoding so overrides (including unbind)
    // take precedence and only live chords need a cooldown slot.
    pub(crate) fn with_defaults(mut self) -> Self {
        use keysyms::*;
        if self.skip_defaults {
            return self;
        }
        let logo = ModifiersState {
            logo: true,
            ..Default::default()
        };
        let alt = ModifiersState {
            alt: true,
            ..Default::default()
        };
        let column = |step| {
            Operation::Focus(FocusTarget::Member {
                selection: Selection::Column,
                step,
                wrap: false,
            })
        };
        let workspace =
            |step| Operation::Focus(FocusTarget::Workspace(WorkspaceTarget::Relative(step)));
        let next_row = Operation::Focus(FocusTarget::Member {
            selection: Selection::Window,
            step: Step::Next,
            wrap: true,
        });
        let floating = Operation::SetWindowMode {
            mode: WindowMode::Floating,
            state: DesiredState::Toggle,
        };
        let close = Operation::Close(WindowTarget::Selected);
        let layer = Operation::Focus(FocusTarget::Layer);
        let overview = Operation::SetOverview(DesiredState::Toggle);

        // Modifier, key, action, optional repeat interval in milliseconds.
        for (mods, key, action, interval) in [
            (logo, KEY_Left, column(Step::Prev), Some(80)),
            (logo, KEY_Right, column(Step::Next), Some(80)),
            (logo, KEY_Up, workspace(Step::Prev), Some(120)),
            (logo, KEY_Down, workspace(Step::Next), Some(120)),
            (alt, KEY_Tab, next_row, Some(100)),
            (logo, KEY_q, close, None),
            (logo, KEY_space, floating, None),
            (logo, KEY_Tab, layer, None),
            (logo, KEY_v, overview, None),
        ] {
            let chord = Chord::new(&mods, Key::Symbol(key));
            if !self.contains(chord) {
                self.insert(
                    chord,
                    Some(BindingAction::Operation(action)),
                    interval.is_some(),
                    Duration::from_millis(interval.unwrap_or_default()),
                );
            }
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keysyms::*;

    fn action(mods: &ModifiersState, raw: u32) -> Option<Operation> {
        resolve(&Keybinds::default().with_defaults(), mods, raw).map(|binding| {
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
        let focus = Some(Operation::Focus(FocusTarget::Member {
            selection: Selection::Column,
            step: Step::Prev,
            wrap: false,
        }));
        assert_eq!(action(&mods, KEY_Left), None);
        assert_eq!(action(&mods, KEY_Escape), None);
        mods.ctrl = true;
        assert_eq!(action(&mods, KEY_Left), None);
        assert_eq!(action(&mods, KEY_Escape), None);
        mods.logo = true;
        assert_eq!(action(&mods, KEY_Left), None);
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
        assert_eq!(action(&mods, KEY_Left), None);
        mods.iso_level3_shift = false;
        mods.iso_level5_shift = true;
        assert_eq!(action(&mods, KEY_q), None);
    }
}
