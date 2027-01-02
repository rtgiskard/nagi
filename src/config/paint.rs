use miette::Result;

use super::{
    decode::{Decoder, Setting, error, string},
    windows::WindowColor,
};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum RelativeTo {
    #[default]
    Window,
    WorkspaceView,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Paint {
    Solid(WindowColor),
    Linear {
        from: WindowColor,
        to: WindowColor,
        // CSS angles run clockwise from up. Resolve once, not once per frame.
        axis: [f32; 2],
        relative_to: RelativeTo,
    },
}

pub(super) struct Defaults {
    pub active: Paint,
    pub insert_hint: Paint,
}

pub(super) static DEFAULTS: std::sync::LazyLock<Defaults> = std::sync::LazyLock::new(|| {
    let gradient = |from, to, angle, relative| {
        Paint::linear(
            WindowColor::rgba(from),
            WindowColor::rgba(to),
            angle,
            relative,
        )
    };
    Defaults {
        active: gradient(0x8000ffce, 0x40ff00ce, 48., RelativeTo::Window),
        insert_hint: gradient(0x8000ff40, 0x40ff0040, 28., RelativeTo::WorkspaceView),
    }
});

#[derive(Default)]
struct Gradient {
    from: Option<WindowColor>,
    to: Option<WindowColor>,
    angle: Option<f64>,
    relative: RelativeTo,
}

impl Gradient {
    fn set(&mut self, key: &str, span: miette::SourceSpan, entry: &kdl::KdlEntry) -> Result<()> {
        let color = || {
            string(entry)?
                .parse::<WindowColor>()
                .map_err(|msg| error(entry.span(), msg))
        };
        match key {
            "from" => self.from = Some(color()?),
            "to" => self.to = Some(color()?),
            "angle" => self.angle = Some(super::decode::number(entry)?),
            "relative-to" => {
                self.relative = match string(entry)? {
                    "window" => RelativeTo::Window,
                    "workspace-view" => RelativeTo::WorkspaceView,
                    _ => return Err(error(entry.span(), "expected `window` or `workspace-view`")),
                }
            }
            _ => return Err(error(span, "expected from, to, angle or relative-to")),
        }
        Ok(())
    }

    fn finish(self, setting: Setting<'_>) -> Result<Paint> {
        let missing = |key: &str| error(setting.span(), format!("missing gradient `{key}`"));
        Ok(Paint::linear(
            self.from.ok_or_else(|| missing("from"))?,
            self.to.ok_or_else(|| missing("to"))?,
            self.angle.unwrap_or(180.),
            self.relative,
        ))
    }
}

impl Paint {
    pub(crate) fn linear(
        from: WindowColor,
        to: WindowColor,
        degrees: f64,
        relative_to: RelativeTo,
    ) -> Self {
        if from == to {
            return Self::Solid(from);
        }
        let (sin, cos) = degrees.rem_euclid(360.).to_radians().sin_cos();
        Self::Linear {
            from,
            to,
            axis: [sin as f32, -cos as f32],
            relative_to,
        }
    }

    // The inspection protocol has one RGBA value per color role.
    pub(crate) fn start(self) -> WindowColor {
        match self {
            Self::Solid(color) | Self::Linear { from: color, .. } => color,
        }
    }

    pub(super) fn gradient(setting: Setting<'_>) -> Result<Self> {
        let mut gradient = Gradient::default();
        setting.properties(|key, span, entry| gradient.set(key, span, entry))?;
        gradient.finish(setting)
    }

    pub(super) fn block(decoder: &mut Decoder, setting: Setting<'_>) -> Result<Self> {
        let mut paint = None;
        decoder.visit(setting.group()?, |decoder, item| match item.name() {
            "color" => Self::fallback(&mut paint, item),
            "gradient" => {
                let mut gradient = Gradient::default();
                decoder.visit(item.group()?, |_, field| {
                    gradient.set(field.name(), field.span(), field.argument()?)
                });
                paint = Some(gradient.finish(item)?);
                Ok(())
            }
            _ => Err(item.unknown()),
        });
        paint.ok_or_else(|| setting.invalid("expected a color or gradient"))
    }

    // In one block a gradient wins over its fallback color in either order.
    // Across rules the last matching assignment replaces the whole paint.
    pub(super) fn fallback(slot: &mut Option<Self>, item: Setting<'_>) -> Result<()> {
        slot.get_or_insert(Self::Solid(item.parse()?));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, windows::WindowMatch};

    #[test]
    fn specific_paints_override_shared_ones_and_later_rules_can_restore_solid() {
        let config = Config::parse(r##"
            rules {
                window {
                    rule {
                        border {
                            active-gradient from="#ff000080" to="#00ff00" angle=-90.5 relative-to="workspace-view"
                            active-color "#000000"
                            color "#0000ff"
                        }
                        focus-ring { urgent-gradient from="#ff0000" to="#ff00ff"; }
                    }
                    rule { match floating=#true; border { active-color "#ffffff"; } }
                }
            }
            desktop {
                layout {
                    insert-hint {
                        color "#000000"
                        gradient { from "#ff0000"; to "#ff00ff"; }
                    }
                }
                overview { selection { color "#abcdef"; } }
            }
        "##.into()).unwrap();
        let tiled = config.windows.policy(WindowMatch::default());
        let floating = config.windows.policy(WindowMatch {
            floating: true,
            ..Default::default()
        });
        let color = |s: &str| s.parse::<WindowColor>().unwrap();
        assert_eq!(
            tiled.border.active,
            Paint::linear(
                color("#ff000080"),
                color("#00ff00"),
                269.5,
                RelativeTo::WorkspaceView
            )
        );
        assert_eq!(floating.border.active, Paint::Solid(color("#ffffff")));
        assert_eq!(floating.border.inactive, Paint::Solid(color("#0000ff")));
        assert_eq!(
            config.overview.selection,
            Some(Paint::Solid(color("#abcdef")))
        );
        assert_eq!(config.layout.insert_hint, tiled.focus_ring.urgent);
        assert_eq!(
            tiled.focus_ring.urgent,
            Paint::linear(color("#ff0000"), color("#ff00ff"), 180., RelativeTo::Window)
        );
    }

    #[test]
    fn malformed_gradients_do_not_silently_fall_back_to_color() {
        for properties in [
            "",
            "from \"#123456\"",
            "to \"#123456\"",
            "from bad; to bad",
            r##"from "#112233"; to "#445566"; angle #nan"##,
            r##"from "#112233"; to "#445566"; angle #inf"##,
            r##"from "#112233"; to "#445566"; angle 30; angle 60"##,
            r##"from "#112233"; to "#445566"; relative-to "screen""##,
            r##"from "#112233"; to "#445566"; typo 1"##,
        ] {
            let text = format!(
                r##"desktop {{ overview {{ selection {{ color "#ffffff"; gradient {{ {properties}; }} }} }} }}"##
            );
            assert!(Config::parse(text).is_err(), "{properties}");
        }
    }
}
