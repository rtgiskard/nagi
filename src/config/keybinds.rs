use std::time::Duration;

use smithay::input::keyboard::{ModifiersState, xkb};

use super::decode::{Decoder, Group, Setting, error, string};
use crate::{
    input::{BindingAction, Chord, Key, Keybinds},
    operation::Operation,
};

impl Chord {
    fn parse(name: &str) -> Result<Self, &'static str> {
        let mut parts = name.split('+');
        let symbol = parts.next_back().unwrap();
        let mut mods = ModifiersState::default();
        for modifier in parts {
            let flag = match modifier {
                "Super" | "Mod" => &mut mods.logo,
                "Alt" => &mut mods.alt,
                "Ctrl" => &mut mods.ctrl,
                "Shift" => &mut mods.shift,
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
        Ok(Self::new(&mods, key))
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
        if setting.name() == "defaults" {
            self.skip_defaults = !setting.switch()?;
            return Ok(());
        }
        let chord =
            Chord::parse(setting.name()).map_err(|message| error(setting.span(), message))?;
        if self.contains(chord) {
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
                "repeat" if !chord.is_wheel() => repeat = Some(boolean()?),
                "repeat" => return Err(error(span, "only keyboard shortcuts can repeat")),
                "cooldown-ms" => cooldown = Some(setting.checked_integer(entry, u16::MAX)?),
                _ => return Err(error(span, "unknown shortcut option")),
            }
            Ok(())
        })?;
        let action = match (name, args) {
            ("spawn", args) if wrap.is_none() => {
                let args = setting.command(args.iter().map(string))?;
                Some(BindingAction::Spawn(self.add_program(args)))
            }
            ("unbind", []) if wrap.is_none() && cooldown.is_none() && repeat.is_none() => None,
            (_, [_, _, extra, ..]) => {
                return Err(error(extra.span(), "unexpected action argument"));
            }
            _ => {
                let arg = args.first().map(argument).transpose()?;
                let second = args.get(1).map(string).transpose()?;
                Some(BindingAction::Operation(
                    Operation::parse(name, arg, second, wrap).ok_or_else(|| {
                        error(
                            args.first().map_or(setting.span(), kdl::KdlEntry::span),
                            format!("unknown action or invalid argument for `{name}`"),
                        )
                    })?,
                ))
            }
        };
        self.insert(
            chord,
            action,
            repeat.unwrap_or(false),
            Duration::from_millis(cooldown.unwrap_or(0).into()),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::Binding;
    use crate::{
        config::Config,
        layout::{Resize, ResizeChange},
        operation::{OutputTarget, Transfer},
    };
    use smithay::input::keyboard::keysyms::*;
    use std::time::Instant;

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
            Some(Some(&Binding::once(Operation::Resize(
                Resize::ColumnWidth(ResizeChange::PercentDelta(15))
            ))))
        );
        mods.shift = false;
        assert_eq!(keys.lookup(&mods, KEY_f), Some(None));
        assert_eq!(
            keys.lookup(&mods, KEY_w),
            Some(Some(&Binding::once(Operation::Resize(
                Resize::ColumnWidth(ResizeChange::Pixels(640))
            ))))
        );
        let Some(Some(Binding {
            action: BindingAction::Spawn(index),
            ..
        })) = keys.lookup(&mods, KEY_Return)
        else {
            panic!()
        };
        let cmd = keys.command(*index);
        assert_eq!(cmd.get_program(), "foot");
        assert!(cmd.get_args().eq(["--title", "Hello $USER"]));
    }

    #[test]
    fn output_shortcuts_preserve_connector_names_and_reject_blank_targets() {
        let keys =
            Config::parse(r#"keybinds { Super+o move-workspace-to-output "HDMI-A-2"; }"#.into())
                .unwrap()
                .keybinds;
        let mods = ModifiersState {
            logo: true,
            ..Default::default()
        };
        assert_eq!(
            keys.lookup(&mods, KEY_o),
            Some(Some(&Binding::once(Operation::Transfer(
                Transfer::Workspace {
                    output: OutputTarget::Connector("HDMI-A-2".into())
                }
            ))))
        );
        assert!(Config::parse(r#"keybinds { Super+o focus-output " "; }"#.into()).is_err());
    }

    #[test]
    fn quit_binding_runs_once_per_press() {
        let keys = Config::parse("keybinds { Ctrl+Alt+BackSpace quit; }".into())
            .unwrap()
            .keybinds
            .with_defaults();
        let mods = ModifiersState {
            ctrl: true,
            alt: true,
            ..Default::default()
        };
        assert_eq!(
            keys.lookup(&mods, KEY_BackSpace),
            Some(Some(&Binding::once(Operation::Quit)))
        );
    }

    #[test]
    fn cooldowns_belong_to_chords_and_do_not_slide_on_suppression() {
        let mut keys = Config::parse(
            "keybinds {
                Alt+Tab focus-window next wrap=#true cooldown-ms=100 repeat=#true
                Alt+WheelScrollDown focus-window next cooldown-ms=80 wrap=#true
            }"
            .into(),
        )
        .unwrap()
        .keybinds;
        let mods = ModifiersState {
            alt: true,
            ..Default::default()
        };
        let tab = keys.lookup(&mods, KEY_Tab).unwrap().unwrap().clone();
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
            "defaults #true; defaults #false",
            "defaults 0",
            "defaults #false #true",
            "Mod+h close-window; Super+h unbind",
            "Mod+WheelScrollDown focus-column prev cooldown-ms=-1",
            "Mod+WheelScrollUp focus-column prev cooldown-ms=65536",
            "Alt+Tab unbind cooldown-ms=1",
            "Alt+Tab unbind repeat=#false",
            "Mod+WheelScrollDown focus-column prev repeat=#true",
            "Mod+WheelScrollUp focus-column next repeat=#false",
            "Super+h focus-column prev repeat=1",
            "Super+h focus-column next repeat=#true repeat=#false",
            "Alt+Tab focus-window next cooldown-ms=80 cooldown-ms=90",
            "Alt+Tab focus-window cooldown-ms=80 next",
            "Alt+Tab focus-window next wrap=1",
            "Alt+Tab focus-window next wrap=#true wrap=#false",
            "Alt+Tab focus-window urgent wrap=#true",
            "Alt+Tab spawn foo wrap=#true",
            "Alt+Tab move-column next wrap=#false",
            "Alt+Tab focus-window previous",
            "Mod+j focus-window down",
            "Mod+h move-column left",
            "Mod+k focus-workspace up",
            "Mod+p move-window-to-workspace down",
            "Mod+p focus-workspace 1 wrap=#true",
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
            "Super+h focus-column prev next",
            "Super+Ctrl+h close-window; Ctrl+Super+H unbind",
        ] {
            let text = format!("keybinds {{ {setting}; }}");
            assert!(Config::parse(text).is_err(), "{setting}");
        }
    }
}
