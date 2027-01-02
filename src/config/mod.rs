mod decode;
mod drm;
pub(crate) mod input;
mod keybinds;
pub(crate) mod layers;
pub(crate) mod layout;
pub(crate) mod outputs;
pub(crate) mod paint;
pub(crate) mod windows;

use std::{
    collections::BTreeMap,
    env, fs, io,
    path::{Path, PathBuf},
};

use decode::{Decoder, Diagnostics, Group, Setting, error, string};
use miette::IntoDiagnostic;
use regex_automata::{
    Input,
    dfa::{Automaton, StartKind, dense},
    nfa::thompson,
};

pub(crate) use drm::CursorMode;

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Config {
    pub startup: Startup,
    pub xwayland: Xwayland,
    pub environment: BTreeMap<String, String>,
    pub input: input::Input,
    pub keybinds: crate::input::Keybinds,
    pub workspaces: Workspaces,
    pub windows: windows::Windows,
    pub layers: layers::Layers,
    pub layout: layout::LayoutConfig,
    pub outputs: outputs::Outputs,
    pub drm: drm::DrmConfig,
    pub cursor: CursorConfig,
    pub overview: Overview,
}

#[derive(Debug)]
struct Pattern {
    source: Box<str>,
    dfa: dense::DFA<Vec<u32>>,
}

impl PartialEq for Pattern {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source
    }
}

impl Pattern {
    fn compile(entry: &kdl::KdlEntry) -> miette::Result<Self> {
        let source = string(entry)?;
        // Build only the forward DFA. Matching needs no captures, scratch cache or allocation.
        const LIMIT: usize = 4 * 1024 * 1024;
        let dfa = dense::Builder::new()
            .thompson(thompson::Config::new().nfa_size_limit(Some(LIMIT)))
            .configure(
                dense::Config::new()
                    .start_kind(StartKind::Unanchored)
                    .dfa_size_limit(Some(LIMIT))
                    .determinize_size_limit(Some(LIMIT)),
            )
            .build(source)
            .into_diagnostic()
            .map_err(|err| error(entry.span(), format!("invalid regular expression: {err:#}")))?;
        Ok(Self {
            source: source.into(),
            dfa,
        })
    }

