//! What a unit is given on a target, as one digest: while it is what the
//! placement last applied, a rollout has nothing to plan there.
//!
//! It covers the unit's files, and whatever its text mentions of the fleet's
//! variables, the target's labels and groups, secrets and other units'
//! outputs. Mentions are found by name, so an input is sooner counted without
//! need than missed. Facts are left out: a host that changed by itself has
//! drifted, and drift is put back when someone asks.

use super::{LoadedModule, LoadedWorkload, Revision};
use crate::engine::validate::{reads_unknown_facts, secret_references, template_text};
use crate::secrets::{Secret, SecretStore};
use crate::selectors::HostContext;
use crate::stacks::{OutputRef, StackOutput};
use crate::{Digest, Filter};
use std::collections::{BTreeSet, HashSet};

/// What a host or cluster unit reads of the configuration around it, before
/// any target is looked at.
#[derive(Debug)]
pub struct UnitInputs {
    files: Digest,
    /// Each overlay's `when`, and the digest of its entries that the unit
    /// reads.
    vars: Vec<(Option<Filter>, Digest)>,
    labels: bool,
    groups: bool,
    secrets: BTreeSet<String>,
    outputs: BTreeSet<OutputRef>,
}

impl LoadedModule {
    pub fn inputs(&self, revision: &Revision) -> UnitInputs {
        UnitInputs::new(
            revision,
            &self.digest,
            unit_text(&self.config, &self.templates),
            self.reads(),
        )
    }
}

impl LoadedWorkload {
    pub fn inputs(&self, revision: &Revision) -> UnitInputs {
        UnitInputs::new(
            revision,
            &self.digest,
            unit_text(&self.config, &self.templates),
            self.reads(),
        )
    }
}

fn unit_text(config: &impl serde::Serialize, templates: &[(std::path::PathBuf, String)]) -> String {
    let mut text = template_text(config);
    for (_, template) in templates {
        text.push('\n');
        text.push_str(template);
    }
    text
}

/// The variables an overlay sets.
type Entries<'a> = Vec<(&'a str, &'a serde_yaml::Value)>;

impl UnitInputs {
    fn new(
        revision: &Revision,
        files: &Digest,
        mut text: String,
        outputs: BTreeSet<OutputRef>,
    ) -> Self {
        let overlays: Vec<(Option<&Filter>, Entries<'_>)> = revision
            .fleet
            .vars
            .iter()
            .map(|overlay| {
                let file = overlay
                    .file
                    .as_ref()
                    .and_then(|f| revision.var_files.get(f));
                let entries = file
                    .and_then(serde_yaml::Value::as_mapping)
                    .into_iter()
                    .flatten()
                    .filter_map(|(k, v)| Some((k.as_str()?, v)))
                    .chain(overlay.values.iter().map(|(k, v)| (k.as_str(), v)))
                    .collect();
                (overlay.when.as_ref(), entries)
            })
            .collect();

        // The variables it mentions, and those their values mention in turn.
        let mut read: HashSet<&str> = HashSet::new();
        let mut everything = false;
        let mut fresh = text.clone();
        while !fresh.is_empty() {
            everything |= reads_whole(&fresh, "vars");
            let words: HashSet<&str> = words(&fresh).collect();
            let mut next = String::new();
            for (key, value) in overlays.iter().flat_map(|(_, entries)| entries) {
                if !read.contains(key)
                    && (everything || self::words(key).all(|word| words.contains(word)))
                {
                    next.push_str(&template_text(value));
                    next.push('\n');
                }
            }
            for (key, _) in overlays.iter().flat_map(|(_, entries)| entries) {
                if everything || self::words(key).all(|word| words.contains(word)) {
                    read.insert(key);
                }
            }
            text.push('\n');
            text.push_str(&next);
            fresh = next;
        }

        let whole_target = reads_whole(&text, "target");
        let reads = |key: &str| whole_target || reads_key(&text, key);
        Self {
            files: files.clone(),
            vars: overlays
                .into_iter()
                .filter_map(|(when, mut entries)| {
                    entries.retain(|(key, _)| read.contains(key));
                    let text = serde_yaml::to_string(&entries).unwrap_or_default();
                    (!entries.is_empty()).then(|| (when.cloned(), Digest::of(text.as_bytes())))
                })
                .collect(),
            labels: reads("labels"),
            groups: reads("groups"),
            secrets: secret_references(&text)
                .into_iter()
                .filter(|name| revision.fleet.secrets.contains_key(name))
                .collect(),
            outputs,
        }
    }

    /// The declared secrets [`Self::on`] compares by fingerprint.
    pub fn secrets(&self) -> &BTreeSet<String> {
        &self.secrets
    }

    /// The outputs of other units it compares.
    pub fn outputs(&self) -> &BTreeSet<OutputRef> {
        &self.outputs
    }

    /// Whether the unit is written the same as in the revision of `other`,
    /// with the same variables, whatever the secrets and outputs it reads.
    pub fn declares_the_same(&self, other: &Self) -> bool {
        let vars = |of: &Self| -> Vec<(Option<String>, String)> {
            let raw = |when: &Option<Filter>| when.as_ref().map(|w| w.raw().to_owned());
            let vars = of.vars.iter();
            vars.map(|(when, d)| (raw(when), d.to_string())).collect()
        };
        self.files == other.files && vars(self) == vars(other)
    }

    /// The digest of what the unit is given on the target in `ctx`, with the
    /// secrets and outputs in `known`.
    pub fn on(&self, ctx: &HostContext, known: &SecretStore) -> Digest {
        let token = |name: &str| known.get(name).map(Secret::token).unwrap_or_default();
        let vars: Vec<_> = self
            .vars
            .iter()
            .filter(|(when, _)| {
                when.as_ref().is_none_or(|when| {
                    ctx.matches(when) || reads_unknown_facts(when.raw(), &ctx.facts)
                })
            })
            .map(|(_, entries)| entries.as_str())
            .collect();
        let secrets: Vec<String> = self.secrets.iter().map(|name| token(name)).collect();
        let outputs = output_values(&self.outputs, known);
        let given = (
            self.files.as_str(),
            vars,
            self.labels.then_some(&ctx.host.labels),
            self.groups.then_some(&ctx.groups),
            secrets,
            outputs,
        );
        Digest::of(serde_yaml::to_string(&given).unwrap_or_default().as_bytes())
    }
}

/// Each output with its value, or for a secret one its fingerprint; nothing
/// for one that is not published.
pub(super) fn output_values(
    reads: &BTreeSet<OutputRef>,
    known: &SecretStore,
) -> Vec<(String, String)> {
    reads
        .iter()
        .map(|read| {
            let output = known
                .outputs()
                .stack(&read.stack)
                .and_then(|o| o.get(&read.output));
            let value = match output {
                Some(StackOutput::Value(v)) => v.to_string(),
                Some(StackOutput::Sensitive) => known
                    .get(&read.secret_name())
                    .map(Secret::token)
                    .unwrap_or_default(),
                None => String::new(),
            };
            (read.to_string(), value)
        })
        .collect()
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|word| !word.is_empty())
}

