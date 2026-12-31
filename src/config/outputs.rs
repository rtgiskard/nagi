use std::str::FromStr;

use kdl::KdlNode;
use miette::{LabeledSpan, MietteDiagnostic, Report, Result, SourceSpan};
use smithay::utils::Transform;

use super::decode::{Decoder, Setting, duplicate, error};

pub(super) fn output_name(name: &str) -> Result<&str, &'static str> {
    if name.is_empty() || name.trim() != name {
        Err("expected a connector or monitor name without surrounding whitespace")
    } else {
        Ok(name)
    }
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Outputs(pub Vec<Rule>);

impl Outputs {
    pub(super) fn decode(&mut self, decoder: &mut Decoder, setting: Setting<'_>) -> Result<()> {
        let nodes = setting.group()?;
        let mut names = Vec::with_capacity(nodes.len());
        self.0.reserve(nodes.len());
        decoder.visit_repeated(nodes, |decoder, setting| {
            self.0
                .push(Self::parse_output(decoder, setting, &mut names)?);
            Ok(())
        });
        Ok(())
    }

    fn parse_output<'a>(
        decoder: &mut Decoder,
        setting: Setting<'a>,
        names: &mut Vec<(&'a str, SourceSpan)>,
    ) -> Result<Rule> {
        if setting.name() != "output" {
            return Err(setting.unknown());
        }
        let (name, span, settings) = setting.named_group()?;
        let name = output_name(name).map_err(|msg| error(span, msg))?;
        if let Some((_, first)) = names
            .iter()
            .find(|(previous, _)| name.eq_ignore_ascii_case(previous))
        {
            return Err(duplicate(
                *first,
                span,
                format!("duplicate output name `{name}`"),
            ));
        }
        names.push((name, span));
        Ok(Rule::decode(decoder, name, settings))
    }
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Rule {
    pub name: String,
    pub off: bool,
    pub mode: Option<Mode>,
    scale: Option<f64>,
    pub transform: OutputTransform,
    pub position: Option<Position>,
    pub variable_refresh_rate: bool,
}

impl Rule {
    fn decode(decoder: &mut Decoder, name: &str, settings: &[KdlNode]) -> Self {
        let mut rule = Self {
            name: name.to_owned(),
            ..Self::default()
        };
        let mut off = None;
        let mut other = None;
        decoder.visit(settings, |_, setting| {
            match setting.name() {
                "off" => {
                    rule.off = setting.flag()?;
                    off = Some(setting.span());
                    return Ok(());
                }
                "mode" => rule.mode = Some(setting.parse()?),
                "scale" => rule.scale = Some(setting.number(0.1..=10.0)?),
                "transform" => {
                    rule.transform = OutputTransform(setting.choice(OutputTransform::VALUES)?)
                }
                "position" => rule.position = Some(Position::decode(setting)?),
                "variable-refresh-rate" => rule.variable_refresh_rate = setting.flag()?,
                _ => return Err(setting.unknown()),
            }
            other.get_or_insert(setting.span());
            Ok(())
        });
        if let (Some(off), Some(other)) = (off, other) {
            decoder.report(Report::new(
                MietteDiagnostic::new("off cannot be combined with other output settings")
                    .with_labels([
                        LabeledSpan::at(off, "disables this output"),
                        LabeledSpan::at(other, "cannot be used on a disabled output"),
                    ]),
            ));
        }
        rule
    }

