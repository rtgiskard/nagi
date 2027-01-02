use miette::Result;

use super::Pattern;
use super::decode::{Decoder, Setting, duplicate, error, string};
use super::paint::Paint;
use crate::window::Tag;

#[derive(Debug, PartialEq)]
pub(crate) struct Windows {
    pub prefer_no_csd: bool,
    pub open_floating: FloatingPreference,
    rules: Vec<Rule>,
    has_opening: bool,
    style_by_title: bool,
    style_by_app_id: bool,
}

impl Default for Windows {
    fn default() -> Self {
        Self {
            prefer_no_csd: true,
            open_floating: FloatingPreference::Auto,
            rules: Vec::new(),
            has_opening: false,
            style_by_title: false,
            style_by_app_id: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct WindowMatch<'a> {
    pub app_id: Option<&'a str>,
    pub title: Option<&'a str>,
    pub floating: bool,
    pub tags: &'a [Tag],
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum FloatingPreference {
    #[default]
    Auto,
    Floating,
    Tiled,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct OpenPolicy<F = FloatingPreference> {
    pub floating: F,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub maximized: Option<bool>,
    pub fullscreen: Option<bool>,
    pub tags: Vec<Tag>,
    pub workspace: Option<std::num::NonZeroUsize>,
    pub output: Option<String>,
}

/// Normalized RGBA with straight (not premultiplied) alpha.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub(crate) struct WindowColor(pub [f32; 4]);

impl WindowColor {
    pub(super) const fn rgba(value: u32) -> Self {
        let [r, g, b, a] = value.to_be_bytes();
        Self([
            r as f32 / 255.,
            g as f32 / 255.,
            b as f32 / 255.,
            a as f32 / 255.,
        ])
    }
}

impl std::str::FromStr for WindowColor {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        const INVALID: &str = "expected a color in #RRGGBB or #RRGGBBAA format";
        let digits = value.strip_prefix('#').ok_or(INVALID)?;
        if !matches!(digits.len(), 6 | 8) || digits.starts_with('+') {
            return Err(INVALID);
        }
        let mut rgba = u32::from_str_radix(digits, 16).map_err(|_| INVALID)?;
        if digits.len() == 6 {
            rgba = (rgba << 8) | 0xff;
        }
        Ok(Self::rgba(rgba))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Border {
    pub enabled: bool,
    pub width: f32,
    pub active: Paint,
    pub inactive: Paint,
}

impl Default for Border {
    fn default() -> Self {
        Self {
            enabled: false,
            width: 2.0,
            active: super::paint::DEFAULTS.active,
            inactive: Paint::Solid(INACTIVE),
        }
    }
}

const INACTIVE: WindowColor = WindowColor::rgba(0x404040ac);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FocusRing {
    pub enabled: bool,
    pub width: f32,
    pub active: Paint,
    pub inactive_color: WindowColor,
    pub urgent: Paint,
}

impl Default for FocusRing {
    fn default() -> Self {
        Self {
            enabled: false,
            width: 1.0,
            active: super::paint::DEFAULTS.active,
            inactive_color: INACTIVE,
            urgent: Paint::Solid(WindowColor::rgba(0xff5c52ff)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Shadow {
    pub enabled: bool,
    pub softness: f32,
    pub spread: f32,
    pub offset: [f32; 2],
    pub color: WindowColor,
}

impl Default for Shadow {
    fn default() -> Self {
        Self {
            enabled: false,
            softness: 28.0,
            spread: 4.0,
            offset: [0.0, 0.0],
            color: WindowColor::rgba(0x00000077),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct WindowPolicy {
    pub opacity: f32,
    pub corner_radius: Option<f32>,
    pub clip_to_geometry: bool,
    pub border: Border,
    pub focus_ring: FocusRing,
    pub shadow: Shadow,
}

impl Default for WindowPolicy {
    fn default() -> Self {
        Self {
            opacity: 1.0,
            corner_radius: None,
            clip_to_geometry: true,
            border: Border::default(),
            focus_ring: FocusRing::default(),
            shadow: Shadow::default(),
        }
    }
}

fn floating_preference(item: Setting<'_>) -> Result<FloatingPreference> {
    match item.list()? {
        [] => Ok(FloatingPreference::Floating),
        [entry] if entry.value().as_string() == Some("auto") => Ok(FloatingPreference::Auto),
        [entry] if entry.value().as_bool() == Some(true) => Ok(FloatingPreference::Floating),
        [entry] if entry.value().as_bool() == Some(false) => Ok(FloatingPreference::Tiled),
        _ => Err(item.invalid("expected auto, #true or #false")),
    }
}

impl Windows {
    pub(super) fn decode(&mut self, decoder: &mut Decoder, setting: Setting<'_>) -> Result<()> {
        let nodes = setting.group()?;
        if nodes.is_empty() {
            return Err(setting.invalid("`windows` expects a window setting or a `rule`"));
        }
        let mut prefer_no_csd = None;
        let mut open_floating = None;
        self.rules
            .reserve(nodes.iter().filter(|n| n.name().value() == "rule").count());
        decoder.visit_repeated(nodes, |decoder, item| {
            match item.name() {
                "rule" => {
                    let rule = Rule::decode(decoder, item)?;
                    self.has_opening |= rule.has_opening;
                    if rule.has_style {
                        for selector in rule.matches.iter().chain(&rule.excludes) {
                            self.style_by_title |= selector.title.is_some();
                            self.style_by_app_id |= selector.app_id.is_some();
                        }
                    }
                    self.rules.push(rule);
                }
                "prefer-no-csd" => {
                    if let Some(first) = prefer_no_csd.replace(item.span()) {
                        return Err(duplicate(
                            first,
                            item.span(),
                            "duplicate setting `prefer-no-csd`".into(),
                        ));
                    }
                    self.prefer_no_csd = item.switch()?;
                }
                "open-floating" => {
                    if let Some(first) = open_floating.replace(item.span()) {
                        return Err(duplicate(
                            first,
                            item.span(),
                            "duplicate setting `open-floating`".into(),
                        ));
                    }
                    self.open_floating = floating_preference(item)?;
                }
                _ => return Err(item.unknown()),
            }
            Ok(())
        });
        Ok(())
    }

    pub(crate) fn policy(&self, window: WindowMatch<'_>) -> WindowPolicy {
        let mut policy = WindowPolicy::default();
        policy.border.enabled = window.floating;
        for rule in &self.rules {
            if !rule.has_style || !rule.applies(&window) {
                continue;
            }
            policy.opacity = rule.opacity.unwrap_or(policy.opacity);
            policy.corner_radius = rule.corner_radius.or(policy.corner_radius);
            policy.clip_to_geometry = rule.clip_to_geometry.unwrap_or(policy.clip_to_geometry);
            if let Some(rule) = &rule.border {
                rule.apply(&mut policy.border);
            }
            if let Some(rule) = &rule.focus_ring {
                rule.apply(&mut policy.focus_ring);
            }
            if let Some(rule) = &rule.shadow {
                rule.apply(&mut policy.shadow);
            }
        }
        policy
    }

    pub(crate) fn opening(&self, window: WindowMatch<'_>) -> OpenPolicy {
        let mut open = OpenPolicy {
            floating: self.open_floating,
            ..Default::default()
        };
        for rule in &self.rules {
            if !rule.has_opening || !rule.applies(&window) {
                continue;
            }
            let source = &rule.open;
            if let Some(preference) = source.floating {
                open.floating = preference;
            }
            if source.width.is_some() {
                open.width = source.width;
            }
            if source.height.is_some() {
                open.height = source.height;
            }
            if source.maximized.is_some() {
                open.maximized = source.maximized;
            }
            if source.fullscreen.is_some() {
                open.fullscreen = source.fullscreen;
            }
            if !source.tags.is_empty() {
                open.tags = source.tags.clone();
            }
            if source.workspace.is_some() {
                open.workspace = source.workspace;
            }
            if source.output.is_some() {
                open.output = source.output.clone();
            }
        }
        open
    }

    pub(crate) fn has_opening_rules(&self) -> bool {
        self.has_opening
    }

    pub(crate) fn depends_on_title(&self) -> bool {
        self.style_by_title
    }

    pub(crate) fn depends_on_app_id(&self) -> bool {
        self.style_by_app_id
    }
}

#[derive(Debug, Default, PartialEq)]
struct BorderRule {
    enabled: Option<bool>,
    width: Option<f32>,
    base: Option<Paint>,
    active: Option<Paint>,
    inactive: Option<Paint>,
}

impl BorderRule {
    fn apply(&self, border: &mut Border) {
        border.enabled = self.enabled.unwrap_or(border.enabled);
        border.width = self.width.unwrap_or(border.width);
        border.active = self.active.or(self.base).unwrap_or(border.active);
        border.inactive = self.inactive.or(self.base).unwrap_or(border.inactive);
    }
}

#[derive(Debug, Default, PartialEq)]
struct FocusRingRule {
    enabled: Option<bool>,
    width: Option<f32>,
    active: Option<Paint>,
    inactive_color: Option<WindowColor>,
    urgent: Option<Paint>,
}

impl FocusRingRule {
    fn apply(&self, ring: &mut FocusRing) {
        ring.enabled = self.enabled.unwrap_or(ring.enabled);
        ring.width = self.width.unwrap_or(ring.width);
        ring.active = self.active.unwrap_or(ring.active);
        ring.inactive_color = self.inactive_color.unwrap_or(ring.inactive_color);
        ring.urgent = self.urgent.unwrap_or(ring.urgent);
    }
}

#[derive(Debug, Default, PartialEq)]
pub(super) struct ShadowRule {
    enabled: Option<bool>,
    softness: Option<f32>,
    spread: Option<f32>,
    offset: Option<[f32; 2]>,
    color: Option<WindowColor>,
}

impl ShadowRule {
    pub(super) fn decode(decoder: &mut Decoder, setting: Setting<'_>) -> Result<Self> {
        let nodes = setting.group()?;
        if nodes.is_empty() {
            return Err(setting.invalid("expected a decoration setting"));
        }
        let mut shadow = Self::default();
        let mut enabled = decoration_toggle();
        decoder.visit(nodes, |_, item| {
            match item.name() {
                "on" | "off" => shadow.enabled = enabled(item)?,
                "softness" => shadow.softness = Some(item.number(0.0..=1000.0)? as f32),
                "spread" => shadow.spread = Some(item.number(0.0..=1000.0)? as f32),
                "offset" => shadow.offset = Some(shadow_offset(item)?),
                "color" => shadow.color = Some(item.parse()?),
                _ => return Err(item.unknown()),
            }
            Ok(())
        });
        Ok(shadow)
    }

    pub(super) fn apply(&self, shadow: &mut Shadow) {
        shadow.enabled = self.enabled.unwrap_or(shadow.enabled);
        shadow.softness = self.softness.unwrap_or(shadow.softness);
        shadow.spread = self.spread.unwrap_or(shadow.spread);
        shadow.offset = self.offset.unwrap_or(shadow.offset);
        shadow.color = self.color.unwrap_or(shadow.color);
    }
}

#[derive(Debug, Default, PartialEq)]
struct Rule {
    matches: Vec<Selector>,
    excludes: Vec<Selector>,
    opacity: Option<f32>,
    corner_radius: Option<f32>,
    clip_to_geometry: Option<bool>,
    border: Option<BorderRule>,
    focus_ring: Option<FocusRingRule>,
    shadow: Option<ShadowRule>,
    has_opening: bool,
    has_style: bool,
    // Explicit `auto` clears an inherited preference; omission preserves it.
    open: OpenPolicy<Option<FloatingPreference>>,
}

impl Rule {
    fn applies(&self, window: &WindowMatch<'_>) -> bool {
        let matches = |selector: &Selector| selector.matches(window);
        (self.matches.is_empty() || self.matches.iter().any(matches))
            && !self.excludes.iter().any(matches)
    }

    fn decode(decoder: &mut Decoder, setting: Setting<'_>) -> Result<Self> {
        let mut rule = Self::default();
        let nodes = setting.group()?;
        let mut properties = Vec::new();
        decoder.visit_repeated(nodes, |decoder, item| {
            match item.name() {
                "match" => return add_selector(item, &mut rule.matches),
                "exclude" => return add_selector(item, &mut rule.excludes),
                "open" => rule.has_opening = true,
                _ => rule.has_style = true,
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
                "opacity" => rule.opacity = Some(item.number(0.0..=1.0)? as f32),
                "corner-radius" => rule.corner_radius = Some(item.number(0.0..=1000.0)? as f32),
                "clip-to-geometry" => rule.clip_to_geometry = Some(item.switch()?),
                "border" | "focus-ring" => rule.decoration(decoder, item)?,
                "shadow" => rule.shadow = Some(ShadowRule::decode(decoder, item)?),
                "open" => rule.open(decoder, item)?,
                _ => return Err(item.unknown()),
            }
            Ok(())
        });
        if properties.is_empty() {
            return Err(setting.invalid("`rule` requires a window property"));
        }
        if rule.has_opening
            && rule
                .matches
                .iter()
                .chain(&rule.excludes)
                .any(|s| s.floating.is_some())
        {
            return Err(setting.invalid("`floating` and `tiled` selectors require an already placed window; split appearance and `open` into separate rules"));
        }
        Ok(rule)
    }

    fn open(&mut self, decoder: &mut Decoder, setting: Setting<'_>) -> Result<()> {
        let nodes = setting.group()?;
        if nodes.is_empty() {
            return Err(setting.invalid("expected an opening setting"));
        }
        decoder.visit(nodes, |_, item| {
            match item.name() {
                "floating" => {
                    self.open.floating = Some(floating_preference(item)?);
                }
                "maximized" => self.open.maximized = Some(item.switch()?),
                "fullscreen" => self.open.fullscreen = Some(item.switch()?),
                "width" | "height" => {
                    let pixels = item.integer(100_000u32)?;
                    if pixels == 0 {
                        return Err(item.invalid("opening size must be positive"));
                    }
                    if item.name() == "width" {
                        self.open.width = Some(pixels);
                    } else {
                        self.open.height = Some(pixels);
                    }
                }
                "workspace" => {
                    let value = item.integer(usize::MAX as u64)? as usize;
                    self.open.workspace = Some(
                        std::num::NonZeroUsize::new(value)
                            .ok_or_else(|| item.invalid("workspace must be at least 1"))?,
                    );
                }
                "output" => {
                    let name = item.text()?;
                    if name.is_empty() {
                        return Err(item.invalid("expected a connector name"));
                    }
                    self.open.output = Some(name.to_owned());
                }
                "tags" => {
                    let mut tags = Vec::new();
                    for word in item.words()? {
                        let tag = word?.parse().map_err(|msg| error(item.span(), msg))?;
                        if tags.len() == 64 {
                            return Err(item.invalid("expected at most 64 opening tags"));
                        }
                        if tags.contains(&tag) || self.open.tags.contains(&tag) {
                            return Err(item.invalid("duplicate opening tag"));
                        }
                        tags.push(tag);
                    }
                    if tags.is_empty() {
                        return Err(item.invalid("expected at least one tag"));
                    }
                    self.open.tags.extend(tags);
                }
                _ => return Err(item.unknown()),
            }
            Ok(())
        });
        Ok(())
    }

    fn decoration(&mut self, decoder: &mut Decoder, setting: Setting<'_>) -> Result<()> {
        let nodes = setting.group()?;
        if nodes.is_empty() {
            return Err(setting.invalid("expected a decoration setting"));
        }
        let mut enabled = decoration_toggle();
        let length = |item: Setting<'_>| item.number(0.0..=1000.0).map(|v| Some(v as f32));
        match setting.name() {
            "border" => {
                let border = self.border.insert(BorderRule::default());
                decoder.visit(nodes, |_, item| {
                    match item.name() {
                        "on" | "off" => border.enabled = enabled(item)?,
                        "width" => border.width = length(item)?,
                        "color" => Paint::fallback(&mut border.base, item)?,
                        "gradient" => border.base = Some(Paint::gradient(item)?),
                        "active-color" => Paint::fallback(&mut border.active, item)?,
                        "active-gradient" => border.active = Some(Paint::gradient(item)?),
                        "inactive-color" => Paint::fallback(&mut border.inactive, item)?,
                        "inactive-gradient" => border.inactive = Some(Paint::gradient(item)?),
                        _ => return Err(item.unknown()),
                    }
                    Ok(())
                });
            }
            "focus-ring" => {
                let ring = self.focus_ring.insert(FocusRingRule::default());
                decoder.visit(nodes, |_, item| {
                    match item.name() {
                        "on" | "off" => ring.enabled = enabled(item)?,
                        "width" => ring.width = length(item)?,
                        "active-color" => Paint::fallback(&mut ring.active, item)?,
                        "active-gradient" => ring.active = Some(Paint::gradient(item)?),
                        "inactive-color" => ring.inactive_color = Some(item.parse()?),
                        "urgent-color" => Paint::fallback(&mut ring.urgent, item)?,
                        "urgent-gradient" => ring.urgent = Some(Paint::gradient(item)?),
                        _ => return Err(item.unknown()),
                    }
                    Ok(())
                });
            }
            _ => return Err(setting.unknown()),
        }
        Ok(())
    }
}

fn decoration_toggle() -> impl FnMut(Setting<'_>) -> Result<Option<bool>> {
    let mut toggle = None;
    move |item| {
        if let Some(first) = toggle.replace(item.span()) {
            return Err(duplicate(
                first,
                item.span(),
                "conflicting settings `on` and `off`".into(),
            ));
        }
        item.flag()?;
        Ok(Some(item.name() == "on"))
    }
}

fn shadow_offset(setting: Setting<'_>) -> Result<[f32; 2]> {
    let (mut x, mut y) = (None, None);
    setting.properties(|key, span, entry| {
        let coordinate = match key {
            "x" => &mut x,
            "y" => &mut y,
            _ => return Err(error(span, "expected an offset property x or y")),
        };
        let value = super::decode::number(entry)?;
        if !(-1000.0..=1000.0).contains(&value) {
            return Err(error(
                entry.span(),
                format!("`{key}` must be between -1000 and 1000"),
            ));
        }
        *coordinate = Some(value as f32);
        Ok(())
    })?;
    let missing = |key: &str| error(setting.span(), format!("missing offset property `{key}`"));
    Ok([
        x.ok_or_else(|| missing("x"))?,
        y.ok_or_else(|| missing("y"))?,
    ])
}

#[derive(Debug, Default, PartialEq)]
struct Selector {
    app_id: Option<Pattern>,
    title: Option<Pattern>,
    floating: Option<bool>,
    tag: Option<Tag>,
}

impl Selector {
    fn matches(&self, window: &WindowMatch<'_>) -> bool {
        self.floating.is_none_or(|f| f == window.floating)
            && self.tag.as_ref().is_none_or(|t| window.tags.contains(t))
            && self
                .app_id
                .as_ref()
                .is_none_or(|p| p.matches(window.app_id))
            && self.title.as_ref().is_none_or(|p| p.matches(window.title))
    }
}

fn add_selector(setting: Setting<'_>, selectors: &mut Vec<Selector>) -> Result<()> {
    let mut selector = Selector::default();
    setting.properties(|key, span, entry| {
        match key {
            "app-id" => selector.app_id = Some(Pattern::compile(entry)?),
            "title" => selector.title = Some(Pattern::compile(entry)?),
            "floating" | "tiled" => {
                let value = entry
                    .value()
                    .as_bool()
                    .ok_or_else(|| error(entry.span(), "expected #true or #false"))?;
                let floating = if key == "floating" { value } else { !value };
                if selector.floating.is_some_and(|f| f != floating) {
                    return Err(error(span, "conflicting `floating` and `tiled` conditions"));
                }
                selector.floating = Some(floating);
            }
            "tag" => {
                selector.tag = Some(
                    string(entry)?
                        .parse()
                        .map_err(|msg| error(entry.span(), msg))?,
                );
            }
            _ => return Err(error(span, format!("unknown window selector `{key}`"))),
        }
        Ok(())
    })?;
    if selector == Selector::default() {
        return Err(setting.invalid("expected at least one window selector property"));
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
    use super::{Border, FocusRing, Paint, Shadow, WindowColor, WindowMatch, WindowPolicy};
    use crate::config::Config;

    #[test]
    fn metadata_dependency_flags_follow_selector_fields() {
        let empty = Config::parse("windows { prefer-no-csd; }".into())
            .unwrap()
            .windows;
        assert!(!empty.depends_on_title());
        assert!(!empty.depends_on_app_id());

        let opening = Config::for_test(
            r#"windows {
            rule { match title=terminal; exclude app-id=launcher; open { width 320; } }
        }"#,
        )
        .windows;
        assert!(!opening.depends_on_title());
        assert!(!opening.depends_on_app_id());
        assert_eq!(
            opening
                .opening(WindowMatch {
                    title: Some("terminal"),
                    ..Default::default()
                })
                .width,
            Some(320)
        );

        let windows = Config::parse(
            r#"windows {
                rule { match title=terminal; opacity 0; }
                rule { exclude app-id=launcher; open { height 240; }; opacity 0.5; }
                rule { match tag=overlay; opacity 0.25; }
            }"#
            .into(),
        )
        .unwrap()
        .windows;
        assert!(windows.depends_on_title());
        assert!(windows.depends_on_app_id());
    }

    #[test]
    fn tags_without_matching_rules_do_not_change_opacity() {
        let windows = Config::parse(String::new()).unwrap().windows;
        let tagged = WindowMatch {
            tags: &["transparent".parse().unwrap()],
            ..Default::default()
        };
        assert_eq!(
            windows.policy(tagged).opacity,
            windows.policy(WindowMatch::default()).opacity
        );
    }

    #[test]
    fn last_matching_rule_wins_unless_excluded() {
        let windows = Config::parse(
            r#"windows {
                rule { opacity 1; }
                rule { exclude tag=opaque; opacity 0; }
                rule {
                    match tag="transparent"
                    match tag="soft focus"
                    exclude tag=active
                    exclude tag=opaque
                    opacity 0.12
                }
                rule { match tag=override; opacity 1; }
            }"#
            .into(),
        )
        .unwrap()
        .windows;
        let tag = |name: &str| name.parse().unwrap();
        let opacity = |tags: &[super::Tag]| {
            windows
                .policy(WindowMatch {
                    tags,
                    ..Default::default()
                })
                .opacity
        };
        assert_eq!(opacity(&[]), 0.0);
        assert_eq!(opacity(&[tag("Transparent")]), 0.0);
        assert_eq!(opacity(&[tag("transparent")]), 0.12);
        assert_eq!(opacity(&["other", "soft focus"].map(tag)), 0.12);
        assert_eq!(opacity(&["transparent", "active"].map(tag)), 0.0);
        assert_eq!(opacity(&["opaque", "transparent"].map(tag)), 1.0);
        assert_eq!(opacity(&["override", "transparent"].map(tag)), 1.0);
    }

    #[test]
    fn selector_properties_are_conjunctive_and_excludes_veto_alternatives() {
        let windows = Config::parse(
            r#"windows {
                rule { match tiled=#true; opacity 0.8; }
                rule {
                    match app-id="^firefox$" title="Picture|Video" floating=#true tag=soft
                    match app-id="^editor$" floating=#false
                    exclude title="Private" tiled=#false
                    opacity 0.5
                }
            }"#
            .into(),
        )
        .unwrap()
        .windows;
        let window = WindowMatch {
            app_id: Some("firefox"),
            title: Some("A Video"),
            floating: true,
            tags: &["soft".parse().unwrap()],
        };
        assert_eq!(windows.policy(window).opacity, 0.5);
        let opacity = |app_id, title, floating, tags| {
            windows
                .policy(WindowMatch {
                    app_id,
                    title,
                    floating,
                    tags,
                })
                .opacity
        };
        let WindowMatch {
            app_id,
            title,
            tags,
            ..
        } = window;
        assert_eq!(opacity(Some("firefox-beta"), title, true, tags), 1.0);
        assert_eq!(opacity(app_id, Some("Audio"), true, tags), 1.0);
        assert_eq!(opacity(app_id, title, false, tags), 0.8);
        assert_eq!(opacity(app_id, title, true, &[]), 1.0);
        assert_eq!(opacity(app_id, Some("Private Picture"), true, tags), 1.0);
        assert_eq!(opacity(Some("editor"), Some("Private"), false, &[]), 0.5);
    }

    #[test]
    fn missing_metadata_is_not_an_empty_string() {
        let windows = Config::parse(
            r#"windows { rule { match app-id=".*" title="^$"; opacity 0; } }"#.into(),
        )
        .unwrap()
        .windows;
        let opacity = |app_id, title| {
            windows
                .policy(WindowMatch {
                    app_id,
                    title,
                    ..Default::default()
                })
                .opacity
        };
        assert_eq!(opacity(None, Some("")), 1.0);
        assert_eq!(opacity(Some("app"), None), 1.0);
        assert_eq!(opacity(Some("app"), Some("")), 0.0);
    }

    #[test]
    fn decoration_preference_does_not_require_a_rule() {
        let windows = Config::parse("windows { prefer-no-csd; }".into())
            .unwrap()
            .windows;
        assert!(windows.prefer_no_csd);
        assert_eq!(windows.policy(WindowMatch::default()).opacity, 1.0);
    }

    #[test]
    fn later_matching_rules_override_only_their_explicit_properties() {
        let windows = Config::parse(
            r#"windows {
                prefer-no-csd
                rule { opacity 0.5; corner-radius 4.5; clip-to-geometry; }
                rule { match tag=unclip; clip-to-geometry #false; }
                rule { match floating=#true; corner-radius 8; border { on; } }
                rule { match tag=clear; corner-radius 0; border { off; } }
                rule { match tag=soft; opacity 0.12; }
            }"#
            .into(),
        )
        .unwrap()
        .windows;
        let tiled = WindowMatch::default();
        let base = WindowPolicy {
            opacity: 0.5,
            corner_radius: Some(4.5),
            clip_to_geometry: true,
            ..WindowPolicy::default()
        };
        assert_eq!(windows.policy(tiled), base);
        assert!(
            !windows
                .policy(WindowMatch {
                    tags: &["unclip".parse().unwrap()],
                    ..tiled
                })
                .clip_to_geometry
        );
        let floating = WindowMatch {
            floating: true,
            ..tiled
        };
        assert_eq!(
            windows.policy(floating),
            WindowPolicy {
                corner_radius: Some(8.0),
                border: Border {
                    enabled: true,
                    ..base.border
                },
                ..base
            }
        );
        let tagged = WindowMatch {
            tags: &["soft".parse().unwrap(), "clear".parse().unwrap()],
            ..floating
        };
        assert_eq!(
            windows.policy(tagged),
            WindowPolicy {
                opacity: 0.12,
                corner_radius: Some(0.0),
                ..base
            }
        );
    }

    #[test]
    fn border_toggle_preserves_the_original_style_and_leaves_focus_ring_off() {
        let windows =
            Config::parse("windows { rule { match floating=#true; border { on; } } }".into())
                .unwrap()
                .windows;
        let tiled = windows.policy(WindowMatch::default());
        assert!(!tiled.border.enabled && !tiled.focus_ring.enabled);
        let floating = windows.policy(WindowMatch {
            floating: true,
            ..Default::default()
        });
        assert!(floating.border.enabled && !floating.focus_ring.enabled);
        assert_eq!(floating.border.width, 2.0);
        assert_eq!(floating.border.active, tiled.border.active);
        assert_eq!(floating.border.inactive, tiled.border.inactive);
    }

    #[test]
    fn decoration_overrides_preserve_other_fields_even_across_toggles() {
        let windows = Config::parse(
            r##"windows {
                rule {
                    border { on; width 3; color "#00ff0080"; }
                    focus-ring {
                        on
                        width 4.5
                        active-color "#112233"
                        inactive-color "#AABBCC"
                        urgent-color "#FF0000"
                    }
                }
                rule {
                    match floating=#true
                    border { width 1.5; }
                    focus-ring { off; active-color "#0000FF"; }
                }
                rule { match tag=highlight; focus-ring { on; } }
            }"##
            .into(),
        )
        .unwrap()
        .windows;
        let tiled = windows.policy(WindowMatch::default());
        let alpha = 128.0 / 255.0;
        assert_eq!(
            tiled,
            WindowPolicy {
                border: Border {
                    enabled: true,
                    width: 3.0,
                    active: Paint::Solid(WindowColor([0.0, 1.0, 0.0, alpha])),
                    inactive: Paint::Solid(WindowColor([0.0, 1.0, 0.0, alpha])),
                },
                focus_ring: FocusRing {
                    enabled: true,
                    width: 4.5,
                    active: Paint::Solid(WindowColor([17.0 / 255.0, 34.0 / 255.0, 0.2, 1.0])),
                    inactive_color: WindowColor([170.0 / 255.0, 187.0 / 255.0, 0.8, 1.0]),
                    urgent: Paint::Solid(WindowColor([1.0, 0.0, 0.0, 1.0])),
                },
                ..WindowPolicy::default()
            }
        );
        let floating = WindowMatch {
            floating: true,
            ..Default::default()
        };
        let disabled = windows.policy(floating);
        assert_eq!(
            disabled,
            WindowPolicy {
                border: Border {
                    width: 1.5,
                    ..tiled.border
                },
                focus_ring: FocusRing {
                    enabled: false,
                    active: Paint::Solid(WindowColor([0.0, 0.0, 1.0, 1.0])),
                    ..tiled.focus_ring
                },
                ..tiled
            }
        );
        assert_eq!(
            windows.policy(WindowMatch {
                tags: &["highlight".parse().unwrap()],
                ..floating
            }),
            WindowPolicy {
                focus_ring: FocusRing {
                    enabled: true,
                    ..disabled.focus_ring
                },
                ..disabled
            }
        );
    }

    #[test]
    fn shadow_overrides_preserve_style_and_offset_across_toggles() {
        let windows = Config::parse(
            r##"windows {
                rule { shadow { on; } }
                rule {
                    match floating=#true
                    shadow { off; offset y=3 x=-2.5; softness 7; spread 1.5; color "#FF000040"; }
                }
                rule {
                    match tag=sharp
                    shadow { on; softness 0; }
                    border { width 0; }
                    focus-ring { width 0; }
                }
            }"##
            .into(),
        )
        .unwrap()
        .windows;
        let tiled = windows.policy(WindowMatch::default());
        assert!(!WindowPolicy::default().shadow.enabled);
        assert!(tiled.shadow.enabled);
        assert_eq!(
            tiled.shadow,
            Shadow {
                enabled: true,
                ..Shadow::default()
            }
        );
        let floating = WindowMatch {
            floating: true,
            ..Default::default()
        };
        let disabled = windows.policy(floating);
        assert_eq!(
            disabled,
            WindowPolicy {
                shadow: Shadow {
                    enabled: false,
                    softness: 7.0,
                    spread: 1.5,
                    offset: [-2.5, 3.0],
                    color: WindowColor([1.0, 0.0, 0.0, 64.0 / 255.0])
                },
                border: Border {
                    enabled: true,
                    ..tiled.border
                },
                ..tiled
            }
        );
        assert_eq!(
            windows.policy(WindowMatch {
                tags: &["sharp".parse().unwrap()],
                ..floating
            }),
            WindowPolicy {
                shadow: Shadow {
                    enabled: true,
                    softness: 0.0,
                    ..disabled.shadow
                },
                border: Border {
                    width: 0.0,
                    ..disabled.border
                },
                focus_ring: FocusRing {
                    width: 0.0,
                    ..disabled.focus_ring
                },
                ..disabled
            }
        );
    }

    #[test]
    fn tag_limit_counts_utf8_bytes() {
        let tag = "é".repeat(64);
        let config = |tag: &str| {
            Config::parse(format!(
                r#"windows {{ rule {{ match tag="{tag}"; opacity 0; }} }}"#
            ))
        };
        assert!(config(&format!("{tag}a")).is_err());
        assert_eq!(
            config(&tag)
                .unwrap()
                .windows
                .policy(WindowMatch {
                    tags: &[tag.parse().unwrap()],
                    ..Default::default()
                })
                .opacity,
            0.0
        );
    }

    #[test]
    fn duplicate_properties_identify_both_declarations() {
        for (name, property) in [
            ("opacity", "opacity 1"),
            ("corner-radius", "corner-radius 4"),
            ("clip-to-geometry", "clip-to-geometry"),
            ("border", "border { on; }"),
            ("focus-ring", "focus-ring { off; }"),
            ("shadow", "shadow { on; }"),
        ] {
            let source = format!("windows {{ rule {{ {property}; match tag=a; {property}; }} }}");
            let message = Config::parse(source).unwrap_err().render();
            assert!(
                message.contains(&format!("duplicate setting `{name}`")),
                "{message}"
            );
            assert!(message.contains("first definition"), "{message}");
            assert!(message.contains("conflicting definition"), "{message}");
        }
    }

    #[test]
    fn decoration_duplicates_identify_both_declarations() {
        for body in [
            "border { on; off; }",
            "border { width 1; width 2; }",
            r##"border { color "#112233"; color "#334455"; }"##,
            "focus-ring { off; on; }",
            "focus-ring { on; on; }",
            "shadow { on; off; }",
            "shadow { softness 4; softness 8; }",
            "shadow { offset x=0 y=4 x=1; }",
            "shadow { offset x=0 y=4; offset x=1 y=2; }",
            r##"focus-ring { urgent-color "#112233"; urgent-color "#334455"; }"##,
        ] {
            let source = format!("windows {{ rule {{ {body} }} }}");
            let message = Config::parse(source).unwrap_err().render();
            assert!(message.contains("first definition"), "{message}");
            assert!(message.contains("conflicting definition"), "{message}");
        }
    }

    #[test]
    fn opening_settings_merge_in_rule_order() {
        let windows = Config::parse(
            r#"windows {
                rule { match app-id="^term$"; open { floating #true; width 800; tags "one" "two"; workspace 2; } }
                rule { match app-id="^term$"; open { height 600; floating #false; output "DP-1"; } }
            }"#.into(),
        )
        .unwrap()
        .windows;
        let open = windows.opening(WindowMatch {
            app_id: Some("term"),
            ..Default::default()
        });
        assert_eq!(open.floating, super::FloatingPreference::Tiled);
        assert_eq!(open.width, Some(800));
        assert_eq!(open.height, Some(600));
        assert_eq!(
            open.tags,
            vec!["one".parse().unwrap(), "two".parse().unwrap()]
        );
        assert_eq!(open.workspace.map(|n| n.get()), Some(2));
        assert_eq!(open.output.as_deref(), Some("DP-1"));
    }

    #[test]
    fn fullscreen_squares_default_corners_but_preserves_an_explicit_radius() {
        use crate::protocol::test_support::Server;
        use wayland_client::protocol::wl_compositor::WlCompositor;
        use wayland_protocols::xdg::shell::client::xdg_wm_base::XdgWmBase;

        let (mut server, mut peer, _) = Server::new();
        server.nagi.scene.windows.rules =
            Config::for_test(r#"windows { rule { match title=rounded; corner-radius 4; }; }"#)
                .windows;
        let q = peer.queue.handle();
        let root = peer.bind::<WlCompositor>().create_surface(&q, ());
        let xdg = peer.bind::<XdgWmBase>().get_xdg_surface(&root, &q, ());
        let top = xdg.get_toplevel(&q, ());
        root.commit();
        peer.sync(&mut server);
        root.attach(Some(&peer.buffer()), 0, 0);
        root.commit();
        peer.sync(&mut server);
        let id = server.nagi.focused_window().unwrap();
        let radius = |server: &Server| server.nagi.scene.windows.status(id).corner_radius;
        top.set_fullscreen(None);
        peer.sync(&mut server);
        assert_eq!(radius(&server), 0.);
        top.set_title("rounded".into());
        peer.sync(&mut server);
        assert_eq!(radius(&server), 4.);
        top.set_title("plain".into());
        peer.sync(&mut server);
        assert_eq!(radius(&server), 0.);
        top.unset_fullscreen();
        peer.sync(&mut server);
        assert_eq!(radius(&server), 4.);
    }

    #[test]
    fn metadata_rules_update_hidden_windows_without_reapplying_opening_size() {
        use crate::{
            layout::{Resize, Step, WorkspaceTarget},
            protocol::test_support::Server,
        };
        use wayland_client::protocol::wl_compositor::WlCompositor;
        use wayland_protocols::xdg::shell::client::xdg_wm_base::XdgWmBase;
        let (mut server, mut peer, _) = Server::new();
        server.nagi.scene.windows.rules = Config::for_test(
            r#"windows {
            rule { match title=wide; open { width 350; }; opacity 0.5; }
            rule { match app-id=editor; exclude title=wide; opacity 0.75; }
        }"#,
        )
        .windows;
        let q = peer.queue.handle();
        let root = peer.bind::<WlCompositor>().create_surface(&q, ());
        let xdg = peer.bind::<XdgWmBase>().get_xdg_surface(&root, &q, ());
        let top = xdg.get_toplevel(&q, ());
        top.set_title("wide".into());
        root.commit();
        peer.sync(&mut server);
        root.attach(Some(&peer.buffer()), 0, 0);
        root.commit();
        peer.sync(&mut server);
        let id = server.nagi.focused_window().unwrap();
        assert_eq!(server.nagi.scene.layout.target_size(id).unwrap().w, 350);
        assert_eq!(server.nagi.scene.windows.render_window(id).1.opacity, 0.5);
        assert!(
            server
                .nagi
                .scene
                .layout
                .resize_focused(Resize::width_px(420))
        );
        assert!(
            server
                .nagi
                .scene
                .layout
                .switch_workspace(WorkspaceTarget::Relative(Step::Next), None)
        );
        top.set_title("normal".into());
        peer.sync(&mut server);
        assert_eq!(server.nagi.scene.windows.render_window(id).1.opacity, 1.0);
        top.set_app_id("editor".into());
        peer.sync(&mut server);
        assert_eq!(server.nagi.scene.windows.render_window(id).1.opacity, 0.75);
        assert!(
            server
                .nagi
                .scene
                .layout
                .switch_workspace(WorkspaceTarget::Relative(Step::Prev), None)
        );
        top.set_title("wide".into());
        peer.sync(&mut server);
        assert_eq!(server.nagi.scene.layout.target_size(id).unwrap().w, 420);
        assert_eq!(server.nagi.scene.windows.render_window(id).1.opacity, 0.5);
    }

    #[test]
    fn opening_width_survives_mapping_but_not_a_later_user_resize() {
        use crate::{layout::Resize, protocol::test_support::Server};
        let (mut server, mut app, _) = Server::new();
        server.nagi.scene.windows.rules =
            Config::parse("windows { rule { open { width 310; } } }".into())
                .unwrap()
                .windows;
        let surface = app.editor(&mut server);
        let layout = &mut server.nagi.scene.layout;
        let id = layout.focused_window().unwrap();
        assert_eq!(layout.target_size(id).unwrap().w, 310);
        assert!(layout.resize_focused(Resize::width_px(420)));
        surface.commit();
        app.sync(&mut server);
        assert_eq!(server.nagi.scene.layout.target_size(id).unwrap().w, 420);
    }

    #[test]
    fn rejects_invalid_window_rules() {
        for body in [
            "",
            "unknown",
            "prefer-no-csd 1;",
            "prefer-no-csd; prefer-no-csd;",
            "open-floating 1;",
            "open-floating; open-floating #false;",
            "rule { open { floating tile; } }",
            "rule { match floating=#true; open { width 800; } }",
            "rule { open { floating; }; exclude tiled=#true; }",
            "rule { prefer-no-csd; opacity 1; }",
            "rule {}",
            "rule bad { opacity 1; }",
            "rule { open { width 0; } }",
            "rule { open { width 10; width 20; } }",
            "rule { open { height 0; } }",
            "rule { open { workspace 0; } }",
            "rule { open { tags a a; } }",
            "rule { match tag=a; }",
            "rule { opacity 1; opacity 0; }",
            "rule { corner-radius 1; corner-radius 0; }",
            "rule { corner-radius -0.1; }",
            "rule { corner-radius 1000.1; }",
            "rule { corner-radius #nan; }",
            "rule { corner-radius #inf; }",
            "rule { clip-to-geometry; clip-to-geometry; }",
            "rule { border; }",
            "rule { border on; }",
            "rule { border { on; on; } }",
            "rule { border { on #true; } }",
            "rule { border { width -0.1; } }",
            "rule { border { width #nan; } }",
            "rule { focus-ring {} }",
            "rule { focus-ring { width -1; } }",
            "rule { focus-ring { width 1000.1; } }",
            "rule { focus-ring { width #inf; } }",
            "rule { border { color 42; } }",
            r##"rule { border { color "112233"; } }"##,
            r##"rule { border { color "#+11223"; } }"##,
            r##"rule { border { color "#12345"; } }"##,
            r##"rule { focus-ring { color "#112233"; } }"##,
            r##"rule { focus-ring { inactive-color "#112233gg"; } }"##,
            r##"rule { focus-ring { active-color "#1122330"; } }"##,
            "rule { border { off; }; border { on; } }",
            "rule { shadow {} }",
            "rule { shadow { width 2; } }",
            "rule { shadow { softness -1; } }",
            "rule { shadow { spread 1000.1; } }",
            "rule { shadow { spread #nan; } }",
            "rule { shadow { offset 1 2; } }",
            "rule { shadow { offset x=1; } }",
            "rule { shadow { offset y=2; } }",
            "rule { shadow { offset x=1 y=2 z=3; } }",
            "rule { shadow { offset x=#true y=2; } }",
            "rule { shadow { offset x=#nan y=2; } }",
            "rule { shadow { offset x=0 y=-1000.1; } }",
            r##"rule { shadow { color "#1234567g"; } }"##,
            "rule { opacity 1; unknown; }",
            "rule { opacity 1 0; }",
            "rule { opacity -0.01; }",
            "rule { opacity 1.00000001; }",
            "rule { opacity #nan; }",
            "rule { opacity #inf; }",
            "rule { opacity #true; }",
            "rule { opacity 1 { unknown; } }",
            "rule { opacity 1; match; }",
            "rule { opacity 1; exclude a; }",
            "rule { opacity 1; match unknown=a; }",
            "rule { opacity 1; match app-id=42; }",
            "rule { opacity 1; exclude title=#true; }",
            r#"rule { opacity 1; match app-id="["; }"#,
            r#"rule { opacity 1; exclude title="("; }"#,
            "rule { opacity 1; match floating=1; }",
            "rule { opacity 1; match tiled=yes; }",
            "rule { opacity 1; match tiled=#true floating=#true; }",
            "rule { opacity 1; match app-id=a app-id=b; }",
            "rule { opacity 1; exclude title=a title=b; }",
            "rule { opacity 1; match floating=#true floating=#false; }",
            "rule { opacity 1; match title=a tag=b; match tag=b title=a; }",
            "rule { opacity 1; match tag=a tag=b; }",
            "rule { opacity 1; exclude tag=a; exclude tag=a; }",
            "rule { opacity 1; match tag=42; }",
            r#"rule { opacity 1; match tag=""; }"#,
            r#"rule { opacity 1; match tag=" a"; }"#,
            r#"rule { opacity 1; exclude tag="a "; }"#,
            r#"rule { opacity 1; match tag="a\tb"; }"#,
        ] {
            let source = format!("windows {{ {body} }}");
            assert!(Config::parse(source).is_err(), "{body}");
        }
    }
}