/// Whether `text` reads a field called `key` of something.
fn reads_key(text: &str, key: &str) -> bool {
    text.match_indices(key).any(|(at, _)| {
        let before = text[..at].trim_end();
        before.ends_with(['.', '"', '\''])
    })
}

/// Whether `text`, what follows a `[`, is one quoted key and the `]`.
fn is_key(text: &str) -> bool {
    let text = text.trim_start();
    let Some(quote) = text.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
        return false;
    };
    let rest = text[1..].split_once(quote).map(|(_, rest)| rest);
    rest.is_some_and(|rest| rest.trim_start().starts_with(']'))
}

/// Whether `text` reaches the object `name` in a way that names none of its
/// fields: a loop over it, or a key it works out.
fn reads_whole(text: &str, name: &str) -> bool {
    text.match_indices(name).any(|(at, found)| {
        let part_of_a_word = |c: char| c.is_alphanumeric() || c == '_' || c == '.';
        if text[..at].chars().next_back().is_some_and(part_of_a_word) {
            return false;
        }
        let rest = text[at + found.len()..].trim_start_matches([' ', '\t']);
        let mut after = rest.chars();
        match after.next() {
            Some('.') => false,
            Some('[') => !is_key(after.as_str()),
            Some(c) => !(c.is_alphanumeric() || matches!(c, '_' | '/' | '-' | '\n')),
            None => false,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::RevisionId;
    use crate::secrets::InstallKey;
    use crate::selectors::HostIdentity;
    use rstest::rstest;

    const FLEET: &str = r#"version: 3
fleet:
  groups: { web: 'target.labels.role == "web"' }
  targets:
    dc: { driver: nomad, served_by: 'plugin.host == "pi"' }
    home: { driver: terraform, served_by: 'true' }
  state: { key: STATE }
vars:
  - values: { zone: example.com, unused: 1, full: '{{ vars.prefix }}.{{ vars.zone }}', prefix: a }
  - when: 'target.labels.role == "web"'
    values: { port: 80 }
  - file: vars/shared.yaml
secrets:
  TOKEN: { env: TOKEN }
  OTHER: { env: OTHER }
  STATE: { env: STATE }
"#;

    const WEB: &str = r#"spec:
  tasks:
    - file.template: { src: web.j2, dest: /etc/web }
    - command.run: { run: [echo, "{{ units['terraform/dns'].outputs.id }}"] }
"#;

    const TEMPLATE: &str = "{{ vars.full }} {{ vars.port }} {{ vars.shared }} {{ secrets.TOKEN }}";

    /// The digest of `host/web` on a host labelled `labels`, with `files`
    /// put over the repository.
    fn digest(files: &[(&str, &str)], labels: &[(&str, &str)], known: &[(&str, &str)]) -> Digest {
        let root = tempfile::tempdir().unwrap();
        let base = [
            ("buckle.yaml", FLEET),
            ("vars/shared.yaml", "shared: 1\nanother: 2\n"),
            ("host/web/unit.yaml", WEB),
            ("host/web/web.j2", TEMPLATE),
            ("host/db/unit.yaml", "spec: { tasks: [] }\n"),
            ("terraform/dns/unit.yaml", ""),
            ("terraform/dns/main.tf", "output \"id\" {\n  value = 1\n}\n"),
        ];
        for (path, content) in base.iter().chain(files) {
            let path = root.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        let revision = super::super::loader::load_dir(root.path(), RevisionId::new("r")).unwrap();
        let ctx = HostContext::new(HostIdentity {
            id: "pi".into(),
            labels: labels
                .iter()
                .map(|(k, v)| (k.to_string(), serde_json::json!(v)))
                .collect(),
        });
        let mut store = SecretStore::new();
        for (name, value) in known {
            match name.strip_prefix("dns.") {
                Some(output) => {
                    let value = StackOutput::Value(serde_json::json!(value));
                    store
                        .outputs_mut()
                        .insert("dns", [(output.to_owned(), value)].into());
                }
                None => store.insert(Secret::new(
                    *name,
                    value.to_string(),
                    &InstallKey::from_bytes([7; 32]),
                )),
            }
        }
        revision
            .module("web")
            .unwrap()
            .inputs(&revision)
            .on(&ctx, &store)
    }

    fn fleet(from: &str, to: &str) -> String {
        assert!(FLEET.contains(from), "{from}");
        FLEET.replace(from, to)
    }

    #[rstest]
    #[case::its_own_file("host/web/web.j2", "other", true)]
    #[case::a_new_file_of_its_own("host/web/more.conf", "x", true)]
    #[case::another_unit("host/db/unit.yaml", "spec: { tasks: [] }\n# x\n", false)]
    #[case::a_variable_file_entry_it_reads("vars/shared.yaml", "shared: 3\nanother: 2\n", true)]
    #[case::one_it_does_not("vars/shared.yaml", "shared: 1\nanother: 3\n", false)]
    fn a_unit_follows_the_files_it_is_made_of(
        #[case] path: &str,
        #[case] content: &str,
        #[case] changes: bool,
    ) {
        let changed = digest(&[(path, content)], &[], &[]);
        assert_eq!(changed != digest(&[], &[], &[]), changes);
    }

    #[rstest]
    #[case::a_variable_read_through_another("zone: example.com", "zone: example.org", true)]
    #[case::one_it_does_not_read("unused: 1", "unused: 2", false)]
    #[case::one_for_other_targets("port: 80", "port: 81", false)]
    #[case::the_rollout("version: 3", "version: 3\nrollout: { trigger: manual }", false)]
    fn a_unit_follows_the_variables_it_reads(
        #[case] from: &str,
        #[case] to: &str,
        #[case] changes: bool,
    ) {
        let changed = digest(&[("buckle.yaml", &fleet(from, to))], &[], &[]);
        assert_eq!(changed != digest(&[], &[], &[]), changes);
    }

    #[rstest]
    #[case::loop_over_all("{% for k in vars %}{{ k }}{% endfor %}", true)]
    #[case::computed_key("{{ vars[target.id] }}", true)]
    #[case::named_key("{{ vars['zone'] }}", false)]
    #[case::a_key_it_puts_together("{{ vars['port_' ~ target.id] }}", true)]
    #[case::another_word("/etc/vars/x {{ my_vars }}", false)]
    fn a_unit_that_names_no_variable_reads_them_all(#[case] text: &str, #[case] changes: bool) {
        let template = ("host/web/web.j2", text);
        let other = fleet("unused: 1", "unused: 2");
        let changed = digest(&[template, ("buckle.yaml", &other)], &[], &[]);
        assert_eq!(changed != digest(&[template], &[], &[]), changes);
    }

    #[rstest]
    #[case::a_secret_it_reads(&[("TOKEN", "a")], &[("TOKEN", "b")], true)]
    #[case::one_it_does_not(&[("OTHER", "a")], &[("OTHER", "b")], false)]
    #[case::an_output_it_reads(&[("dns.id", "a")], &[("dns.id", "b")], true)]
    #[case::one_it_does_not_read(&[("dns.x", "a")], &[("dns.x", "b")], false)]
    fn a_unit_follows_the_values_it_is_given(
        #[case] before: &[(&str, &str)],
        #[case] after: &[(&str, &str)],
        #[case] changes: bool,
    ) {
        assert_eq!(digest(&[], &[], before) != digest(&[], &[], after), changes);
    }

    #[test]
    fn a_targets_labels_count_where_they_decide_something() {
        let plain = digest(&[], &[], &[]);
        assert_eq!(digest(&[], &[("site", "home")], &[]), plain);
        assert_ne!(
            digest(&[], &[("role", "web")], &[]),
            plain,
            "another variable applies to it"
        );
        let reads = ("host/web/web.j2", "{{ target.labels.site }}");
        assert_ne!(
            digest(&[reads], &[("site", "home")], &[]),
            digest(&[reads], &[("site", "away")], &[])
        );
    }
}