    pub fn scale(&self) -> f64 {
        // Use the same precision for rendering and wp_fractional_scale_v1.
        self.scale.map_or(1.0, |s| (s * 120.0).round() / 120.0)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Position {
    pub x: i32,
    pub y: i32,
}

impl Position {
    // Leave room for the output extent and relative coordinate arithmetic.
    pub const LIMIT: i32 = i32::MAX / 2;

    fn decode(setting: Setting<'_>) -> Result<Self> {
        let limit = Self::LIMIT;
        let (mut x, mut y) = (None, None);
        setting.properties(|key, span, entry| {
            let coordinate = match key {
                "x" => &mut x,
                "y" => &mut y,
                _ => return Err(error(span, "expected a position property x or y")),
            };
            *coordinate = Some(
                entry
                    .value()
                    .as_integer()
                    .and_then(|n| i32::try_from(n).ok())
                    .filter(|n| (-limit..=limit).contains(n))
                    .ok_or_else(|| {
                        error(
                            entry.span(),
                            format!("`{}` must be an integer between -{limit} and {limit}", key),
                        )
                    })?,
            );
            Ok(())
        })?;
        let missing =
            |key: &str| error(setting.span(), format!("missing position property `{key}`"));
        Ok(Self {
            x: x.ok_or_else(|| missing("x"))?,
            y: y.ok_or_else(|| missing("y"))?,
        })
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OutputTransform(pub Transform);

impl OutputTransform {
    const VALUES: &'static [(&'static str, Transform)] = &[
        ("normal", Transform::Normal),
        ("90", Transform::_90),
        ("180", Transform::_180),
        ("270", Transform::_270),
        ("flipped", Transform::Flipped),
        ("flipped-90", Transform::Flipped90),
        ("flipped-180", Transform::Flipped180),
        ("flipped-270", Transform::Flipped270),
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Mode {
    pub size: (u16, u16),
    pub refresh_mhz: Option<i32>,
}

impl FromStr for Mode {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        const FORMAT: &str = "expected WIDTHxHEIGHT or WIDTHxHEIGHT@HZ with positive dimensions";
        const REFRESH: &str = "expected a positive refresh rate in Hz, e.g. 60 or 59.94";
        let (size, refresh) = match s.split_once('@') {
            Some((size, hz)) => {
                let mhz = (hz.parse::<f64>().map_err(|_| REFRESH)? * 1000.0).round();
                if !(1.0..=f64::from(i32::MAX)).contains(&mhz) {
                    return Err(REFRESH);
                }
                (size, Some(mhz as i32))
            }
            None => (s, None),
        };
        let (width, height) = size.split_once('x').ok_or(FORMAT)?;
        let width = width.parse().map_err(|_| FORMAT)?;
        let height = height.parse().map_err(|_| FORMAT)?;
        if width == 0 || height == 0 {
            return Err(FORMAT);
        }
        Ok(Self {
            size: (width, height),
            refresh_mhz: refresh,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn parses_ordered_output_preferences() {
        let config = Config::parse(
            r#"
            outputs {
                output "DEL Wide Panel 42" {
                    mode "2560x1440@59.94"
                    scale 1.333
                    transform "flipped-90"
                    position x=-1200 y=400
                    variable-refresh-rate
                }
                output "DP-2" { mode "1920x1080"; scale 2; }
                output "eDP-1" { off; }
            }
        "#
            .into(),
        )
        .unwrap();
        let rules = config.outputs.0;
        let first = &rules[0];
        assert_eq!(first.name, "DEL Wide Panel 42");
        assert_eq!(first.mode.unwrap().refresh_mhz, Some(59940));
        assert_eq!(first.scale(), 160.0 / 120.0);
        assert_eq!(first.transform.0, Transform::Flipped90);
        assert_eq!(first.position, Some(Position { x: -1200, y: 400 }));
        assert!(first.variable_refresh_rate);
        assert_eq!(rules[1].mode.unwrap().refresh_mhz, None);
        assert_eq!(rules[1].scale(), 2.0);
        assert!(rules[2].off);
    }

    #[test]
    fn v2_output_identifiers_and_signed_coordinates() {
        let config = Config::parse(
            r#"outputs {
            output DP-1 { position y=0 x=-0x10; transform flipped-90; scale 0.1; }
            /-output HDMI-A-1 { off; }
            output eDP-1 { scale 10; }
        }"#
            .into(),
        )
        .unwrap();
        let [first, second] = config.outputs.0.as_slice() else {
            panic!("expected two active rules")
        };
        assert_eq!(first.name, "DP-1");
        assert_eq!(first.position, Some(Position { x: -16, y: 0 }));
        assert_eq!(first.transform.0, Transform::Flipped90);
        assert_eq!(first.scale(), 0.1);
        assert_eq!(second.name, "eDP-1");
        assert_eq!(second.scale(), 10.0);
    }

    #[test]
    fn explicit_origin_does_not_request_automatic_placement() {
        let config =
            Config::parse("outputs { output DP-1 { position x=0 y=0; }; output DP-2; }".into())
                .unwrap();
        assert_eq!(config.outputs.0[0].position, Some(Position::default()));
        assert_eq!(config.outputs.0[1].position, None);
    }

    #[test]
    fn rejects_ambiguous_and_invalid_output_rules() {
        for body in [
            r#"output " ""#,
            r#"output "dp-1"; output "DP-1""#,
            r#"output "DP-1" { off; scale 2; }"#,
            r#"output "DP-1" { scale 0; }"#,
            r#"output "DP-1" { scale 11; }"#,
            r#"output "DP-1" { mode "0x1080"; }"#,
            r#"output "DP-1" { mode "1920x1080@NaN"; }"#,
            r#"output "DP-1" { mode "1920x1080@-60"; }"#,
            r#"output "DP-1" { transform "45"; }"#,
            r#"output "DP-1" { position x=1; }"#,
            r#"output "DP-1" { position x=2147483647 y=1; }"#,
            "output DP-1 { position x=1 y=2 z=3; }",
            "output DP-1 { scale 1; scale 2; }",
            "output DP-1 { scale 1 { ignored; } }",
            "output DP-1 { scale #nan; }",
            "output DP-1 { off #false; }",
            "output DP-1 { variable-refresh-rate #true; }",
            "output DP-1 unexpected=1",
            "output DP-1 DP-2",
            "output DP-1 { unknown; }",
        ] {
            let source = format!("outputs {{ {body}; }}");
            assert!(Config::parse(source).is_err(), "{body}");
        }
    }
}
