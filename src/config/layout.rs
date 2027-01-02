use std::{borrow::Cow, collections::HashMap};

use kdl::KdlValue;
use miette::Result;

use super::decode::{Decoder, Group, Setting, duplicate, error};
use super::paint::Paint;
use crate::layout::{ColumnDisplay, MAX_HEIGHT_PERCENT, MAX_PIXELS, MAX_WIDTH_PERCENT, Width};

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LayoutConfig {
    pub gaps: u16,
    pub tab_indicator: Option<TabIndicator>,
    pub insert_hint: Paint,
    pub struts: Struts,
    pub center_focused_column: CenterFocusedColumn,
    pub default_column_display: ColumnDisplay,
    pub default_column_width: Option<Width>,
    pub always_center_single_column: bool,
    pub animation_duration_ms: u32,
    pub animation_curve: AnimationCurve,
    pub preset_column_widths: Cow<'static, [Width]>,
    pub preset_window_heights: Cow<'static, [Width]>,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        use Width::Proportion as P;
        Self {
            gaps: 2,
            tab_indicator: None,
            insert_hint: super::paint::DEFAULTS.insert_hint,
            struts: Struts::default(),
            center_focused_column: CenterFocusedColumn::default(),
            default_column_display: ColumnDisplay::default(),
            default_column_width: Some(P(0.4)),
            always_center_single_column: false,
            animation_duration_ms: 416,
            animation_curve: AnimationCurve::default(),
            preset_column_widths: Cow::Borrowed(&[P(0.28), P(0.4), P(0.5), P(0.7), P(1.)]),
            preset_window_heights: Cow::Borrowed(&[P(0.28), P(0.5), P(0.7), P(1.)]),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Struts {
    pub top: u16,
    pub bottom: u16,
    pub left: u16,
    pub right: u16,
}

impl Default for Struts {
    fn default() -> Self {
        Self {
            top: 2,
            bottom: 4,
            left: 8,
            right: 8,
        }
    }
}

impl Struts {
    fn all(value: u16) -> Self {
        Self {
            top: value,
            bottom: value,
            left: value,
            right: value,
        }
    }

    fn decode(setting: Setting<'_>) -> Result<Self> {
        let mut sides = Self::all(0);
        let mut any = false;
        setting.properties(|key, span, entry| {
            let side = match key {
                "top" => &mut sides.top,
                "bottom" => &mut sides.bottom,
                "left" => &mut sides.left,
                "right" => &mut sides.right,
                _ => return Err(error(span, "expected top, bottom, left or right")),
            };
            *side = setting.checked_integer(entry, u16::MAX)?;
            any = true;
            Ok(())
        })?;
        if !any {
            return Err(setting.invalid("`struts` expects at least one named side"));
        }
        Ok(sides)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Preset {
    Pixels(u32),
    Percent(u16),
}

impl Preset {
    fn decode(entry: &kdl::KdlEntry, max_percent: u16) -> Result<Self> {
        Ok(match entry.value() {
            KdlValue::Integer(n) if (1..=i128::from(MAX_PIXELS)).contains(n) => {
                Preset::Pixels(*n as u32)
            }
            KdlValue::String(text) => {
                let percent = text
                    .strip_suffix('%')
                    .filter(|digits| digits.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|digits| digits.parse::<u16>().ok())
                    .filter(|n| (1..=max_percent).contains(n))
                    .ok_or_else(|| {
                        error(
                            entry.span(),
                            format!("expected an integer percentage from 1% to {max_percent}%"),
                        )
                    })?;
                Preset::Percent(percent)
            }
            _ => {
                return Err(error(
                    entry.span(),
                    format!(
                        "expected an integer from 1 to {MAX_PIXELS} pixels or a percentage string"
                    ),
                ));
            }
        })
    }

    fn width(self) -> Width {
        match self {
            Preset::Pixels(n) => Width::Fixed(f64::from(n)),
            Preset::Percent(n) => Width::Proportion(f64::from(n) / 100.0),
        }
    }
}

fn presets(setting: Setting<'_>, max_percent: u16) -> Result<Vec<Width>> {
    let entries = setting.list()?;
    if entries.is_empty() {
        return Err(setting.invalid("expected at least one preset"));
    }
    let mut seen = HashMap::with_capacity(entries.len());
    let mut sizes = Vec::with_capacity(entries.len());
    for entry in entries {
        let preset = Preset::decode(entry, max_percent)?;
        sizes.push(preset.width());
        if let Some(first) = seen.insert(preset, entry.span()) {
            return Err(duplicate(
                first,
                entry.span(),
                format!("duplicate preset in `{}`", setting.name()),
            ));
        }
    }
    Ok(sizes)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AnimationCurve {
    Linear,
    #[default]
    Spring,
    EaseOut,
    EaseInOut,
}

impl AnimationCurve {
    const VALUES: &'static [(&'static str, Self)] = &[
        ("linear", Self::Linear),
        ("spring", Self::Spring),
        ("ease-out", Self::EaseOut),
        ("ease-in-out", Self::EaseInOut),
    ];
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CenterFocusedColumn {
    Always,
    #[default]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TabPosition {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TabIndicator {
    pub position: TabPosition,
    pub thickness: u16,
    pub length: u16,
    pub spacing: u16,
    pub offset: u16,
}

impl Default for TabIndicator {
    fn default() -> Self {
        Self {
            position: TabPosition::Left,
            thickness: 2,
            length: 16,
            spacing: 4,
            offset: 2,
        }
    }
}

impl Group for TabIndicator {
    fn set(&mut self, _: &mut Decoder, setting: Setting<'_>) -> Result<()> {
        match setting.name() {
            "position" => {
                self.position = setting.choice(&[
                    ("left", TabPosition::Left),
                    ("right", TabPosition::Right),
                    ("top", TabPosition::Top),
                    ("bottom", TabPosition::Bottom),
                ])?
            }
            "thickness" => {
                let value = setting.integer(u16::MAX)?;
                if value == 0 {
                    return Err(setting.invalid("tab indicator thickness must be positive"));
                }
                self.thickness = value;
            }
            "length" => {
                let value = setting.integer(u16::MAX)?;
                if value == 0 {
                    return Err(setting.invalid("tab indicator length must be positive"));
                }
                self.length = value;
            }
            "spacing" => self.spacing = setting.integer(u16::MAX)?,
            "offset" => self.offset = setting.integer(u16::MAX)?,
            _ => return Err(setting.unknown()),
        }
        Ok(())
    }
}

impl Group for LayoutConfig {
    fn set(&mut self, decoder: &mut Decoder, setting: Setting<'_>) -> Result<()> {
        match setting.name() {
            "insert-hint" => self.insert_hint = Paint::block(decoder, setting)?,
            "tab-indicator" => {
                let mut indicator = TabIndicator::default();
                decoder.group(setting, &mut indicator)?;
                self.tab_indicator = Some(indicator);
            }
            "gaps" => self.gaps = setting.integer(u16::MAX)?,
            "struts" => self.struts = Struts::decode(setting)?,
            "default-column-width" => {
                let entry = setting.argument()?;
                self.default_column_width = if entry.value().as_string() == Some("auto") {
                    None
                } else {
                    Some(Preset::decode(entry, MAX_WIDTH_PERCENT as u16)?.width())
                };
            }
            "preset-column-widths" => {
                self.preset_column_widths = Cow::Owned(presets(setting, MAX_WIDTH_PERCENT as u16)?)
            }
            "preset-window-heights" => {
                self.preset_window_heights =
                    Cow::Owned(presets(setting, MAX_HEIGHT_PERCENT as u16)?)
            }
            "default-column-display" => self.default_column_display = setting.parse()?,
            "center-focused-column" => {
                self.center_focused_column = setting.choice(CenterFocusedColumn::VALUES)?;
            }
            "always-center-single-column" => self.always_center_single_column = setting.switch()?,
            "animation-duration-ms" => self.animation_duration_ms = setting.integer(60_000)? as u32,
            "animation-curve" => self.animation_curve = setting.choice(AnimationCurve::VALUES)?,
            _ => return Err(setting.unknown()),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{CenterFocusedColumn, Struts};
    use crate::{config::Config, layout::Width};

    #[test]
    fn explicit_struts_clear_unspecified_sides() {
        let layout =
            Config::parse("desktop { layout { gaps 0; struts right=65535 top=2; } }".into())
                .unwrap()
                .layout;
        assert_eq!(layout.gaps, 0);
        assert_eq!(
            layout.struts,
            Struts {
                top: 2,
                bottom: 0,
                left: 0,
                right: 65535
            }
        );
        let layout = Config::parse("desktop { layout { gaps 65535; struts bottom=0; } }".into())
            .unwrap()
            .layout;
        assert_eq!(layout.gaps, u16::MAX);
        assert_eq!(layout.struts, Struts::all(0));
    }

    #[test]
    fn preserves_mixed_preset_order_and_units() {
        let layout = Config::parse(
            r#"desktop { layout {
            preset-column-widths "1000%" 1 "1%" 100000
            preset-window-heights 50 "100%" "50%"
        } }"#
                .into(),
        )
        .unwrap()
        .layout;
        assert_eq!(
            layout.preset_column_widths.as_ref(),
            &[
                Width::Proportion(10.0),
                Width::Fixed(1.0),
                Width::Proportion(0.01),
                Width::Fixed(100000.0)
            ]
        );
        assert_eq!(
            layout.preset_window_heights.as_ref(),
            &[
                Width::Fixed(50.0),
                Width::Proportion(1.0),
                Width::Proportion(0.5)
            ]
        );
    }

    #[test]
    fn rejects_invalid_spacing_and_presets() {
        for body in [
            "default-column-display toggle",
            "gaps -1",
            "gaps 65536",
            "gaps 1.0",
            "struts",
            "struts 1",
            "struts x=2",
            "struts top=1 top=2",
            "struts left=-1",
            "struts right=65536",
            "default-column-width",
            "default-column-width 0",
            "default-column-width 400 500",
            r#"default-column-width "1001%""#,
            r#"default-column-width "automatic""#,
            "preset-window-heights",
            "preset-column-widths width=10",
            "preset-column-widths 0",
            "preset-column-widths 100001",
            "preset-window-heights 2.0",
            r#"preset-column-widths "1001%""#,
            r#"preset-window-heights "101%""#,
            r#"preset-column-widths "0%""#,
            r#"preset-column-widths "+2%""#,
            r#"preset-window-heights "1.5%""#,
            r#"preset-column-widths "20""#,
            r#"preset-column-widths "50%" 20 "050%""#,
            "preset-window-heights 1 2 1",
        ] {
            assert!(
                Config::parse(format!("desktop {{ layout {{ {body}; }} }}")).is_err(),
                "{body}"
            );
        }
    }

    #[test]
    fn parses_animation_duration_and_curve() {
        let layout = Config::parse(
            r#"desktop { layout { animation-duration-ms 240; animation-curve "ease-in-out"; } }"#
                .into(),
        )
        .unwrap()
        .layout;
        assert_eq!(layout.animation_duration_ms, 240);
        assert_eq!(layout.animation_curve, super::AnimationCurve::EaseInOut);
    }

    #[test]
    fn parses_independent_centering_policies() {
        for (body, policy, single) in [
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
            let config = Config::parse(format!("desktop {{ layout {{ {body} }} }}")).unwrap();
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
            "always-center-single-column 1",
            "center-focused-column never; center-focused-column always",
            "always-center-single-column; always-center-single-column",
        ] {
            assert!(
                Config::parse(format!("desktop {{ layout {{ {body}; }} }}")).is_err(),
                "{body}"
            );
        }
    }
}
