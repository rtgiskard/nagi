use miette::{IntoDiagnostic, Result};
use regex_automata::{
    Input,
    dfa::{Automaton, StartKind, dense},
    nfa::thompson,
};

use super::decode::{Decoder, Setting, duplicate, error, string};
use crate::window::Tag;

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Windows {
    pub prefer_no_csd: bool,
    rules: Vec<Rule>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct WindowMatch<'a> {
    pub app_id: Option<&'a str>,
    pub title: Option<&'a str>,
    pub floating: bool,
    pub tags: &'a [Tag],
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct WindowPolicy {
    pub opacity: f32,
    pub corner_radius: f32,
    pub clip_to_geometry: bool,
    pub border: bool,
}

impl Windows {
    pub(super) fn decode(&mut self, decoder: &mut Decoder, setting: Setting<'_>) -> Result<()> {
        let nodes = setting.group()?;
        if nodes.is_empty() {
            return Err(setting.invalid("`windows` expects `prefer-no-csd` or a `rule`"));
        }
        let mut prefer_no_csd = None;
        self.rules
            .reserve(nodes.iter().filter(|n| n.name().value() == "rule").count());
        for node in nodes {
            let result = Setting::new(node).and_then(|item| {
                match item.name() {
                    "rule" => self.rules.push(Rule::decode(decoder, item)?),
                    "prefer-no-csd" => {
                        if let Some(first) = prefer_no_csd {
                            return Err(duplicate(
                                first,
                                item.span(),
                                "duplicate setting `prefer-no-csd`".into(),
                            ));
                        }
                        prefer_no_csd = Some(item.span());
                        self.prefer_no_csd = item.flag()?;
                    }
                    _ => return Err(item.unknown()),
                }
                Ok(())
            });
            if let Err(err) = result {
                decoder.report(err);
            }
        }
        Ok(())
    }

    pub(crate) fn policy(&self, window: WindowMatch<'_>) -> WindowPolicy {
        let mut policy = WindowPolicy {
            opacity: 1.0,
            corner_radius: 0.0,
            clip_to_geometry: false,
            border: false,
        };
        for rule in &self.rules {
            if !rule.applies(&window) {
                continue;
            }
            policy.opacity = rule.opacity.unwrap_or(policy.opacity);
            policy.corner_radius = rule.corner_radius.unwrap_or(policy.corner_radius);
            policy.clip_to_geometry |= rule.clip_to_geometry;
            policy.border = rule.border.unwrap_or(policy.border);
        }
        policy
    }
}

#[derive(Debug, Default, PartialEq)]
struct Rule {
    matches: Vec<Selector>,
    excludes: Vec<Selector>,
    opacity: Option<f32>,
    corner_radius: Option<f32>,
    clip_to_geometry: bool,
    border: Option<bool>,
}

impl Rule {
    fn applies(&self, window: &WindowMatch<'_>) -> bool {
        let matches = |selector: &Selector| selector.matches(window);
        (self.matches.is_empty() || self.matches.iter().any(matches))
            && !self.excludes.iter().any(matches)
    }

    fn decode(decoder: &mut Decoder, setting: Setting<'_>) -> Result<Self> {
        let mut rule = Self::default();
        let mut has_property = false;
        let nodes = setting.group()?;
        for (i, node) in nodes.iter().enumerate() {
            let result = Setting::new(node).and_then(|item| {
                match item.name() {
                    "match" => return add_selector(item, &mut rule.matches),
                    "exclude" => return add_selector(item, &mut rule.excludes),
                    _ => has_property = true,
                }
                if let Some(first) = nodes[..i].iter().find(|n| n.name().value() == item.name()) {
                    return Err(duplicate(
                        first.name().span(),
                        item.span(),
                        format!("duplicate setting `{}`", item.name()),
                    ));
                }
                match item.name() {
                    "opacity" => rule.opacity = Some(item.number(0.0..=1.0)? as f32),
                    "corner-radius" => rule.corner_radius = Some(item.number(0.0..=1000.0)? as f32),
                    "clip-to-geometry" => rule.clip_to_geometry = item.flag()?,
                    "border" => rule.border = Some(border(item)?),
                    _ => return Err(item.unknown()),
                }
                Ok(())
            });
            if let Err(err) = result {
                decoder.report(err);
            }
        }
        if !has_property {
            return Err(setting.invalid("`rule` requires a window property"));
        }
        Ok(rule)
    }
}

fn border(setting: Setting<'_>) -> Result<bool> {
    let [node] = setting.group()? else {
        return Err(setting.invalid("`border` expects exactly one `on` or `off` flag"));
    };
    let flag = Setting::new(node)?;
    flag.flag()?;
    match flag.name() {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err(flag.unknown()),
    }
}

#[derive(Debug, Default, PartialEq)]
struct Selector {
    app_id: Option<Box<Pattern>>,
    title: Option<Box<Pattern>>,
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
    fn compile(entry: &kdl::KdlEntry) -> Result<Box<Self>> {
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
        Ok(Box::new(Self {
            source: source.into(),
            dfa,
        }))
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

#[cfg(test)]
mod tests {
    use super::{WindowMatch, WindowPolicy};
    use crate::config::Config;

    #[test]
    fn last_matching_rule_wins_unless_excluded() {
        let windows = Config::parse(
            r#"windows {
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
            corner_radius: 4.5,
            clip_to_geometry: true,
            border: false,
        };
        assert_eq!(windows.policy(tiled), base);
        let floating = WindowMatch {
            floating: true,
            ..tiled
        };
        assert_eq!(
            windows.policy(floating),
            WindowPolicy {
                corner_radius: 8.0,
                border: true,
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
                corner_radius: 0.0,
                ..base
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
    fn rejects_invalid_window_rules() {
        for body in [
            "",
            "unknown",
            "prefer-no-csd #true;",
            "prefer-no-csd; prefer-no-csd;",
            "rule { prefer-no-csd; opacity 1; }",
            "rule {}",
            "rule bad { opacity 1; }",
            "rule { match tag=a; }",
            "rule { opacity 1; opacity 0; }",
            "rule { corner-radius 1; corner-radius 0; }",
            "rule { corner-radius -0.1; }",
            "rule { corner-radius 1000.1; }",
            "rule { corner-radius #nan; }",
            "rule { corner-radius #inf; }",
            "rule { clip-to-geometry; clip-to-geometry; }",
            "rule { clip-to-geometry #false; }",
            "rule { border; }",
            "rule { border on; }",
            "rule { border { on; off; } }",
            "rule { border { on; on; } }",
            "rule { border { on #true; } }",
            "rule { border { width 2; } }",
            "rule { border { off; }; border { on; } }",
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
