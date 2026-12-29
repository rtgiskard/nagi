use std::collections::BTreeMap;

use smithay::input::keyboard::{ModifiersState, xkb};

use super::decode::{Decoder, Group, Setting, error, string};
use crate::action::Action;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Chord {
    key: u32,
    logo: bool,
    alt: bool,
    ctrl: bool,
    shift: bool,
}

impl Chord {
    fn parse(name: &str) -> Result<Self, &'static str> {
        let mut parts = name.split('+');
        let symbol = parts.next_back().unwrap();
        let (mut logo, mut alt, mut ctrl, mut shift) = (false, false, false, false);
        for modifier in parts {
            let flag = match modifier {
                "Super" | "Mod" => &mut logo,
                "Alt" => &mut alt,
                "Ctrl" => &mut ctrl,
                "Shift" => &mut shift,
                _ => return Err("expected Mod, Super, Alt, Ctrl or Shift before the key name"),
            };
            if std::mem::replace(flag, true) {
                return Err("duplicate shortcut modifier");
            }
        }
        if symbol.is_empty() || symbol.contains('\0') {
            return Err("expected an XKB key name");
        }
        let key = xkb::keysym_from_name(symbol, xkb::KEYSYM_CASE_INSENSITIVE).raw();
        if key == 0 {
            return Err("unknown XKB key name");
        }
        Ok(Self {
            key,
            logo,
            alt,
            ctrl,
            shift,
        })
    }
}

// Commands can only originate in the local configuration, not IPC messages.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Program(usize);

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Keybinds {
    overrides: BTreeMap<Chord, Option<Action>>,
    programs: Vec<Vec<String>>,
}

impl Keybinds {
    pub(crate) fn lookup(&self, mods: &ModifiersState, key: u32) -> Option<&Option<Action>> {
        self.overrides.get(&Chord {
            key,
            logo: mods.logo,
            alt: mods.alt,
            ctrl: mods.ctrl,
            shift: mods.shift,
        })
    }

    pub(crate) fn command(&self, program: Program) -> std::process::Command {
        crate::session::configured_command(&self.programs[program.0])
    }
}

fn argument(entry: &kdl::KdlEntry) -> miette::Result<&str> {
    if let kdl::KdlValue::Integer(_) = entry.value()
        && let Some(format) = entry.format()
    {
        let digits = format.value_repr.as_str();
        if digits.starts_with(['+', '-']) {
            return Err(error(
                entry.span(),
                "quote signed pixel changes, e.g. \"+64\"",
            ));
        }
        return Ok(digits);
    }
    string(entry)
}

impl Group for Keybinds {
    fn set(&mut self, _: &mut Decoder, setting: Setting<'_>) -> miette::Result<()> {
        let chord =
            Chord::parse(setting.name()).map_err(|message| error(setting.span(), message))?;
        if self.overrides.contains_key(&chord) {
            return Err(error(setting.span(), "duplicate shortcut"));
        }
        let (name, entries) = setting.binding()?;
        let count = entries
            .iter()
            .take_while(|entry| entry.name().is_none())
            .count();
        let (args, options) = entries.split_at(count);
        let wrap = match options {
            [] => None,
            [entry] if entry.name().is_some_and(|key| key.value() == "wrap") => Some(
                entry
                    .value()
                    .as_bool()
                    .ok_or_else(|| error(entry.span(), "expected #true or #false"))?,
            ),
            [entry, ..] => {
                return Err(error(entry.span(), "unexpected or duplicate action option"));
            }
        };
        let action = match (name, args) {
            ("spawn", args) if wrap.is_none() => {
                let args = setting.command(args.iter().map(string))?;
                let index = Program(self.programs.len());
                self.programs.push(args);
                Some(Action::Spawn(index))
            }
            ("unbind", []) if wrap.is_none() => None,
            (_, [_, extra, ..]) => return Err(error(extra.span(), "unexpected action argument")),
            _ => {
                let arg = args.first().map(argument).transpose()?;
                Some(Action::parse(name, arg, wrap).ok_or_else(|| {
                    error(
                        args.first().map_or(setting.span(), kdl::KdlEntry::span),
                        format!("unknown action or invalid argument for `{name}`"),
                    )
                })?)
            }
        };
        self.overrides.insert(chord, action);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, layout::Resize};
    use smithay::input::keyboard::keysyms::*;

    #[test]
    fn resolves_raw_symbols_and_preserves_literal_command_arguments() {
        let keys = Config::parse(
            r#"keybinds {
            Super+Shift+H set-column-width "+15%"
            Super+w set-column-width 640
            Super+Return spawn "foot" "--title" "Hello $USER"
            Super+f unbind
        }"#
            .into(),
        )
        .unwrap()
        .keybinds;
        let mut mods = ModifiersState {
            logo: true,
            shift: true,
            ..Default::default()
        };
        assert_eq!(
            keys.lookup(&mods, KEY_h),
            Some(&Some(Action::Resize(Resize::WidthDelta(15))))
        );
        mods.shift = false;
        assert_eq!(keys.lookup(&mods, KEY_f), Some(&None));
        assert_eq!(
            keys.lookup(&mods, KEY_w),
            Some(&Some(Action::Resize(Resize::SetWidth(640))))
        );
        let Some(Some(Action::Spawn(index))) = keys.lookup(&mods, KEY_Return) else {
            panic!()
        };
        let cmd = keys.command(*index);
        assert_eq!(cmd.get_program(), "foot");
        assert!(cmd.get_args().eq(["--title", "Hello $USER"]));
    }

    #[test]
    fn rejects_ambiguous_chords_and_bad_commands_before_startup() {
        for setting in [
            "Mod+h close-window; Super+h unbind",
            "Alt+Tab focus-window down wrap=1",
            "Alt+Tab focus-window down wrap=#true wrap=#false",
            "Alt+Tab focus-window urgent wrap=#true",
            "Alt+Tab spawn foo wrap=#true",
            "Alt+Tab focus-column right wrap=#false",
            "Super+Shift+Shift+h close-window",
            "Super+NO_SUCH_KEY close-window",
            "Super+h spawn",
            "Super+h spawn \"\"",
            "Super+h spawn foo arg=bar",
            "Super+h unbind foo",
            "Super+h \"set-window-height 640\"",
            "Super+h set-window-height 0",
            "Super+h set-window-height +64",
            "Super+h focus-column left right",
            "Super+Ctrl+h close-window; Ctrl+Super+H unbind",
        ] {
            let text = format!("keybinds {{ {setting}; }}");
            assert!(Config::parse(text).is_err(), "{setting}");
        }
    }
}
