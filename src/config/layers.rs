use miette::Result;
use smithay::wayland::shell::wlr_layer::Layer;

use super::Pattern;
use super::decode::{Decoder, Setting, duplicate, error, string};
use super::windows::{Shadow, ShadowRule};

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Layers {
    rules: Vec<LayerRule>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct LayerMatch<'a> {
    pub namespace: &'a str,
    pub layer: Layer,
}

#[derive(Debug, PartialEq)]
pub(crate) struct LayerPolicy {
    pub opacity: f32,
    pub corner_radius: f32,
    pub shadow: Shadow,
    pub background_effect: BackgroundEffect,
    pub block_out_from_capture: bool,
    pub place_within_backdrop: bool,
    pub focus_on_type_in_overview: bool,
    pub popups: PopupPolicy,
}

#[derive(Debug, PartialEq)]
pub(crate) struct PopupPolicy {
    pub opacity: f32,
    pub corner_radius: f32,
    pub shadow: Shadow,
    pub background_effect: BackgroundEffect,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BackgroundEffect {
    pub blur: Option<bool>,
    pub xray: bool,
    pub noise: f32,
    pub saturation: f32,
}

impl Default for BackgroundEffect {
    fn default() -> Self {
        Self {
            blur: None,
            xray: false,
            noise: 0.0,
            saturation: 1.0,
        }
    }
}

impl Default for PopupPolicy {
    fn default() -> Self {
        Self {
            opacity: 1.0,
            corner_radius: 0.0,
            shadow: Shadow::default(),
            background_effect: BackgroundEffect::default(),
        }
    }
}

impl Default for LayerPolicy {
    fn default() -> Self {
        Self {
            opacity: 1.0,
            corner_radius: 0.0,
            shadow: Shadow::default(),
            background_effect: BackgroundEffect::default(),
            block_out_from_capture: false,
            place_within_backdrop: false,
            focus_on_type_in_overview: false,
            popups: PopupPolicy::default(),
        }
    }
}

impl Layers {
    pub(super) fn decode(&mut self, decoder: &mut Decoder, setting: Setting<'_>) -> Result<()> {
        let nodes = setting.group()?;
        if nodes.is_empty() {
            return Err(setting.invalid("`layers` expects a `rule`"));
        }
        self.rules.reserve(nodes.len());
        decoder.visit_repeated(nodes, |decoder, item| {
            if item.name() != "rule" {
                return Err(item.unknown());
            }
            self.rules.push(LayerRule::decode(decoder, item)?);
            Ok(())
        });
        Ok(())
    }

    pub(crate) fn policy(&self, surface: LayerMatch<'_>) -> LayerPolicy {
        let mut policy = LayerPolicy::default();
        for rule in &self.rules {
            if !rule.applies(surface) {
                continue;
            }
            rule.style.apply(
                &mut policy.opacity,
                &mut policy.corner_radius,
                &mut policy.shadow,
                &mut policy.background_effect,
            );
            if let Some(style) = &rule.popups {
                let popup = &mut policy.popups;
                style.apply(
                    &mut popup.opacity,
                    &mut popup.corner_radius,
                    &mut popup.shadow,
                    &mut popup.background_effect,
                );
            }
            policy.block_out_from_capture |= rule.block_out_from_capture;
            if let Some(place) = rule.place_within_backdrop {
                policy.place_within_backdrop = place;
            }
            if let Some(focus) = rule.focus_on_type_in_overview {
                policy.focus_on_type_in_overview = focus;
            }
        }
        policy
    }
}

#[derive(Debug, Default, PartialEq)]
struct LayerRule {
    matches: Vec<Selector>,
    excludes: Vec<Selector>,
    style: StyleRule,
    popups: Option<StyleRule>,
    block_out_from_capture: bool,
    place_within_backdrop: Option<bool>,
    focus_on_type_in_overview: Option<bool>,
}

#[derive(Debug, Default, PartialEq)]
struct StyleRule {
    opacity: Option<f32>,
    corner_radius: Option<f32>,
    shadow: Option<ShadowRule>,
    blur: Option<bool>,
    xray: Option<bool>,
    noise: Option<f32>,
    saturation: Option<f32>,
}

impl StyleRule {
    fn set(&mut self, decoder: &mut Decoder, setting: Setting<'_>) -> Result<()> {
        match setting.name() {
            "opacity" => self.opacity = Some(setting.number(0.0..=1.0)? as f32),
            "corner-radius" => self.corner_radius = Some(setting.number(0.0..=1000.0)? as f32),
            "shadow" => self.shadow = Some(ShadowRule::decode(decoder, setting)?),
            "background-effect" => {
                let nodes = setting.group()?;
                if nodes.is_empty() {
                    return Err(setting.invalid("expected a background effect setting"));
                }
                decoder.visit(nodes, |_, item| {
                    match item.name() {
                        "blur" => self.blur = Some(item.switch()?),
                        "xray" => self.xray = Some(item.switch()?),
                        "noise" => self.noise = Some(item.number(0.0..=1.0)? as f32),
                        "saturation" => self.saturation = Some(item.number(0.0..=1000.0)? as f32),
                        _ => return Err(item.unknown()),
                    }
                    Ok(())
                });
            }
            _ => return Err(setting.unknown()),
        }
        Ok(())
    }

