use super::decode::{Decoder, Group, Setting};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LayoutConfig {
    pub center_focused_column: CenterFocusedColumn,
    pub always_center_single_column: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CenterFocusedColumn {
    #[default]
    Always,
    Never,
    OnOverflow,
}

impl CenterFocusedColumn {
    const VALUES: &'static [(&'static str, Self)] = &[
        ("always", Self::Always),
        ("never", Self::Never),
        ("on-overflow", Self::OnOverflow),
    ];
}

impl Group for LayoutConfig {
    fn set(&mut self, _: &mut Decoder, setting: Setting<'_>) -> miette::Result<()> {
        match setting.name() {
            "center-focused-column" => {
                self.center_focused_column = setting.choice(CenterFocusedColumn::VALUES)?;
            }
            "always-center-single-column" => self.always_center_single_column = setting.flag()?,
            _ => return Err(setting.unknown()),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::CenterFocusedColumn;
    use crate::config::Config;

    #[test]
    fn parses_independent_centering_policies() {
        for (body, policy, single) in [
            ("", CenterFocusedColumn::Always, false),
            (
                r#"center-focused-column "always";"#,
                CenterFocusedColumn::Always,
                false,
            ),
            (
                r#"center-focused-column "never"; always-center-single-column;"#,
                CenterFocusedColumn::Never,
                true,
            ),
            (
                r#"center-focused-column "on-overflow";"#,
                CenterFocusedColumn::OnOverflow,
                false,
            ),
        ] {
            let config = Config::parse(format!("layout {{ {body} }}")).unwrap();
            assert_eq!(config.layout.center_focused_column, policy, "{body}");
            assert_eq!(config.layout.always_center_single_column, single, "{body}");
        }
    }

    #[test]
    fn rejects_invalid_or_duplicate_centering_settings() {
        for body in [
            r#"center-focused-column "sometimes""#,
            "center-focused-column",
            "center-focused-column #true",
            "always-center-single-column #false",
            "center-focused-column never; center-focused-column always",
            "always-center-single-column; always-center-single-column",
        ] {
            assert!(
                Config::parse(format!("layout {{ {body}; }}")).is_err(),
                "{body}"
            );
        }
    }
}