    fn matches(&self, value: Option<&str>) -> bool {
        value.is_some_and(|text| {
            self.dfa
                .try_search_fwd(&Input::new(text).earliest(true))
                .expect("unanchored DFA without quit bytes")
                .is_some()
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Overview {
    pub zoom: f64,
    pub corner_radius: f32,
    pub selection: Option<paint::Paint>,
}

impl Default for Overview {
    fn default() -> Self {
        Self {
            zoom: 0.7,
            corner_radius: 16.,
            selection: None,
        }
    }
}

impl Group for Overview {
    fn set(&mut self, decoder: &mut Decoder, setting: Setting<'_>) -> miette::Result<()> {
        match setting.name() {
            "selection" => self.selection = Some(paint::Paint::block(decoder, setting)?),
            "corner-radius" => self.corner_radius = setting.number(0.0..=1000.0)? as f32,
            "zoom" => self.zoom = setting.number(0.1..=0.75)?,
            _ => return Err(setting.unknown()),
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
pub(crate) struct BackendConfig {
    pub input: input::Input,
    pub outputs: outputs::Outputs,
    pub drm: drm::DrmConfig,
}

#[derive(Debug, Default)]
pub(crate) struct RuntimeConfig {
    pub startup: Startup,
    pub xwayland: Xwayland,
    pub backend: BackendConfig,
}

impl Config {
    pub(crate) fn take_runtime(&mut self) -> RuntimeConfig {
        RuntimeConfig {
            startup: std::mem::take(&mut self.startup),
            xwayland: std::mem::take(&mut self.xwayland),
            backend: BackendConfig {
                input: std::mem::take(&mut self.input),
                outputs: std::mem::take(&mut self.outputs),
                drm: std::mem::take(&mut self.drm),
            },
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct Workspaces {
    pub empty_above_first: bool,
}

impl Default for Workspaces {
    fn default() -> Self {
        Self {
            empty_above_first: true,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Xwayland {
    #[default]
    Auto,
    On,
    Off,
}

impl Xwayland {
    fn scalar(setting: Setting<'_>) -> miette::Result<Self> {
        let value =
            setting.choice(&[("auto", Self::Auto), ("on", Self::On), ("off", Self::Off)])?;
        if value == Self::On && !cfg!(feature = "xwayland") {
            return Err(setting.invalid("this build lacks the xwayland feature"));
        }
        Ok(value)
    }
}

impl Group for Workspaces {
    fn set(&mut self, _: &mut Decoder, setting: Setting<'_>) -> miette::Result<()> {
        match setting.name() {
            "empty-above-first" => self.empty_above_first = setting.switch()?,
            _ => return Err(setting.unknown()),
        }
        Ok(())
    }
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Startup {
    pub input_method: Option<Vec<String>>,
    pub programs: Vec<Vec<String>>,
}

impl Group for BTreeMap<String, String> {
    fn set(&mut self, _: &mut Decoder, setting: Setting<'_>) -> miette::Result<()> {
        let name = setting.name();
        let mut bytes = name.bytes();
        if !matches!(bytes.next(), Some(b'A'..=b'Z' | b'a'..=b'z' | b'_'))
            || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err(decode::error(
                setting.span(),
                "expected an environment variable name matching [A-Za-z_][A-Za-z0-9_]*",
            ));
        }
        if matches!(
            name,
            "WAYLAND_DISPLAY"
                | "WAYLAND_SOCKET"
                | "DISPLAY"
                | "XDG_RUNTIME_DIR"
                | "XDG_ACTIVATION_TOKEN"
                | "DESKTOP_STARTUP_ID"
                | "XCURSOR_SIZE"
                | "XCURSOR_THEME"
        ) {
            return Err(decode::error(
                setting.span(),
                format!("environment variable `{name}` is reserved"),
            ));
        }
        let value = setting.text()?;
        if value.contains('\0') {
            return Err(setting.invalid("environment values cannot contain NUL bytes"));
        }
        self.insert(name.to_owned(), value.to_owned());
        Ok(())
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct CursorConfig {
    pub size: u8,
    pub theme: Option<String>,
}

impl Default for CursorConfig {
    fn default() -> Self {
        Self {
            size: 24,
            theme: None,
        }
    }
}

impl Group for CursorConfig {
    fn set(&mut self, _: &mut Decoder, setting: Setting<'_>) -> miette::Result<()> {
        match setting.name() {
            "size" => {
                let size = setting.integer(u8::MAX)?;
                if size == 0 {
                    return Err(setting.invalid("cursor size must be positive"));
                }
                self.size = size;
            }
            "theme" => {
                let name = setting.text()?;
                if name.trim().is_empty() || name.contains('\0') {
                    return Err(setting.invalid("expected a cursor theme name"));
                }
                self.theme = Some(name.to_owned());
            }
            _ => return Err(setting.unknown()),
        }
        Ok(())
    }
}

impl Config {
    pub fn load() -> crate::Result<Self> {
        let base = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| env::home_dir().map(|home| home.join(".config")));
        let Some(base) = base else {
            return Ok(Self::default());
        };
        Self::read(&base.join("nagi/config.kdl"), true)
    }

    pub fn validate(path: Option<&Path>) -> crate::Result<()> {
        let config = match path {
            Some(path) => Self::read(path, false)?,
            None => Self::load()?,
        };
        config.compile_keymap().map(drop)
    }

    pub(crate) fn compile_keymap(&self) -> crate::Result<smithay::input::keyboard::xkb::Keymap> {
        use smithay::input::keyboard::xkb;
        let keyboard = self.input.keyboard.xkb_config();
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        xkb::Keymap::new_from_names(
            &context,
            keyboard.rules,
            keyboard.model,
            keyboard.layout,
            keyboard.variant,
            keyboard.options,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .ok_or_else(|| "cannot compile XKB keymap".into())
    }

    fn read(path: &Path, optional: bool) -> crate::Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if optional && err.kind() == io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(err) => return Err(format!("{}: {err}", path.display()).into()),
        };
        Self::parse(text).map_err(|err| format!("{}: {}", path.display(), err.render()).into())
    }

    #[cfg(test)]
    pub(crate) fn for_test(text: &str) -> Self {
        Self::parse(text.into()).unwrap()
    }

    fn parse(text: String) -> Result<Self, Diagnostics> {
        Decoder::decode(text)
    }
}

impl Config {
    fn session(&mut self, decoder: &mut Decoder, setting: Setting<'_>) -> miette::Result<()> {
        decoder.visit_except(setting.group()?, &["spawn"], |decoder, item| {
            match item.name() {
                "environment" => decoder.group(item, &mut self.environment)?,
                "xwayland" => self.xwayland = Xwayland::scalar(item)?,
                "spawn" => self.startup.programs.push(item.command(item.words()?)?),
                "input-method" => self.startup.input_method = Some(item.command(item.words()?)?),
                _ => return Err(item.unknown()),
            }
            Ok(())
        });
        Ok(())
    }

    fn hardware(&mut self, decoder: &mut Decoder, setting: Setting<'_>) -> miette::Result<()> {
        decoder.visit(setting.group()?, |decoder, item| match item.name() {
            "input" => decoder.group(item, &mut self.input),
            "outputs" => self.outputs.decode(decoder, item),
            "drm" => decoder.group(item, &mut self.drm),
            _ => Err(item.unknown()),
        });
        Ok(())
    }

    fn desktop(&mut self, decoder: &mut Decoder, setting: Setting<'_>) -> miette::Result<()> {
        decoder.visit(setting.group()?, |decoder, item| match item.name() {
            "cursor" => decoder.group(item, &mut self.cursor),
            "workspaces" => decoder.group(item, &mut self.workspaces),
            "layout" => decoder.group(item, &mut self.layout),
            "overview" => decoder.group(item, &mut self.overview),
            "windows" => decoder.group(item, &mut self.windows),
            _ => Err(item.unknown()),
        });
        Ok(())
    }

    fn rules(&mut self, decoder: &mut Decoder, setting: Setting<'_>) -> miette::Result<()> {
        decoder.visit(setting.group()?, |decoder, item| match item.name() {
            "window" => self.windows.decode(decoder, item),
            "layer" => self.layers.decode(decoder, item),
            _ => Err(item.unknown()),
        });
        Ok(())
    }
}

impl Group for Config {
    fn set(&mut self, decoder: &mut Decoder, setting: Setting<'_>) -> miette::Result<()> {
        match setting.name() {
            "session" => self.session(decoder, setting),
            "hardware" => self.hardware(decoder, setting),
            "desktop" => self.desktop(decoder, setting),
            "rules" => self.rules(decoder, setting),
            "keybinds" => decoder.group(setting, &mut self.keybinds),
            _ => Err(setting.unknown()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Config, CursorMode};

    #[test]
    fn overview_corner_radius_bounds() {
        let parse = |r| Config::parse(format!("desktop {{ overview {{ corner-radius {r}; }} }}"));
        for radius in [0., 12.5, 1000.] {
            assert_eq!(parse(radius).unwrap().overview.corner_radius, radius);
        }
        for radius in [-1., 1001.] {
            assert!(parse(radius).is_err());
        }
    }

    #[test]
    fn tab_indicator_geometry() {
        for position in ["left", "right", "top", "bottom"] {
            let c = Config::for_test(&format!(
                "desktop {{ layout {{ tab-indicator {{ position {position}; spacing 0; offset 0; }} }} }}"
            ));
            assert_eq!(c.layout.tab_indicator.unwrap().spacing, 0);
        }
        for bad in [
            "position center",
            "length 0",
            "thickness 0",
            "offset -1",
            "spacing 65536",
        ] {
            assert!(
                Config::parse(format!(
                    "desktop {{ layout {{ tab-indicator {{ {bad}; }} }} }}"
                ))
                .is_err()
            );
        }
    }

    #[test]
    fn rejects_misplaced_and_duplicate_settings() {
        for bad in [
            "desktop { windows { rule { opacity 0; } } }",
            "rules { window { prefer-no-csd; } }",
            "layout { gaps 4; }",
            "session { xwayland { on; } }",
            "session { xwayland auto; xwayland off; }",
        ] {
            assert!(Config::parse(bad.into()).is_err(), "{bad}");
        }
    }

    #[test]
    fn overview_zoom_bounds() {
        let parse = |zoom: f64| Config::parse(format!("desktop {{ overview {{ zoom {zoom}; }} }}"));
        for zoom in [0.1, 0.75] {
            assert_eq!(parse(zoom).unwrap().overview.zoom, zoom);
        }
        for zoom in [0.099, 0.751] {
            assert!(parse(zoom).is_err());
        }
    }

    #[test]
    fn reloadable_settings_parse_and_validate_together() {
        let config = Config::parse(
            "keybinds { Super+q unbind; }; desktop { layout { gaps 12; }; cursor { size 32; } }"
                .into(),
        )
        .unwrap();
        config.compile_keymap().unwrap();
        assert_eq!(config.layout.gaps, 12);
        assert_eq!(config.cursor.size, 32);
    }

    #[test]
    fn xwayland_policy() {
        let parse = |value: &str| Config::parse(format!("session {{ xwayland {value}; }}"));
        assert_eq!(parse("off").unwrap().xwayland, super::Xwayland::Off);
        assert_eq!(parse("on").is_ok(), cfg!(feature = "xwayland"));
        assert!(parse("on; off").is_err());
        assert!(parse("off #false").is_err());
    }

    #[test]
    fn startup_preserves_order_duplicates_and_literal_arguments() {
        let config = Config::parse(
            r#"session {
                spawn "foot"
                input-method "fcitx5" "-D" "a b" ""
                spawn "notify-send" "Hello $USER" ""
                spawn "foot"
            }"#
            .into(),
        )
        .unwrap();
        assert_eq!(
            config.startup.input_method.unwrap(),
            ["fcitx5", "-D", "a b", ""]
        );
        assert_eq!(
            config.startup.programs,
            [
                vec!["foot"],
                vec!["notify-send", "Hello $USER", ""],
                vec!["foot"]
            ]
        );
    }

    #[test]
    fn startup_rejects_invalid_groups_and_commands() {
        for source in [
            "session {}\nsession {}",
            "startup foot",
            r#"session { startup { input-method "fcitx5"; } }"#,
            "session { input-method; }",
            r#"session { input-method "" "-D"; }"#,
            r#"session { input-method "  "; }"#,
            r#"session { input-method "fc\u{0}itx5"; }"#,
            r#"session { input-method "fcitx5" "-\u{0}D"; }"#,
            r#"session { input-method "fcitx5" 1; }"#,
            "session { input-method fcitx5; spawn foot; input-method other; }",
            "session { spawn 1; }",
            "session { spawn foot { extra; } }",
            r#"session { spawn "  "; }"#,
            r#"session { spawn foot "a\u{0}b"; }"#,
        ] {
            assert!(Config::parse(source.into()).is_err(), "{source}");
        }
    }

    #[test]
    fn startup_reports_independent_errors_across_entries() {
        let source = "session { spawn; typo; spawn foot arg=bad; }";
        let err = Config::parse(source.into()).unwrap_err().render();
        for expected in [
            "expected a program",
            "unknown setting `typo`",
            "unexpected property `arg`",
        ] {
            assert!(err.contains(expected), "{err}");
        }
    }

    #[test]
    fn environment_preserves_case_empty_values_and_literal_text() {
        let config = Config::parse(
            r#"session { environment { LANG "en_US.UTF-8"; lang ""; _path2 "$HOME/a b=c"; } }"#
                .into(),
        )
        .unwrap();
        assert_eq!(config.environment["LANG"], "en_US.UTF-8");
        assert_eq!(config.environment["lang"], "");
        assert_eq!(config.environment["_path2"], "$HOME/a b=c");
    }

    #[test]
    fn environment_rejects_invalid_names_values_and_duplicates() {
        for entry in [
            r#""" value"#,
            r#""1VAR" value"#,
            r#""A=B" value"#,
            "bad-name value",
            "LANG",
            "LANG 1",
            "LANG en de",
            r#"LANG "a\u{0}b""#,
            "LANG en; LANG de",
        ] {
            assert!(
                Config::parse(format!("session {{ environment {{ {entry}; }} }}")).is_err(),
                "{entry}"
            );
        }
    }

    #[test]
    fn environment_rejects_session_owned_variables() {
        for name in [
            "WAYLAND_DISPLAY",
            "WAYLAND_SOCKET",
            "DISPLAY",
            "XDG_RUNTIME_DIR",
            "XDG_ACTIVATION_TOKEN",
            "DESKTOP_STARTUP_ID",
            "XCURSOR_SIZE",
            "XCURSOR_THEME",
        ] {
            let err = Config::parse(format!("session {{ environment {{ {name} override; }} }}"))
                .unwrap_err()
                .render();
            assert!(err.contains("reserved"), "{err}");
        }
    }

    #[test]
    fn cursor_appearance_is_independent_of_scanout_policy() {
        let config = Config::parse(
            "desktop { cursor { theme Breeze; size 32; } }\nhardware { drm { cursor software; } }"
                .into(),
        )
        .unwrap();
        assert_eq!(config.cursor.theme.as_deref(), Some("Breeze"));
        assert_eq!(config.cursor.size, 32);
        assert_eq!(config.drm.cursor, CursorMode::Software);
    }

    #[test]
    fn parses_drm_cursor_policy() {
        for (name, expected) in [
            ("auto", CursorMode::Auto),
            ("hardware", CursorMode::Hardware),
            ("software", CursorMode::Software),
        ] {
            let config = Config::parse(format!("hardware {{ drm {{ cursor {name}; }} }}")).unwrap();
            assert_eq!(config.drm.cursor, expected);
        }
    }

    #[test]
    fn rejects_invalid_or_ambiguous_cursor_settings() {
        for source in [
            "desktop { cursor { size 0; } }",
            "desktop { cursor { size 256; } }",
            "desktop { cursor { size 1.5; } }",
            "desktop { cursor { theme \"\"; } }",
            "desktop { cursor { theme A; theme B; } }",
            r#"hardware { drm { cursor "hard"; } }"#,
            r#"hardware { drm { cursor "hardware"; cursor "software"; } }"#,
            r#"hardware { drm { cursor "auto"; }"#,
            r#"hardware { drm { cursur "software"; } }"#,
        ] {
            assert!(Config::parse(source.into()).is_err(), "{source}");
        }
    }

    #[test]
    fn rejects_legacy_booleans_with_the_v2_spelling() {
        for word in ["true", "false"] {
            let err = Config::parse(format!(
                "hardware {{ input {{ touchpad {{ drag {word}; }} }} }}"
            ))
            .unwrap_err()
            .render();
            assert!(err.contains(&format!("#{word}")), "{err}");
            assert!(err.contains(&format!("\"{word}\"")), "{err}");
        }
    }

    #[test]
    fn reports_both_definitions_and_independent_setting_errors() {
        let err = Config::parse(
            "hardware { outputs {\n output DP-1\n output dp-1\n}\ndrm { cursur auto; } }".into(),
        )
        .unwrap_err()
        .render();
        for expected in [
            "duplicate output",
            "DP-1",
            "dp-1",
            "unknown setting `cursur`",
        ] {
            assert!(err.contains(expected), "{err}");
        }
    }

    #[test]
    fn explains_ranges_and_conflicts_without_hiding_other_errors() {
        let source = "hardware { input { keyboard { repeat-rate 256; repeat-delay -1; } }
                      outputs { output DP-1 { scale 2; off; typo; } } }";
        let err = Config::parse(source.into()).unwrap_err().render();
        for expected in [
            "0 and 255",
            "0 and 65535",
            "disables this output",
            "cannot be used on a disabled output",
            "unknown setting `typo`",
        ] {
            assert!(err.contains(expected), "{err}");
        }
    }

    #[test]
    fn reports_actionable_field_and_choice_errors() {
        let source = "hardware { input { keyboard { xkb { layuot 123; } } }
                    outputs { output DP-1 { transform 90; } } }";
        let err = Config::parse(source.into()).unwrap_err().render();
        assert!(err.contains("unknown setting `layuot`"), "{err}");
        assert!(err.contains("\"90\""), "{err}");
    }

    #[test]
    fn validates_output_names_without_requiring_a_matching_rule() {
        for name in ["", " DP-1", "DP-1 "] {
            for source in [
                format!(r#"hardware {{ outputs {{ output "{name}"; }} }}"#),
                format!(r#"hardware {{ input {{ touch {{ map-to-output "{name}"; }} }} }}"#),
                format!(r#"hardware {{ input {{ tablet {{ map-to-output "{name}"; }} }} }}"#),
            ] {
                let err = Config::parse(source).unwrap_err().render();
                assert!(err.contains("connector or monitor name"), "{err}");
            }
        }
        let config = Config::parse(
            r#"hardware { input { touch { map-to-output "DEL Wide Panel 42"; } } }"#.into(),
        )
        .unwrap();
        assert_eq!(
            config.input.touch.map_to_output.as_deref(),
            Some("DEL Wide Panel 42")
        );
    }

    #[test]
    fn rejects_unconsumed_entries_and_duplicate_domains() {
        for source in [
            "hardware { input {}; input {} }",
            "hardware { drm { cursor auto software; } }",
            "hardware { drm { cursor auto { extra; } } }",
            "hardware { input { mouse speed=1; } }",
            "hardware { outputs enabled=#true {} }",
            "hardware { (group)input {} }",
            "hardware { drm { cursor (str)auto; } }",
            "unknown {}",
        ] {
            assert!(Config::parse(source.into()).is_err(), "{source}");
        }
    }

    #[test]
    fn defaults_to_adaptive_cursor_policy() {
        let config = Config::parse(String::new()).expect("valid config");
        assert_eq!(config, Config::default());
        assert_eq!(config.drm.cursor, CursorMode::Auto);
    }
}
