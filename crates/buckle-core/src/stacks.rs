//! Outputs of Terraform stacks: the values a stack published when it last
//! applied, and how configuration reads them (`stacks.NAME.outputs.KEY`).
//!
//! A sensitive output never enters [`StackOutputs`]: its value is a
//! [`Secret`](crate::secrets::Secret) of the reader's
//! [`SecretStore`](crate::secrets::SecretStore), under
//! [`OutputRef::secret_name`], so it travels, is fingerprinted and is
//! scrubbed exactly like a declared secret.

use crate::template::Templater;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::sync::LazyLock;

/// One output of a stack.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StackOutput {
    Value(serde_json::Value),
    /// Declared `sensitive`: the value is a secret held elsewhere.
    Sensitive,
}

/// The outputs of applied stacks, by stack and output name.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StackOutputs(IndexMap<String, IndexMap<String, StackOutput>>);

impl StackOutputs {
    /// Records what `stack` published, replacing anything it had before.
    pub fn insert(&mut self, stack: impl Into<String>, outputs: IndexMap<String, StackOutput>) {
        self.0.insert(stack.into(), outputs);
    }

    /// The outputs of `stack`; `None` when it has never applied.
    pub fn stack(&self, stack: &str) -> Option<&IndexMap<String, StackOutput>> {
        self.0.get(stack)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }
}

/// A reference to one output of one stack.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OutputRef {
    pub stack: String,
    pub output: String,
}

impl OutputRef {
    pub fn new(stack: impl Into<String>, output: impl Into<String>) -> Self {
        Self {
            stack: stack.into(),
            output: output.into(),
        }
    }

    /// The name a sensitive output's value has among a target's secrets. A
    /// declared secret cannot take it: `secrets.NAME` has no dots.
    pub fn secret_name(&self) -> String {
        self.to_string()
    }
}

impl std::fmt::Display for OutputRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "stacks.{}.outputs.{}", self.stack, self.output)
    }
}

/// `stacks.NAME.outputs.KEY`, where either name may be a quoted subscript
/// (`stacks['grey-site'].outputs.zone_id`). `stacks` must begin a word.
static OUTPUT_REF: LazyLock<regex::Regex> = LazyLock::new(|| {
    let name = r#"(?:\.\s*([A-Za-z_][A-Za-z0-9_]*)|\[\s*(?:"([^"]+)"|'([^']+)')\s*\])"#;
    regex::Regex::new(&format!(
        r"(?P<before>^|[^A-Za-z0-9_.])stacks\s*{name}\s*\.\s*outputs\s*{name}"
    ))
    .expect("static regex compiles")
});

/// `stacks.grey-site.…`: a hyphenated name written with a dot, which a
/// template reads as a subtraction.
static HYPHENATED: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?:^|[^A-Za-z0-9_.])stacks\.([A-Za-z0-9_]+(?:-[A-Za-z0-9_]+)+)\.outputs")
        .expect("static regex compiles")
});

/// The stack outputs a piece of text reads.
pub fn output_references(text: &str) -> BTreeSet<OutputRef> {
    if !text.contains("stacks") {
        return BTreeSet::new();
    }
    OUTPUT_REF
        .captures_iter(text)
        .filter_map(|c| {
            let name = |from: usize| (from..from + 3).find_map(|i| c.get(i)).map(|m| m.as_str());
            Some(OutputRef::new(name(2)?, name(5)?))
        })
        .collect()
}

/// The problem with how a template reads `stacks`, if it has one. Buckle
/// orders stacks by the outputs it finds in the text, so an output is always
/// named in full: no loop over `stacks`, no name from a variable.
pub fn output_reference_problem(templater: &Templater, text: &str) -> Option<String> {
    if !text.contains("stacks") {
        return None;
    }
    if let Some(name) = HYPHENATED.captures(text).and_then(|c| c.get(1)) {
        let name = name.as_str();
        return Some(format!(
            "reads `stacks.{name}`, which a template takes as a subtraction; write `stacks['{name}'].outputs.KEY`"
        ));
    }
    let rest = OUTPUT_REF.replace_all(text, "${before}buckle_managed");
    let dynamic = templater
        .referenced_paths(&rest)
        .ok()?
        .iter()
        .any(|p| p == "stacks" || p.starts_with("stacks."));
    dynamic.then(|| {
        "reads `stacks` without naming one output in full; write `stacks.NAME.outputs.KEY`, so that Buckle knows which stack must apply first".to_owned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case("{{ stacks.dns.outputs.zone_id }}", &[("dns", "zone_id")])]
    #[case(r#"{{ stacks['grey-site'].outputs["zone-id"] }}"#, &[("grey-site", "zone-id")])]
    #[case(
        r#"{{ stacks.dns.outputs.zone_ids["example.com"] }}/{{stacks.a.outputs.b}}"#,
        &[("a", "b"), ("dns", "zone_ids")]
    )]
    #[case("{{ vars.stacks.dns.outputs.zone }} {{ mystacks.a.outputs.b }}", &[])]
    fn references_are_read_from_the_text(#[case] text: &str, #[case] expected: &[(&str, &str)]) {
        let expected: BTreeSet<OutputRef> = expected
            .iter()
            .map(|(s, o)| OutputRef::new(*s, *o))
            .collect();
        assert_eq!(output_references(text), expected);
        assert_eq!(output_reference_problem(&Templater::new(), text), None);
    }

    #[rstest]
    #[case::hyphen("{{ stacks.grey-site.outputs.zone }}", "stacks['grey-site']")]
    #[case::whole_stack("{{ stacks.dns.outputs | tojson }}", "in full")]
    #[case::variable_name("{{ stacks[vars.which].outputs.zone }}", "in full")]
    #[case::beside_a_literal(
        "{{ stacks.a.outputs.b }}{% for s in stacks %}{% endfor %}",
        "in full"
    )]
    fn references_that_hide_the_stack_are_refused(#[case] text: &str, #[case] hint: &str) {
        let problem = output_reference_problem(&Templater::new(), text).expect(text);
        assert!(problem.contains(hint), "{problem}");
    }

    #[test]
    fn prose_about_stacks_is_not_a_reference() {
        let text = "# the stacks here are plates\n{{ vars.x }}";
        assert!(output_references(text).is_empty());
        assert_eq!(output_reference_problem(&Templater::new(), text), None);
    }
}
