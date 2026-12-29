use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use smithay::input::keyboard::{ModifiersState, xkb};

use super::decode::{Decoder, Group, Setting, error, string};
use crate::action::Action;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Symbol(u32),
    WheelUp,
    WheelDown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Chord {
    key: Key,
    logo: bool,
    alt: bool,
    ctrl: bool,
    shift: bool,
}

impl Chord {
    fn new(mods: &ModifiersState, key: Key) -> Self {
        Self {
            key,
            logo: mods.logo,
            alt: mods.alt,
            ctrl: mods.ctrl,
            shift: mods.shift,
        }
    }

    pub fn wheel(mods: &ModifiersState, down: bool) -> Self {
        Self::new(mods, if down { Key::WheelDown } else { Key::WheelUp })
    }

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
        let key = match symbol {
            "WheelScrollUp" => Key::WheelUp,
            "WheelScrollDown" => Key::WheelDown,
            _ => {
                let raw = xkb::keysym_from_name(symbol, xkb::KEYSYM_CASE_INSENSITIVE).raw();
                if raw == 0 {
                    return Err("unknown XKB key name");
                }
                Key::Symbol(raw)
            }
        };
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Binding {
    pub action: Action,
    pub repeat: bool,
    cooldown: Option<usize>,
}

impl Binding {
    pub fn once(action: Action) -> Self {
        Self {
            action,
            repeat: false,
            cooldown: None,
        }
    }
}

#[derive(Debug, PartialEq)]
struct Cooldown {
    interval: Duration,
    ready: Option<Instant>,
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Keybinds {
    overrides: BTreeMap<Chord, Option<Binding>>,
    programs: Vec<Vec<String>>,
    cooldowns: Vec<Cooldown>,
    pub has_wheel: bool,
}

impl Keybinds {
    pub(crate) fn lookup(&self, mods: &ModifiersState, key: u32) -> Option<Option<Binding>> {
        self.overrides
            .get(&Chord::new(mods, Key::Symbol(key)))
            .cloned()
    }

    pub fn wheel(&self, mods: &ModifiersState, down: bool) -> Option<(Chord, Binding)> {
        if mods.iso_level3_shift || mods.iso_level5_shift {
            return None;
        }
        let chord = Chord::wheel(mods, down);
        self.overrides
            .get(&chord)?
            .clone()
            .map(|binding| (chord, binding))
    }

    pub fn admit(&mut self, binding: &Binding, now: impl FnOnce() -> Instant) -> bool {
        let Some(index) = binding.cooldown else {
            return true;
        };
        let cooldown = &mut self.cooldowns[index];
        let now = now();
        if cooldown.ready.is_some_and(|deadline| deadline > now) {
            return false;
        }
        cooldown.ready = Some(now + cooldown.interval);
        true
    }

