use std::{ops::RangeInclusive, str::FromStr, sync::Arc};

use kdl::{KdlDocument, KdlEntry, KdlNode, KdlValue};
use miette::{LabeledSpan, MietteDiagnostic, NarratableReportHandler, Report, Result, SourceSpan};

pub(super) fn error(span: SourceSpan, msg: impl Into<String>) -> Report {
    Report::new(MietteDiagnostic::new(msg).with_label(LabeledSpan::underline(span)))
}

pub(super) fn duplicate(first: SourceSpan, second: SourceSpan, msg: String) -> Report {
    Report::new(MietteDiagnostic::new(msg).with_labels([
        LabeledSpan::at(first, "first definition"),
        LabeledSpan::at(second, "conflicting definition"),
    ]))
}

#[derive(Debug)]
pub(super) struct Diagnostics {
    source: Arc<String>,
    errors: Vec<Report>,
}

impl Diagnostics {
    pub fn render(self) -> String {
        let mut message = String::new();
        let handler = NarratableReportHandler::new();
        for err in self.errors {
            let report = err.with_source_code(self.source.clone());
            handler
                .render_report(&mut message, report.as_ref())
                .expect("writing to a string");
        }
        message
    }
}

#[test]
fn invalid_first_property_still_identifies_the_conflict() {
    for group in ["window", "layer"] {
        let text =
            format!("rules {{ {group} {{ rule {{ (invalid)opacity 0.8; opacity 0.5; }} }} }}");
        let message = super::Config::parse(text).err().unwrap().render();
        assert!(message.contains("unexpected type annotation"), "{message}");
        assert!(message.contains("duplicate setting `opacity`"), "{message}");
    }
}

#[test]
fn large_groups_keep_duplicate_diagnostics_and_repeatable_commands() {
    use super::Config;
    let commands = "spawn foo;spawn bar;".repeat(10);
    let config = Config::for_test(&format!("session {{ {commands} }}"));
    assert!(
        config
            .startup
            .programs
            .iter()
            .map(|cmd| cmd[0].as_str())
            .eq(["foo", "bar"].into_iter().cycle().take(20))
    );
    let text = format!("session {{ xwayland auto; {commands} xwayland off; }}");
    assert!(
        Config::parse(text)
            .err()
            .unwrap()
            .render()
            .contains("duplicate setting `xwayland`")
    );
}

#[derive(Default)]
pub(super) struct Decoder {
    errors: Vec<Report>,
}

pub(super) trait Group {
    fn set(&mut self, decoder: &mut Decoder, setting: Setting<'_>) -> Result<()>;
}

impl Decoder {
    pub fn decode<T: Group + Default>(text: String) -> Result<T, Diagnostics> {
        let doc = match KdlDocument::parse_v2(&text) {
            Ok(doc) => doc,
            Err(mut err) => {
                for diagnostic in &mut err.diagnostics {
                    let span = diagnostic.span;
                    if let Some(word @ ("true" | "false")) =
                        text.get(span.offset()..span.offset() + span.len())
                    {
                        diagnostic.help = Some(format!(
                            "In KDL v2 use #{word} for a boolean or \"{word}\" for a string"
                        ));
                    }
                }
                return Err(Diagnostics {
                    source: err.input.clone(),
                    errors: vec![Report::new(err)],
                });
            }
        };
        let mut decoder = Self::default();
        let mut result = T::default();
        decoder.settings(doc.nodes(), &mut result);
        if decoder.errors.is_empty() {
            Ok(result)
        } else {
            Err(Diagnostics {
                source: Arc::new(text),
                errors: decoder.errors,
            })
        }
    }

    pub fn report(&mut self, error: Report) {
        self.errors.push(error);
    }

    // Return structural errors to the parent; visit collects individual field errors.
    pub fn group(&mut self, setting: Setting<'_>, target: &mut impl Group) -> Result<()> {
        self.settings(setting.group()?, target);
        Ok(())
    }