    fn apply(
        &self,
        opacity: &mut f32,
        corner_radius: &mut f32,
        shadow: &mut Shadow,
        effect: &mut BackgroundEffect,
    ) {
        *opacity = self.opacity.unwrap_or(*opacity);
        *corner_radius = self.corner_radius.unwrap_or(*corner_radius);
        if let Some(rule) = &self.shadow {
            rule.apply(shadow);
        }
        effect.blur = self.blur.or(effect.blur);
        effect.xray = self.xray.unwrap_or(effect.xray);
        effect.noise = self.noise.unwrap_or(effect.noise);
        effect.saturation = self.saturation.unwrap_or(effect.saturation);
    }
}

impl LayerRule {
    fn applies(&self, surface: LayerMatch<'_>) -> bool {
        let matches = |selector: &Selector| selector.matches(surface);
        (self.matches.is_empty() || self.matches.iter().any(matches))
            && !self.excludes.iter().any(matches)
    }

    fn decode(decoder: &mut Decoder, setting: Setting<'_>) -> Result<Self> {
        let mut rule = Self::default();
        let mut properties = Vec::new();
        decoder.visit_repeated(setting.group()?, |decoder, item| {
            match item.name() {
                "match" => return add_selector(item, &mut rule.matches),
                "exclude" => return add_selector(item, &mut rule.excludes),
                _ => (),
            }
            if let Some((_, first)) = properties.iter().find(|(name, _)| *name == item.name()) {
                return Err(duplicate(
                    *first,
                    item.span(),
                    format!("duplicate setting `{}`", item.name()),
                ));
            }
            properties.push((item.name(), item.span()));
            match item.name() {
                "place-within-backdrop" => rule.place_within_backdrop = Some(item.switch()?),
                "focus-on-type-in-overview" => {
                    rule.focus_on_type_in_overview = Some(item.switch()?)
                }
                "popups" => {
                    let nodes = item.group()?;
                    if nodes.is_empty() {
                        return Err(item.invalid("expected a popup setting"));
                    }
                    let style = rule.popups.insert(StyleRule::default());
                    decoder.visit(nodes, |decoder, item| style.set(decoder, item));
                }
                "block-out-from" => {
                    if item.text()? != "capture" {
                        return Err(item.invalid("`block-out-from` expects \"capture\""));
                    }
                    rule.block_out_from_capture = true;
                }
                _ => return rule.style.set(decoder, item),
            }
            Ok(())
        });
        if properties.is_empty() {
            return Err(setting.invalid("`rule` requires a layer property"));
        }
        Ok(rule)
    }
}

#[derive(Debug, Default, PartialEq)]
struct Selector {
    namespace: Option<Box<Pattern>>,
    layer: Option<Layer>,
}

impl Selector {
    fn matches(&self, surface: LayerMatch<'_>) -> bool {
        self.layer.is_none_or(|layer| layer == surface.layer)
            && self
                .namespace
                .as_ref()
                .is_none_or(|p| p.matches(Some(surface.namespace)))
    }
}

fn add_selector(setting: Setting<'_>, selectors: &mut Vec<Selector>) -> Result<()> {
    let mut selector = Selector::default();
    setting.properties(|key, span, entry| {
        match key {
            "namespace" => selector.namespace = Some(Pattern::compile(entry)?),
            "layer" => {
                selector.layer = Some(match string(entry)? {
                    "background" => Layer::Background,
                    "bottom" => Layer::Bottom,
                    "top" => Layer::Top,
                    "overlay" => Layer::Overlay,
                    _ => {
                        return Err(error(
                            entry.span(),
                            "`layer` expects one of: background, bottom, top, overlay",
                        ));
                    }
                });
            }
            _ => return Err(error(span, format!("unknown layer selector `{key}`"))),
        }
        Ok(())
    })?;
    if selector == Selector::default() {
        return Err(setting.invalid("expected at least one layer selector property"));
    }
    if selectors.contains(&selector) {
        return Err(error(
            setting.span(),
            format!("duplicate `{}` selector", setting.name()),
        ));
    }
    selectors.push(selector);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Layer, LayerMatch};
    use crate::config::Config;