    pub fn repeat_at(&self, binding: &Binding, deadline: Instant) -> Instant {
        binding
            .cooldown
            .and_then(|i| self.cooldowns[i].ready)
            .map_or(deadline, |ready| ready.max(deadline))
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
        let mut wrap = None;
        let mut repeat = None;
        let mut cooldown = None;
        let (name, args) = setting.binding(|key, span, entry| {
            let boolean = || {
                entry
                    .value()
                    .as_bool()
                    .ok_or_else(|| error(entry.span(), "expected #true or #false"))
            };
            match key {
                "wrap" => wrap = Some(boolean()?),
                "repeat" if matches!(chord.key, Key::Symbol(_)) => repeat = Some(boolean()?),
                "repeat" => return Err(error(span, "only keyboard shortcuts can repeat")),
                "cooldown-ms" => cooldown = Some(setting.checked_integer(entry, u16::MAX)?),
                _ => return Err(error(span, "unknown shortcut option")),
            }
            Ok(())
        })?;
        let action = match (name, args) {
            ("spawn", args) if wrap.is_none() => {
                let args = setting.command(args.iter().map(string))?;
                let index = Program(self.programs.len());
                self.programs.push(args);
                Some(Action::Spawn(index))
            }
            ("unbind", []) if wrap.is_none() && cooldown.is_none() && repeat.is_none() => None,
            (_, [_, _, extra, ..]) => {
                return Err(error(extra.span(), "unexpected action argument"));
            }
            _ => {
                let arg = args.first().map(argument).transpose()?;
                let second = args.get(1).map(string).transpose()?;
                Some(Action::parse(name, arg, second, wrap).ok_or_else(|| {
                    error(
                        args.first().map_or(setting.span(), kdl::KdlEntry::span),
                        format!("unknown action or invalid argument for `{name}`"),
                    )
                })?)
            }
        };
        let binding = action.map(|action| {
            let cooldown = cooldown.filter(|&ms| ms != 0).map(|ms| {
                let index = self.cooldowns.len();
                self.cooldowns.push(Cooldown {
                    interval: Duration::from_millis(ms.into()),
                    ready: None,
                });
                index
            });
            Binding {
                action,
                cooldown,
                repeat: repeat.unwrap_or(false),
            }
        });
        self.has_wheel |= binding.is_some() && !matches!(chord.key, Key::Symbol(_));
        self.overrides.insert(chord, binding);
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
            Some(Some(Binding::once(Action::Resize(Resize::WidthDelta(15)))))
        );
        mods.shift = false;
        assert_eq!(keys.lookup(&mods, KEY_f), Some(None));
        assert_eq!(
            keys.lookup(&mods, KEY_w),
            Some(Some(Binding::once(Action::Resize(Resize::SetWidth(640)))))
        );
        let Some(Some(Binding {
            action: Action::Spawn(index),
            ..
        })) = keys.lookup(&mods, KEY_Return)
        else {
            panic!()
        };
        let cmd = keys.command(index);
        assert_eq!(cmd.get_program(), "foot");
        assert!(cmd.get_args().eq(["--title", "Hello $USER"]));
    }

    #[test]
    fn cooldowns_belong_to_chords_and_do_not_slide_on_suppression() {
        let mut keys = Config::parse(
            "keybinds {
                Alt+Tab focus-window down wrap=#true cooldown-ms=100 repeat=#true
                Alt+WheelScrollDown focus-window down cooldown-ms=80 wrap=#true
            }"
            .into(),
        )
        .unwrap()
        .keybinds;
        let mods = ModifiersState {
            alt: true,
            ..Default::default()
        };
        let tab = keys.lookup(&mods, KEY_Tab).unwrap().unwrap();
        let (_, wheel) = keys.wheel(&mods, true).unwrap();
        assert_eq!(tab.action, wheel.action);
        let start = Instant::now();
        assert!(keys.admit(&tab, || start));
        assert!(keys.admit(&wheel, || start));
        let later = start + Duration::from_millis(80);
        assert_eq!(
            keys.repeat_at(&tab, later),
            start + Duration::from_millis(100)
        );
        let delay = start + Duration::from_millis(280);
        assert_eq!(keys.repeat_at(&tab, delay), delay);
        assert!(!keys.admit(&tab, || later));
        assert!(keys.admit(&wheel, || later));
        assert!(keys.admit(&tab, || start + Duration::from_millis(100)));
    }

    #[test]
    fn rejects_ambiguous_chords_and_bad_commands_before_startup() {
        for setting in [
            "Mod+h close-window; Super+h unbind",
            "Mod+WheelScrollDown focus-column left cooldown-ms=-1",
            "Mod+WheelScrollUp focus-column left cooldown-ms=65536",
            "Alt+Tab unbind cooldown-ms=1",
            "Alt+Tab unbind repeat=#false",
            "Mod+WheelScrollDown focus-column left repeat=#true",
            "Mod+WheelScrollUp focus-column right repeat=#false",
            "Super+h focus-column left repeat=1",
            "Super+h focus-column right repeat=#true repeat=#false",
            "Alt+Tab focus-window down cooldown-ms=80 cooldown-ms=90",
            "Alt+Tab focus-window cooldown-ms=80 down",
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
            "Super+h tag add",
            "Super+h tag remove 123",
            "Super+h tag clear extra",
            "Super+h tag add two words",
            "Super+h tag toggle alpha wrap=#false",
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