    fn settings(&mut self, nodes: &[KdlNode], target: &mut impl Group) {
        self.visit(nodes, |decoder, setting| target.set(decoder, setting));
    }

    pub fn visit(
        &mut self,
        nodes: &[KdlNode],
        apply: impl FnMut(&mut Self, Setting<'_>) -> Result<()>,
    ) {
        self.visit_except(nodes, &[], apply);
    }

    pub fn visit_except(
        &mut self,
        nodes: &[KdlNode],
        repeatable: &[&str],
        mut apply: impl FnMut(&mut Self, Setting<'_>) -> Result<()>,
    ) {
        // Keep fixed groups allocation-free, but bound the scan for large keymaps.
        let mut seen = (nodes.len() > 16).then(std::collections::HashMap::new);
        for (i, node) in nodes.iter().enumerate() {
            let name = node.name();
            // A declaration reserves its name even when its type or value is invalid.
            let first = if repeatable.contains(&name.value()) {
                None
            } else if let Some(index) = &mut seen {
                let original = *index.entry(name.value()).or_insert(i);
                (original != i).then(|| nodes[original].name().span())
            } else {
                nodes[..i]
                    .iter()
                    .find(|n| n.name().value() == name.value())
                    .map(|n| n.name().span())
            };
            if let Some(first) = first {
                self.report(duplicate(
                    first,
                    name.span(),
                    format!("duplicate setting `{}`", name.value()),
                ));
            } else if let Err(err) = Setting::new(node).and_then(|setting| apply(self, setting)) {
                self.report(err);
            }
        }
    }

    pub fn visit_repeated<'a>(
        &mut self,
        nodes: &'a [KdlNode],
        mut apply: impl FnMut(&mut Self, Setting<'a>) -> Result<()>,
    ) {
        for node in nodes {
            if let Err(err) = Setting::new(node).and_then(|setting| apply(self, setting)) {
                self.report(err);
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Setting<'a>(&'a KdlNode);

impl<'a> Setting<'a> {
    pub fn new(node: &'a KdlNode) -> Result<Self> {
        if let Some(ty) = node
            .ty()
            .or_else(|| node.entries().iter().find_map(KdlEntry::ty))
        {
            return Err(error(ty.span(), "unexpected type annotation"));
        }
        Ok(Self(node))
    }

    pub fn name(self) -> &'a str {
        self.0.name().value()
    }

    pub fn span(self) -> SourceSpan {
        self.0.name().span()
    }

    pub fn invalid(self, msg: &str) -> Report {
        error(
            self.0.entries().first().map_or(self.span(), KdlEntry::span),
            msg,
        )
    }

    pub fn unknown(self) -> Report {
        error(
            self.0.name().span(),
            format!("unknown setting `{}`", self.name()),
        )
    }

    fn children(self) -> &'a [KdlNode] {
        self.0.children().map_or(&[], KdlDocument::nodes)
    }

    pub fn group(self) -> Result<&'a [KdlNode]> {
        self.arguments::<0>()?;
        Ok(self.children())
    }

    fn leaf(self) -> Result<()> {
        if let Some(child) = self.children().first() {
            return Err(error(
                child.name().span(),
                format!("`{}` cannot have child settings", self.name()),
            ));
        }
        Ok(())
    }

    fn positional(self) -> Result<&'a [KdlEntry]> {
        if let Some(key) = self.0.entries().iter().find_map(KdlEntry::name) {
            return Err(error(
                key.span(),
                format!("unexpected property `{}`", key.value()),
            ));
        }
        Ok(self.0.entries())
    }

    pub fn binding(
        self,
        apply: impl FnMut(&str, SourceSpan, &KdlEntry) -> Result<()>,
    ) -> Result<(&'a str, &'a [KdlEntry])> {
        self.leaf()?;
        let Some((action, args)) = self.0.entries().split_first() else {
            return Err(self.invalid("expected an action, spawn or unbind"));
        };
        if action.name().is_some() {
            return Err(self.invalid("expected an action before options"));
        }
        let count = args
            .iter()
            .position(|entry| entry.name().is_some())
            .unwrap_or(args.len());
        self.apply_properties(&args[count..], apply)?;
        Ok((string(action)?, &args[..count]))
    }

    pub fn list(self) -> Result<&'a [KdlEntry]> {
        self.leaf()?;
        self.positional()
    }

