use super::decode::{Decoder, Group, Setting};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DrmConfig {
    pub cursor: CursorMode,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CursorMode {
    #[default]
    Auto,
    Hardware,
    Software,
}

impl Group for DrmConfig {
    fn set(&mut self, _: &mut Decoder, setting: Setting<'_>) -> miette::Result<()> {
        if setting.name() != "cursor" {
            return Err(setting.unknown());
        }
        self.cursor = setting.choice(CursorMode::VALUES)?;
        Ok(())
    }
}

impl CursorMode {
    const VALUES: &'static [(&'static str, Self)] = &[
        ("auto", Self::Auto),
        ("hardware", Self::Hardware),
        ("software", Self::Software),
    ];
}
