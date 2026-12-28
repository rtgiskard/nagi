mod decode;
mod drm;
pub(crate) mod input;

use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

use decode::{Decoder, Diagnostics, Group, Setting};

pub(crate) use drm::CursorMode;

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Config {
    pub input: input::Input,
    pub drm: drm::DrmConfig,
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
        Self::read(&base.join("nagi/config.kdl"))
    }

    fn read(path: &Path) -> crate::Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(format!("{}: {err}", path.display()).into()),
        };
        Self::parse(text).map_err(|err| format!("{}: {}", path.display(), err.render()).into())
    }

    fn parse(text: String) -> Result<Self, Diagnostics> {
        Decoder::decode(text)
    }
}

impl Group for Config {
    fn set(&mut self, decoder: &mut Decoder, setting: Setting<'_>) -> miette::Result<()> {
        match setting.name() {
            "input" => decoder.group(setting, &mut self.input),
            "drm" => decoder.group(setting, &mut self.drm),
            _ => Err(setting.unknown()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Config, CursorMode};

    #[test]
    fn parses_drm_cursor_policy() {
        for (name, expected) in [
            ("auto", CursorMode::Auto),
            ("hardware", CursorMode::Hardware),
            ("software", CursorMode::Software),
        ] {
            let config = Config::parse(format!("drm {{ cursor {name}; }}")).unwrap();
            assert_eq!(config.drm.cursor, expected);
        }
    }

    #[test]
    fn rejects_invalid_or_ambiguous_cursor_settings() {
        for source in [
            r#"drm { cursor "hard"; }"#,
            r#"drm { cursor "hardware"; cursor "software"; }"#,
            r#"drm { cursor "auto";"#,
            r#"drm { cursur "software"; }"#,
        ] {
            assert!(Config::parse(source.into()).is_err(), "{source}");
        }
    }

    #[test]
    fn rejects_legacy_booleans_with_the_v2_spelling() {
        for word in ["true", "false"] {
            let err = Config::parse(format!("input {{ touchpad {{ drag {word}; }} }}"))
                .unwrap_err()
                .render();
            assert!(err.contains(&format!("#{word}")), "{err}");
            assert!(err.contains(&format!("\"{word}\"")), "{err}");
        }
    }

    #[test]
    fn rejects_unconsumed_entries_and_duplicate_domains() {
        for source in [
            "input {}; input {}",
            "drm { cursor auto software; }",
            "drm { cursor auto { extra; } }",
            "input { mouse speed=1; }",
            "(group)input {}",
            "drm { cursor (str)auto; }",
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