    pub fn words(self) -> Result<impl Iterator<Item = Result<&'a str>>> {
        Ok(self.list()?.iter().map(string))
    }

    pub fn command(self, words: impl Iterator<Item = Result<&'a str>>) -> Result<Vec<String>> {
        let args = words
            .map(|word| word.map(str::to_owned))
            .collect::<Result<Vec<_>>>()?;
        if args.first().is_none_or(|s| s.trim().is_empty())
            || args.iter().any(|arg| arg.contains('\0'))
        {
            return Err(self.invalid("expected a program and optional arguments without NUL bytes"));
        }
        Ok(args)
    }

    fn arguments<const N: usize>(self) -> Result<&'a [KdlEntry; N]> {
        self.positional()?.try_into().map_err(|_| {
            let span = self
                .0
                .entries()
                .get(N)
                .map_or(self.0.name().span(), KdlEntry::span);
            error(
                span,
                format!(
                    "`{}` expects {N} argument{}",
                    self.name(),
                    if N == 1 { "" } else { "s" }
                ),
            )
        })
    }

    pub(super) fn argument(self) -> Result<&'a KdlEntry> {
        self.leaf()?;
        let [entry] = self.arguments()?;
        Ok(entry)
    }

    pub fn named_group(self) -> Result<(&'a str, SourceSpan, &'a [KdlNode])> {
        let [entry] = self.arguments()?;
        Ok((string(entry)?, entry.span(), self.children()))
    }

    pub fn flag(self) -> Result<bool> {
        self.leaf()?;
        self.arguments::<0>()?;
        Ok(true)
    }

    pub fn switch(self) -> Result<bool> {
        if self.0.entries().is_empty() {
            return self.flag();
        }
        let entry = self.argument()?;
        entry
            .value()
            .as_bool()
            .ok_or_else(|| error(entry.span(), "expected #true or #false"))
    }

    pub fn text(self) -> Result<&'a str> {
        string(self.argument()?)
    }

    pub fn parse<T: FromStr<Err = &'static str>>(self) -> Result<T> {
        let entry = self.argument()?;
        string(entry)?
            .parse()
            .map_err(|msg| error(entry.span(), msg))
    }

    pub fn choice<T: Copy>(self, choices: &[(&str, T)]) -> Result<T> {
        let entry = self.argument()?;
        if let Some(text) = entry.value().as_string()
            && let Some((_, value)) = choices.iter().find(|(name, _)| *name == text)
        {
            return Ok(*value);
        }
        let mut msg = format!("`{}` expects one of: ", self.name());
        for (i, (name, _)) in choices.iter().enumerate() {
            if i > 0 {
                msg.push_str(", ");
            }
            // Quoted spellings also work for string choices such as "90".
            msg.push('"');
            msg.push_str(name);
            msg.push('"');
        }
        Err(error(entry.span(), msg))
    }

    pub fn integer<T>(self, max: T) -> Result<T>
    where
        T: TryFrom<i128> + Into<i128>,
    {
        self.checked_integer(self.argument()?, max)
    }

    pub fn checked_integer<T>(self, entry: &KdlEntry, max: T) -> Result<T>
    where
        T: TryFrom<i128> + Into<i128>,
    {
        let max = max.into();
        entry
            .value()
            .as_integer()
            .filter(|n| (0..=max).contains(n))
            .and_then(|n| n.try_into().ok())
            .ok_or_else(|| {
                error(
                    entry.span(),
                    format!("`{}` must be an integer between 0 and {max}", self.name()),
                )
            })
    }

    pub fn number(self, range: RangeInclusive<f64>) -> Result<f64> {
        self.checked_number(self.argument()?, &range)
    }

    fn checked_number(self, entry: &KdlEntry, range: &RangeInclusive<f64>) -> Result<f64> {
        let value = number(entry)?;
        if !range.contains(&value) {
            return Err(error(
                entry.span(),
                format!(
                    "`{}` must be between {} and {}",
                    self.name(),
                    range.start(),
                    range.end()
                ),
            ));
        }
        Ok(value)
    }

    pub fn numbers<const N: usize>(self, range: RangeInclusive<f64>) -> Result<[f64; N]> {
        self.leaf()?;
        let mut values = [0.; N];
        for (value, entry) in values.iter_mut().zip(self.arguments::<N>()?) {
            *value = self.checked_number(entry, &range)?;
        }
        Ok(values)
    }

    pub fn properties(
        self,
        apply: impl FnMut(&str, SourceSpan, &KdlEntry) -> Result<()>,
    ) -> Result<()> {
        self.leaf()?;
        self.apply_properties(self.0.entries(), apply)
    }

    fn apply_properties(
        self,
        entries: &[KdlEntry],
        mut apply: impl FnMut(&str, SourceSpan, &KdlEntry) -> Result<()>,
    ) -> Result<()> {
        for (index, entry) in entries.iter().enumerate() {
            let Some(key) = entry.name() else {
                return Err(error(
                    entry.span(),
                    format!("`{}` expects named properties", self.name()),
                ));
            };
            if let Some(first) = entries[..index]
                .iter()
                .filter_map(KdlEntry::name)
                .find(|name| name.value() == key.value())
            {
                return Err(duplicate(
                    first.span(),
                    key.span(),
                    format!("duplicate property `{}`", key.value()),
                ));
            }
            apply(key.value(), key.span(), entry)?;
        }
        Ok(())
    }
}

