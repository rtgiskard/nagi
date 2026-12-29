use miette::Result;

use super::decode::{Decoder, Setting, duplicate, error, string};

use crate::window::Tag;

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Windows(Vec<Rule>);

impl Windows {
    pub(super) fn decode(&mut self, decoder: &mut Decoder, setting: Setting<'_>) -> Result<()> {
        let nodes = setting.group()?;
        if nodes.is_empty() {
            return Err(setting.invalid("`windows` expects at least one `rule`"));
        }
        self.0.reserve(nodes.len());
        for node in nodes {
            match Setting::new(node).and_then(|setting| Rule::decode(decoder, setting)) {
                Ok(rule) => self.0.push(rule),
                Err(err) => decoder.report(err),
            }
        }
        Ok(())
    }

    pub(crate) fn opacity(&self, tags: &[Tag]) -> f32 {
        self.0
            .iter()
            .rfind(|rule| rule.applies(tags))
            .map_or(1.0, |rule| rule.opacity)
    }
}

#[derive(Debug, PartialEq)]
struct Rule {
    matches: Vec<Tag>,
    excludes: Vec<Tag>,
    opacity: f32,
}

impl Rule {
    fn applies(&self, tags: &[Tag]) -> bool {
        let has_tag = |tag: &Tag| tags.contains(tag);
        (self.matches.is_empty() || self.matches.iter().any(has_tag))
            && !self.excludes.iter().any(has_tag)
    }

    fn decode(decoder: &mut Decoder, setting: Setting<'_>) -> Result<Self> {
        if setting.name() != "rule" {
            return Err(setting.unknown());
        }
        let mut matches = Vec::new();
        let mut excludes = Vec::new();
        let mut opacity: Option<Setting<'_>> = None;
        for node in setting.group()? {
            let result = Setting::new(node).and_then(|item| match item.name() {
                "match" => add_tag(item, &mut matches),
                "exclude" => add_tag(item, &mut excludes),
                "opacity" => {
                    if let Some(first) = opacity {
                        return Err(duplicate(
                            first.span(),
                            item.span(),
                            "duplicate setting `opacity`".into(),
                        ));
                    }
                    opacity = Some(item);
                    Ok(())
                }
                _ => Err(item.unknown()),
            });
            if let Err(err) = result {
                decoder.report(err);
            }
        }
        let opacity = opacity.ok_or_else(|| setting.invalid("`rule` requires `opacity`"))?;
        Ok(Self {
            matches,
            excludes,
            opacity: opacity.number(0.0..=1.0)? as f32,
        })
    }
}

fn add_tag(setting: Setting<'_>, tags: &mut Vec<Tag>) -> Result<()> {
    let mut tag = None;
    setting.properties(|key, span, entry| {
        if key != "tag" {
            return Err(error(span, format!("unknown window selector `{key}`")));
        }
        let name = string(entry)?;
        let parsed = name.parse().map_err(|msg| error(entry.span(), msg))?;
        if tags.contains(&parsed) {
            return Err(error(
                entry.span(),
                format!("duplicate `{}` tag `{name}`", setting.name()),
            ));
        }
        tag = Some(parsed);
        Ok(())
    })?;
    tags.push(tag.ok_or_else(|| setting.invalid("expected a `tag` property"))?);
    Ok(())
}

#[cfg(test)]
mod tests {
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
        assert_eq!(windows.opacity(&[]), 0.0);
        assert_eq!(windows.opacity(&[tag("Transparent")]), 0.0);
        assert_eq!(windows.opacity(&[tag("transparent")]), 0.12);
        assert_eq!(windows.opacity(&["other", "soft focus"].map(tag)), 0.12);
        assert_eq!(windows.opacity(&["transparent", "active"].map(tag)), 0.0);
        assert_eq!(windows.opacity(&["opaque", "transparent"].map(tag)), 1.0);
        assert_eq!(windows.opacity(&["override", "transparent"].map(tag)), 1.0);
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
                .opacity(&[tag.parse().unwrap()]),
            0.0
        );
    }

    #[test]
    fn rejects_invalid_window_rules() {
        for body in [
            "",
            "unknown",
            "rule {}",
            "rule bad { opacity 1; }",
            "rule { match tag=a; }",
            "rule { opacity 1; opacity 0; }",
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
            "rule { opacity 1; match app-id=a; }",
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