    #[test]
    fn namespace_and_layer_must_both_match() {
        let layers = Config::for_test(
            r#"layers {
                rule { match namespace="^waybar$" layer="top"; opacity 0.9; }
            }"#,
        )
        .layers;
        let opacity = |namespace, layer| layers.policy(LayerMatch { namespace, layer }).opacity;
        assert_eq!(opacity("waybar", Layer::Top), 0.9);
        assert_eq!(opacity("waybar", Layer::Bottom), 1.0);
        assert_eq!(opacity("waybar-extra", Layer::Top), 1.0);
    }

    #[test]
    fn last_matching_rule_wins_unless_excluded() {
        let layers = Config::for_test(
            r#"layers {
                rule { opacity 0.8; }
                rule {
                    match namespace="bar|dock"
                    match layer=overlay
                    exclude namespace="private"
                    exclude layer=background
                    opacity 0.5
                }
                rule { match layer=bottom; opacity 0; }
            }"#,
        )
        .layers;
        let opacity = |namespace, layer| layers.policy(LayerMatch { namespace, layer }).opacity;
        assert_eq!(opacity("other", Layer::Top), 0.8);
        assert_eq!(opacity("waybar", Layer::Top), 0.5);
        assert_eq!(opacity("other", Layer::Overlay), 0.5);
        assert_eq!(opacity("private-dock", Layer::Overlay), 0.8);
        assert_eq!(opacity("dock", Layer::Background), 0.8);
        assert_eq!(opacity("dock", Layer::Bottom), 0.0);
    }

    #[test]
    fn shadow_and_corner_radius_merge_independently() {
        let layers = Config::for_test(
            r##"layers {
                rule { match namespace="^launcher$"; shadow { on; softness 20; }; }
                rule { match namespace="^launcher$"; corner-radius 10; shadow { color "#11223380"; }; }
            }"##,
        )
        .layers;
        let policy = layers.policy(LayerMatch {
            namespace: "launcher",
            layer: Layer::Overlay,
        });
        assert_eq!(policy.corner_radius, 10.0);
        assert!(policy.shadow.enabled);
        assert_eq!(policy.shadow.softness, 20.0);
        assert_eq!(
            policy.shadow.color.0,
            [
                0x11 as f32 / 255.0,
                0x22 as f32 / 255.0,
                0x33 as f32 / 255.0,
                0x80 as f32 / 255.0
            ]
        );
    }

    #[test]
    fn overrides_merge_per_property_without_leaking_between_layer_and_popups() {
        let layers = Config::for_test(
            r#"layers {
                rule {
                    place-within-backdrop
                    focus-on-type-in-overview #true
                    block-out-from capture
                    background-effect { blur #true; xray #true; noise 0.05; }
                    popups {
                        opacity 0.7
                        shadow { on; offset x=-2 y=3; }
                        background-effect { blur #false; saturation 0; }
                    }
                }
                rule {
                    match layer=overlay
                    place-within-backdrop #false
                    background-effect { xray #false; saturation 2; }
                    popups {
                        corner-radius 7
                        shadow { softness 9; }
                        background-effect { noise 0.1; }
                    }
                }
            }"#,
        )
        .layers;
        let policy = |layer| {
            layers.policy(LayerMatch {
                namespace: "menu",
                layer,
            })
        };
        let top = policy(Layer::Top);
        assert!(top.place_within_backdrop && top.background_effect.xray);
        assert_eq!(top.background_effect.saturation, 1.0);
        let overlay = policy(Layer::Overlay);
        assert!(!overlay.place_within_backdrop);
        assert!(overlay.focus_on_type_in_overview && overlay.block_out_from_capture);
        assert_eq!(overlay.opacity, 1.0);
        assert_eq!(overlay.corner_radius, 0.0);
        assert!(!overlay.shadow.enabled);
        assert_eq!(
            overlay.background_effect,
            super::BackgroundEffect {
                blur: Some(true),
                xray: false,
                noise: 0.05,
                saturation: 2.0,
            }
        );
        let popup = overlay.popups;
        assert_eq!(popup.opacity, 0.7);
        assert_eq!(popup.corner_radius, 7.0);
        assert!(popup.shadow.enabled);
        assert_eq!(popup.shadow.offset, [-2.0, 3.0]);
        assert_eq!(popup.shadow.softness, 9.0);
        assert_eq!(popup.background_effect.blur, Some(false));
        assert_eq!(popup.background_effect.noise, 0.1);
        assert_eq!(popup.background_effect.saturation, 0.0);
    }

    #[test]
    fn block_out_from_capture_matches_layer_rules() {
        let layers = Config::for_test(
            r#"layers {
                rule { match namespace="^private$"; block-out-from "capture"; }
            }"#,
        )
        .layers;
        let policy = layers.policy(LayerMatch {
            namespace: "private",
            layer: Layer::Overlay,
        });
        assert!(policy.block_out_from_capture);
        assert!(
            !layers
                .policy(LayerMatch {
                    namespace: "public",
                    layer: Layer::Overlay,
                })
                .block_out_from_capture
        );
    }

    #[test]
    fn reports_invalid_selectors_and_settings_together() {
        let err = Config::parse(
            r#"layers {
                rule {
                    match namespace="["
                    match layer=middle
                    exclude title="ignored"
                    blur
                    opacity 1.1
                    opacity 0.9
                }
            }"#
            .into(),
        )
        .unwrap_err()
        .render();
        for expected in [
            "invalid regular expression",
            "`layer` expects one of",
            "unknown layer selector `title`",
            "unknown setting `blur`",
            "`opacity` must be between 0 and 1",
            "duplicate setting `opacity`",
        ] {
            assert!(err.contains(expected), "{err}");
        }
    }

    #[test]
    fn rejects_empty_rules_and_ambiguous_selectors() {
        for body in [
            "",
            "opacity 1",
            "rule { match layer=top; }",
            "rule { match; opacity 0; }",
            "rule { exclude namespace=42; opacity 1; }",
            "rule { match layer=top layer=bottom; opacity 0; }",
            "rule { exclude namespace=bar; exclude namespace=bar; opacity 1; }",
            "rule { opacity #nan; }",
            "rule { opacity -0.1; }",
            "rule { place-within-backdrop 1; }",
            "rule { focus-on-type-in-overview; focus-on-type-in-overview #false; }",
            "rule { shadow {} }",
            "rule { shadow { offset x=1001 y=0; } }",
            "rule { background-effect {} }",
            "rule { background-effect { blur #true; blur #false; } }",
            "rule { background-effect { xray 1; } }",
            "rule { background-effect { noise -0.1; } }",
            "rule { background-effect { noise 1.1; } }",
            "rule { popups {} }",
            "rule { popups { block-out-from capture; } }",
            "rule { popups { opacity 0.2; opacity 0.5; } }",
            "rule { popups { shadow { on; off; } } }",
            "rule { popups { background-effect { saturation #nan; } } }",
            "rule { popups { background-effect { saturation 1001; } } }",
        ] {
            assert!(
                Config::parse(format!("layers {{ {body} }}")).is_err(),
                "{body}"
            );
        }
    }
}