pub(super) fn number(entry: &KdlEntry) -> Result<f64> {
    match entry.value() {
        KdlValue::Integer(n) => Ok(*n as f64),
        KdlValue::Float(n) if n.is_finite() => Ok(*n),
        _ => Err(error(entry.span(), "expected a finite number")),
    }
}

pub(super) fn string(entry: &KdlEntry) -> Result<&str> {
    entry
        .value()
        .as_string()
        .ok_or_else(|| error(entry.span(), "expected a string"))
}

#[cfg(test)]
mod tests {
    use crate::config::Config;

    fn assert_labels(source: &str, expected: &[(&str, &str, usize)]) {
        let diagnostics = Config::parse(source.into()).unwrap_err();
        let labels: Vec<_> = diagnostics
            .errors
            .iter()
            .flat_map(|report| report.labels().into_iter().flatten())
            .collect();
        for &(label, token, occurrence) in expected {
            let offset = source.match_indices(token).nth(occurrence).unwrap().0;
            assert!(
                labels.iter().any(|span| span.label() == Some(label)
                    && span.offset() == offset
                    && span.len() == token.len()),
                "{source}: {labels:?}"
            );
        }
    }

    #[test]
    fn duplicate_labels_point_to_both_names() {
        assert_labels(
            "hardware { outputs { output DP-1; output dp-1; } }",
            &[
                ("first definition", "DP-1", 0),
                ("conflicting definition", "dp-1", 0),
            ],
        );
        for key in ["x", "y"] {
            assert_labels(
                &format!(
                    "hardware {{ outputs {{ output DP-1 {{ position x=1 y=2 {key}=3; }} }} }}"
                ),
                &[
                    ("first definition", key, 0),
                    ("conflicting definition", key, 1),
                ],
            );
        }
    }

    #[test]
    fn conflict_labels_follow_the_setting_not_the_order() {
        for body in ["off; scale 2;", "scale 2; off;"] {
            assert_labels(
                &format!("hardware {{ outputs {{ output DP-1 {{ {body} }} }} }}"),
                &[
                    ("disables this output", "off", 0),
                    ("cannot be used on a disabled output", "scale", 0),
                ],
            );
        }
    }
}
