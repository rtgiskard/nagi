use std::{ops::RangeInclusive, sync::Arc};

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
        mut apply: impl FnMut(&mut Self, Setting<'_>) -> Result<()>,
    ) {
        // Small fixed groups need no second index for duplicate diagnostics.
        for (i, node) in nodes.iter().enumerate() {
            let name = node.name();
            if let Some(first) = nodes[..i].iter().find(|n| n.name().value() == name.value()) {
                self.report(duplicate(
                    first.name().span(),
                    name.span(),
                    format!("duplicate setting `{}`", name.value()),
                ));
            } else if let Err(err) = Setting::new(node).and_then(|setting| apply(self, setting)) {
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

    fn arguments<const N: usize>(self) -> Result<&'a [KdlEntry; N]> {
        if let Some(key) = self.0.entries().iter().find_map(KdlEntry::name) {
            return Err(error(
                key.span(),
                format!("unexpected property `{}`", key.value()),
            ));
        }
        self.0.entries().try_into().map_err(|_| {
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

    fn argument(self) -> Result<&'a KdlEntry> {
        self.leaf()?;
        let [entry] = self.arguments()?;
        Ok(entry)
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
        let entry = self.argument()?;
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
        let value = match entry.value() {
            KdlValue::Integer(n) => *n as f64,
            KdlValue::Float(n) => *n,
            _ => return Err(error(entry.span(), "expected a number")),
        };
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
}

fn string(entry: &KdlEntry) -> Result<&str> {
    entry
        .value()
        .as_string()
        .ok_or_else(|| error(entry.span(), "expected a string"))
}
