//! Outputs of Terraform stacks: the values a stack published when it last
//! applied, and how configuration reads them
//! (`units['terraform/NAME'].outputs.KEY`).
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

/// The oldest OpenTofu a stack runs with; what `buckle-tofu`'s tests cover
/// has been checked against it.
pub const MINIMUM_OPENTOFU: semver::Version = semver::Version::new(1, 10, 0);

/// The OpenTofu a host has by its `facts`, or what it lacks to run a stack.
pub fn opentofu(facts: &serde_json::Value) -> Result<semver::Version, String> {
    let version = facts
        .pointer("/opentofu/version")
        .and_then(|v| v.as_str())
        .and_then(|v| semver::Version::parse(v).ok())
        .ok_or("has no OpenTofu")?;
    if version < MINIMUM_OPENTOFU {
        return Err(format!(
            "has OpenTofu {version}, and stacks need {MINIMUM_OPENTOFU} or later"
        ));
    }
    Ok(version)
}

/// What a stack's `env` reads the run's token as (`stack.yaml`'s
/// `identity`), and the name the token has among the run's secrets, so that
/// it travels and is scrubbed like one. A declared secret cannot take it.
pub const IDENTITY_TOKEN: &str = "identity.token";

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

    /// Adds what `other` holds, one output at a time: a target may be given
    /// only the outputs it reads.
    pub fn extend(&mut self, other: &StackOutputs) {
        for (stack, outputs) in &other.0 {
            let known = self.0.entry(stack.clone()).or_default();
            known.extend(outputs.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
    }

    /// Whether the stack published the output.
    pub fn contains(&self, output: &OutputRef) -> bool {
        self.stack(&output.stack)
            .is_some_and(|o| o.contains_key(&output.output))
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
    /// declared secret cannot take it: `secrets.NAME` has no dots. Plans and
    /// stored outputs hold it, so it is the one 2.x gave.
    pub fn secret_name(&self) -> String {
        format!("stacks.{}.outputs.{}", self.stack, self.output)
    }
}

/// What the server and a runner call the stack as a target: what a `needs`
/// entry for it says.
pub fn target(stack: &str) -> String {
    format!("{TARGET}{stack}")
}

/// The stack a target is, when it is one.
pub fn of_target(target: &str) -> Option<&str> {
    target.strip_prefix(TARGET)
}

const TARGET: &str = "stack:";

impl std::fmt::Display for OutputRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "units['terraform/{}'].outputs.{}",
            self.stack, self.output
        )
    }
}

/// `units['DRIVER/ID'].outputs.KEY`; the key may be a quoted subscript too.
/// `units` must begin a word.
static OUTPUT_REF: LazyLock<regex::Regex> = LazyLock::new(|| {
    let quoted = r#"\[\s*(?:"([^"]+)"|'([^']+)')\s*\]"#;
    regex::Regex::new(&format!(
        r"(?P<before>^|[^A-Za-z0-9_.])units\s*{quoted}\s*\.\s*outputs\s*(?:\.\s*([A-Za-z_][A-Za-z0-9_]*)|{quoted})"
    ))
    .expect("static regex compiles")
});

/// Each `units['PATH'].outputs.KEY` in `text`, as path and key.
fn written(text: &str) -> impl Iterator<Item = (&str, &str)> {
    OUTPUT_REF.captures_iter(text).filter_map(|c| {
        let first = |of: &[usize]| of.iter().find_map(|i| c.get(*i)).map(|m| m.as_str());
        Some((first(&[2, 3])?, first(&[4, 5, 6])?))
    })
}

/// The stack outputs a piece of text reads.
pub fn output_references(text: &str) -> BTreeSet<OutputRef> {
    if !text.contains("units") {
        return BTreeSet::new();
    }
    written(text)
        .filter_map(|(path, key)| Some(OutputRef::new(path.strip_prefix("terraform/")?, key)))
        .collect()
}

/// The problem with how a template reads `units`, if it has one. Buckle
/// orders units by the outputs it finds in the text, so an output is always
/// named in full: no loop over `units`, no name from a variable.
pub fn output_reference_problem(templater: &Templater, text: &str) -> Option<String> {
    if !text.contains("units") {
        return None;
    }
    if let Some((path, key)) = written(text).find(|(path, _)| !path.starts_with("terraform/")) {
        return Some(if path.contains('/') {
            format!("reads an output of `{path}`, but only terraform units have outputs")
        } else {
            format!(
                "reads `units['{path}']`, which is not a unit's path; write `units['terraform/{path}'].outputs.{key}`"
            )
        });
    }
    let rest = OUTPUT_REF.replace_all(text, "${before}buckle_managed");
    let dynamic = templater
        .referenced_paths(&rest)
        .ok()?
        .iter()
        .any(|p| p == "units" || p.starts_with("units."));
    dynamic.then(|| {
        "reads `units` without naming one output in full; write `units['terraform/NAME'].outputs.KEY`, so that Buckle knows which unit must apply first".to_owned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case("{{ units['terraform/dns'].outputs.zone_id }}", &[("dns", "zone_id")])]
    #[case(r#"{{ units['terraform/grey-site'].outputs["zone-id"] }}"#, &[("grey-site", "zone-id")])]
    #[case(
        r#"{{ units['terraform/dns'].outputs.zone_ids["example.com"] }}/{{units['terraform/a'].outputs.b}}"#,
        &[("a", "b"), ("dns", "zone_ids")]
    )]
    #[case("{{ vars.units['terraform/dns'].outputs.zone }} {{ mystacks.a.outputs.b }}", &[])]
    fn references_are_read_from_the_text(#[case] text: &str, #[case] expected: &[(&str, &str)]) {
        let expected: BTreeSet<OutputRef> = expected
            .iter()
            .map(|(s, o)| OutputRef::new(*s, *o))
            .collect();
        assert_eq!(output_references(text), expected);
        assert_eq!(output_reference_problem(&Templater::new(), text), None);
    }

    #[rstest]
    #[case::whole_stack("{{ units['terraform/dns'].outputs | tojson }}", "in full")]
    #[case::variable_name("{{ units[vars.which].outputs.zone }}", "in full")]
    #[case::beside_a_literal(
        "{{ units['terraform/a'].outputs.b }}{% for s in units %}{% endfor %}",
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

    #[rstest]
    #[case::none(serde_json::json!({ "opentofu": null }), Err("has no OpenTofu"))]
    #[case::not_reported(serde_json::json!({}), Err("has no OpenTofu"))]
    #[case::old(serde_json::json!({ "opentofu": { "version": "1.9.4" } }), Err("need 1.10.0"))]
    #[case::enough(serde_json::json!({ "opentofu": { "version": "1.10.0" } }), Ok(()))]
    fn a_host_runs_stacks_with_the_opentofu_it_reports(
        #[case] facts: serde_json::Value,
        #[case] expected: Result<(), &str>,
    ) {
        match (opentofu(&facts), expected) {
            (Ok(_), Ok(())) => {}
            (Err(why), Err(part)) => assert!(why.contains(part), "{why}"),
            (got, _) => panic!("{got:?}"),
        }
    }
}
