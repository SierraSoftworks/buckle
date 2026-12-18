//! OpenTofu's plan (`tofu show -json`) as a module plan: one step for each
//! resource and changed output, with values as they may be shown.
//!
//! What the plan says of a value is kept: one marked sensitive is shown as a
//! fingerprint, and one only known after the apply says so. A changed value
//! therefore always changes the plan's digest, which an approval holds to.

use buckle_core::plan::{Diff, ModulePlan, Planned, ResourceKey, Step, TaskRef};
use buckle_core::secrets::redact::Redactor;
use buckle_core::secrets::{InstallKey, Redacted, Secret, SecretStore};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

/// The kind of the steps that stand for outputs.
pub(crate) const OUTPUT: &str = "output";

/// Shorter sensitive values are hidden where the plan marks them, but not
/// searched for elsewhere: `"on"` is in too many other words.
const SEARCHED: usize = 6;

#[derive(Debug, Deserialize)]
pub(crate) struct TofuPlan {
    #[serde(default)]
    variables: BTreeMap<String, Variable>,
    #[serde(default)]
    resource_changes: Vec<ResourceChange>,
    #[serde(default)]
    resource_drift: Vec<ResourceChange>,
    #[serde(default)]
    output_changes: BTreeMap<String, Change>,
    #[serde(default)]
    configuration: Configuration,
}

#[derive(Debug, Deserialize)]
struct Variable {
    #[serde(default)]
    value: Value,
}

#[derive(Debug, Default, Deserialize)]
struct Configuration {
    #[serde(default)]
    root_module: RootModule,
}

#[derive(Debug, Default, Deserialize)]
struct RootModule {
    #[serde(default)]
    variables: BTreeMap<String, DeclaredVariable>,
}

#[derive(Debug, Deserialize)]
struct DeclaredVariable {
    #[serde(default)]
    sensitive: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ResourceChange {
    pub address: String,
    /// The address the state knows it by, when a `moved` block renames it.
    #[serde(default)]
    previous_address: Option<String>,
    /// `managed`, or `data` for a data source.
    #[serde(default)]
    mode: String,
    #[serde(rename = "type", default)]
    kind: String,
    /// Set for what an interrupted replacement left behind.
    #[serde(default)]
    pub deposed: Option<String>,
    pub change: Change,
    #[serde(default)]
    action_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Change {
    pub actions: Vec<Action>,
    #[serde(default)]
    before: Value,
    #[serde(default)]
    after: Value,
    #[serde(default)]
    after_unknown: Value,
    #[serde(default)]
    before_sensitive: Value,
    #[serde(default)]
    after_sensitive: Value,
    /// The attributes that cannot be changed in place.
    #[serde(default)]
    replace_paths: Vec<Vec<Value>>,
    #[serde(default)]
    importing: Option<Importing>,
}

#[derive(Debug, Deserialize)]
struct Importing {
    #[serde(default)]
    id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Action {
    NoOp,
    Read,
    Create,
    Update,
    Delete,
    Forget,
    #[serde(other)]
    Other,
}

impl ResourceChange {
    /// The step's key: the address, told apart from the resource proper when
    /// it is a leftover.
    pub fn key(&self) -> String {
        match &self.deposed {
            Some(id) => format!("{} (deposed {id})", self.address),
            None => self.address.clone(),
        }
    }

    pub fn is_managed(&self) -> bool {
        self.mode != "data"
    }
}

impl TofuPlan {
    pub fn parse(json: &str) -> Option<TofuPlan> {
        serde_json::from_str(json).ok()
    }

    /// The resources the plan names, in its order.
    pub fn resources(&self) -> impl Iterator<Item = &ResourceChange> {
        self.resource_changes.iter().filter(|r| r.is_managed())
    }

    /// `known` and every value the plan marks as sensitive. OpenTofu marks a
    /// value where the configuration or the provider does, and its copies
    /// (what a resource computes from it) go unmarked.
    pub fn sensitive_values(&self, known: &SecretStore, key: &InstallKey) -> SecretStore {
        let mut found: Vec<(String, String)> = Vec::new();
        for (name, variable) in &self.variables {
            let declared = self.configuration.root_module.variables.get(name);
            if declared.is_some_and(|d| d.sensitive) {
                collect(
                    &variable.value,
                    &Value::Bool(true),
                    &format!("var.{name}"),
                    &mut found,
                );
            }
        }
        let resources = self
            .resource_changes
            .iter()
            .map(|r| (r.address.clone(), &r.change));
        let outputs = self
            .output_changes
            .iter()
            .map(|(name, change)| (format!("output.{name}"), change));
        for (at, change) in resources.chain(outputs) {
            collect(&change.before, &change.before_sensitive, &at, &mut found);
            collect(&change.after, &change.after_sensitive, &at, &mut found);
        }
        let mut store = known.clone();
        for (mut name, value) in found {
            if value.chars().count() < SEARCHED {
                continue;
            }
            // An attribute that changes has two values to hide.
            while store
                .get(&name)
                .is_some_and(|s| *s != Secret::new(name.as_str(), value.clone(), key))
            {
                name.push('\'');
            }
            store.insert(Secret::new(name, value, key));
        }
        store
    }

    /// The plan of the module `stack`.
    pub fn module_plan(&self, stack: &str, shown: &Shown<'_>) -> ModulePlan {
        let resources = self.resources().map(|r| {
            let planned = shown.resource(r);
            step(stack, &r.kind, r.key(), planned)
        });
        let outputs = self.output_changes.iter().filter_map(|(name, change)| {
            let planned = shown.output(name, change);
            planned
                .is_change()
                .then(|| step(stack, OUTPUT, name.clone(), planned))
        });
        ModulePlan {
            module: stack.to_owned(),
            needs: Vec::new(),
            steps: resources.chain(outputs).collect(),
            handlers: Vec::new(),
            provides_facts: Vec::new(),
        }
    }

    /// What was changed outside Buckle, where this plan would change it
    /// again.
    pub fn drift_warnings(&self) -> Vec<String> {
        let changes = |address: &str| {
            self.resources()
                .any(|r| r.address == address && r.change.actions != [Action::NoOp])
        };
        self.resource_drift
            .iter()
            .filter(|r| r.is_managed() && changes(&r.address))
            .map(|r| {
                if r.change.actions.contains(&Action::Delete) {
                    return format!("{} was removed outside Buckle.", r.address);
                }
                let names = r.change.changed_attributes();
                format!(
                    "{} was changed outside Buckle ({}).",
                    r.address,
                    listed(&names)
                )
            })
            .collect()
    }
}

impl Change {
    /// Names of the top-level attributes that differ.
    fn changed_attributes(&self) -> Vec<String> {
        let (Some(before), Some(after)) = (self.before.as_object(), self.after.as_object()) else {
            return Vec::new();
        };
        let mut names: Vec<String> = before
            .iter()
            .filter(|(k, v)| after.get(*k).unwrap_or(&Value::Null) != *v)
            .map(|(k, _)| k.clone())
            .collect();
        names.extend(after.keys().filter(|k| !before.contains_key(*k)).cloned());
        names
    }
}

fn step(stack: &str, kind: &str, key: String, planned: Planned) -> Step {
    Step {
        task: TaskRef {
            module: stack.to_owned(),
            id: key.clone(),
            kind: kind.to_owned(),
            name: None,
        },
        resource: ResourceKey::new(stack, kind, key),
        planned,
        locks: Vec::new(),
        notifies: Vec::new(),
        always_runs: false,
        removal: Default::default(),
        facts: None,
        display: None,
    }
}

/// The sensitive leaves of `value`, each with the path it lies at.
fn collect(value: &Value, sensitive: &Value, at: &str, out: &mut Vec<(String, String)>) {
    match (value, sensitive) {
        (Value::Null | Value::Bool(_), _) | (_, Value::Null | Value::Bool(false)) => {}
        (Value::Object(map), marks) => {
            for (k, v) in map {
                collect(v, child(marks, k), &format!("{at}.{k}"), out);
            }
        }
        (Value::Array(items), marks) => {
            for (i, v) in items.iter().enumerate() {
                collect(v, item(marks, i), &format!("{at}[{i}]"), out);
            }
        }
        (value, Value::Bool(true)) => out.push((at.to_owned(), text_of(value))),
        _ => {}
    }
}

/// The mark on an attribute; `true` marks everything beneath it.
fn child<'a>(marks: &'a Value, key: &str) -> &'a Value {
    match marks {
        Value::Object(map) => map.get(key).unwrap_or(&Value::Null),
        other => other,
    }
}

fn item(marks: &Value, index: usize) -> &Value {
    match marks {
        Value::Array(items) => items.get(index).unwrap_or(&Value::Null),
        other => other,
    }
}

fn text_of(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// How a plan's values are shown.
pub(crate) struct Shown<'a> {
    /// Hides the secrets Buckle handed over.
    pub declared: &'a Redactor,
    /// Hides those and every value the plan marks as sensitive.
    pub redactor: &'a Redactor,
    /// Fingerprints sensitive values.
    pub key: &'a InstallKey,
}

/// A value as it may be shown.
#[derive(Debug, PartialEq)]
enum View {
    /// Shown as it stands: a scalar, a fingerprint, "known after apply".
    Word(String),
    Text(String),
    List(Vec<View>),
    Map(BTreeMap<String, View>),
}

const UNKNOWN: &str = "(known after apply)";

impl Shown<'_> {
    fn resource(&self, r: &ResourceChange) -> Planned {
        use Action::*;
        let change = &r.change;
        // What happens to the resource's record beside any change to it.
        let mut notes = Vec::new();
        if let Some(importing) = &change.importing {
            notes.push(match &importing.id {
                Some(id) => format!("import {}", self.redactor.redact(id).into_inner()),
                None => "import it".to_owned(),
            });
        }
        if let Some(from) = r.previous_address.as_ref().filter(|p| **p != r.address) {
            notes.push(format!("rename it from {from}"));
        }
        let with_notes = |summary: String| {
            let mut all = notes.clone();
            all.push(summary);
            all.join(", then ")
        };
        let before = self.view(
            &change.before,
            &change.before_sensitive,
            &Value::Null,
            &r.address,
        );
        let after = self.view(
            &change.after,
            &change.after_sensitive,
            &change.after_unknown,
            &r.address,
        );
        match change.actions.as_slice() {
            [NoOp] | [] if notes.is_empty() => Planned::NoOp,
            [NoOp] | [] => Planned::change(Diff::Opaque {
                summary: notes.join(", then "),
            }),
            [Create] => Planned::change(Diff::Create {
                summary: with_notes("create".into()),
                preview: Some(Redacted::plain(attributes(&after))),
            }),
            [Update] => {
                let (names, unified) = self.compare(&before, &after);
                let summary = if names.is_empty() {
                    "update".to_owned()
                } else {
                    format!("update {}", listed(&names))
                };
                Planned::change(Diff::Update {
                    summary: with_notes(summary),
                    unified,
                })
            }
            [Delete] => Planned::change(Diff::Delete {
                summary: match &r.deposed {
                    Some(_) => "delete what an interrupted replacement left behind".into(),
                    None => format!("delete{}", why_deleted(r.action_reason.as_deref())),
                },
            }),
            [Delete, Create] | [Create, Delete] => {
                let (_, unified) = self.compare(&before, &after);
                let order = if change.actions[0] == Create {
                    "replace, creating the new one first"
                } else {
                    "replace"
                };
                Planned::change(Diff::Replace {
                    summary: with_notes(format!("{order}{}", why_replaced(r))),
                    unified,
                })
            }
            [Forget] => Planned::change(Diff::Opaque {
                summary: "stop managing it, leaving it in place".into(),
            }),
            // An action this version does not know is never waved through.
            actions => Planned::change(Diff::Delete {
                summary: format!("an action Buckle does not know: {actions:?}"),
            }),
        }
    }

    fn output(&self, name: &str, change: &Change) -> Planned {
        use Action::*;
        let at = format!("output.{name}");
        let wrap = |view: Option<View>| Some(View::Map(BTreeMap::from([(name.to_owned(), view?)])));
        let before = self.view(&change.before, &change.before_sensitive, &Value::Null, &at);
        let after = self.view(
            &change.after,
            &change.after_sensitive,
            &change.after_unknown,
            &at,
        );
        match change.actions.as_slice() {
            [NoOp] | [] => Planned::NoOp,
            [Create] => Planned::change(Diff::Create {
                summary: "publish".into(),
                preview: Some(Redacted::plain(attributes(&wrap(after)))),
            }),
            // Not a delete: nothing but Buckle's own record goes.
            [Delete] => Planned::change(Diff::Opaque {
                summary: "stop publishing it".into(),
            }),
            _ => Planned::change(Diff::Update {
                summary: "publish a new value".into(),
                unified: self.compare(&wrap(before), &wrap(after)).1,
            }),
        }
    }

    /// `value` with its sensitive and unknown parts replaced; `None` for
    /// null.
    fn view(&self, value: &Value, sensitive: &Value, unknown: &Value, at: &str) -> Option<View> {
        if *unknown == Value::Bool(true) {
            return Some(View::Word(UNKNOWN.into()));
        }
        if *sensitive == Value::Bool(true) && !value.is_null() {
            return Some(View::Word(self.fingerprint(value, at)));
        }
        Some(match value {
            Value::Object(map) => {
                let unknown_only = unknown
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(k, _)| k)
                    .filter(|k| !map.contains_key(*k));
                View::Map(
                    map.keys()
                        .chain(unknown_only)
                        .filter_map(|k| {
                            let value = map.get(k).unwrap_or(&Value::Null);
                            let at = format!("{at}.{k}");
                            let view =
                                self.view(value, child(sensitive, k), child(unknown, k), &at)?;
                            Some((self.redactor.redact(k).into_inner(), view))
                        })
                        .collect(),
                )
            }
            Value::Array(items) => {
                let length = items.len().max(unknown.as_array().map_or(0, Vec::len));
                View::List(
                    (0..length)
                        .map(|i| {
                            let value = items.get(i).unwrap_or(&Value::Null);
                            let at = format!("{at}[{i}]");
                            self.view(value, item(sensitive, i), item(unknown, i), &at)
                                .unwrap_or(View::Word("null".into()))
                        })
                        .collect(),
                )
            }
            Value::String(s) => View::Text(self.redactor.redact(s).into_inner()),
            // An attribute whose value is not known, beneath one that is.
            Value::Null if unknown.is_object() || unknown.is_array() => View::Word(UNKNOWN.into()),
            Value::Null => return None,
            other => View::Word(other.to_string()),
        })
    }

    /// A sensitive value's fingerprint: that of the secret it is, when it is
    /// one Buckle handed over.
    fn fingerprint(&self, value: &Value, at: &str) -> String {
        let text = text_of(value);
        let token = Secret::new("", text.clone(), self.key).fingerprint();
        let known = self.declared.redact(&text).into_inner();
        let is_one_token = known.starts_with('\u{ab}')
            && known.ends_with('\u{bb}')
            && known.matches('\u{ab}').count() == 1;
        if is_one_token {
            known
        } else {
            format!("\u{ab}secret:{at}@{token}\u{bb}")
        }
    }

    /// The names of the attributes that differ, and how, showing only those.
    fn compare(
        &self,
        before: &Option<View>,
        after: &Option<View>,
    ) -> (Vec<String>, Option<Redacted<String>>) {
        let empty = BTreeMap::new();
        let (before, after) = (as_map(before, &empty), as_map(after, &empty));
        let mut old = String::new();
        let mut new = String::new();
        let (mut known, mut computed) = (Vec::new(), Vec::new());
        let mut names: Vec<&String> = before.keys().chain(after.keys()).collect();
        names.sort();
        names.dedup();
        for name in names {
            let (was, is) = (before.get(name), after.get(name));
            if was == is {
                continue;
            }
            if let Some(view) = was {
                write_attribute(&mut old, name, view, 0);
            }
            if let Some(view) = is {
                write_attribute(&mut new, name, view, 0);
            }
            match is {
                Some(View::Word(w)) if w == UNKNOWN => computed.push(name.clone()),
                _ => known.push(name.clone()),
            }
        }
        let diff = (old != new).then(|| {
            match Diff::unified("", &Redacted::plain(old), &Redacted::plain(new)) {
                Diff::Update { unified, .. } => unified,
                _ => None,
            }
        });
        // What the provider will compute anew says little about the change.
        let names = if known.is_empty() { computed } else { known };
        (names, diff.flatten())
    }
}

fn as_map<'a>(
    view: &'a Option<View>,
    empty: &'a BTreeMap<String, View>,
) -> &'a BTreeMap<String, View> {
    match view {
        Some(View::Map(map)) => map,
        _ => empty,
    }
}

fn attributes(view: &Option<View>) -> String {
    let mut out = String::new();
    for (name, view) in as_map(view, &BTreeMap::new()) {
        write_attribute(&mut out, name, view, 0);
    }
    out
}

fn write_attribute(out: &mut String, name: &str, view: &View, depth: usize) {
    let plain = name
        .chars()
        .all(|c| c.is_alphanumeric() || c == '_' || c == '-');
    out.push_str(&"  ".repeat(depth));
    if plain {
        out.push_str(name);
    } else {
        out.push_str(&format!("{name:?}"));
    }
    out.push_str(" = ");
    write_view(out, view, depth);
    out.push('\n');
}

/// Writes a value the way a `.tf` file would, a line for each part.
fn write_view(out: &mut String, view: &View, depth: usize) {
    let indent = "  ".repeat(depth);
    match view {
        View::Word(word) => out.push_str(word),
        View::Text(text) if text.trim_end_matches('\n').contains('\n') => {
            out.push_str("<<EOT\n");
            for line in text.lines() {
                out.push_str(&format!("{indent}  {line}\n"));
            }
            out.push_str(&format!("{indent}EOT"));
        }
        View::Text(text) => out.push_str(&serde_json::json!(text).to_string()),
        View::List(items) if items.is_empty() => out.push_str("[]"),
        View::List(items) => {
            out.push_str("[\n");
            for item in items {
                out.push_str(&format!("{indent}  "));
                write_view(out, item, depth + 1);
                out.push_str(",\n");
            }
            out.push_str(&format!("{indent}]"));
        }
        View::Map(map) if map.is_empty() => out.push_str("{}"),
        View::Map(map) => {
            out.push_str("{\n");
            for (name, view) in map {
                write_attribute(out, name, view, depth + 1);
            }
            out.push_str(&format!("{indent}}}"));
        }
    }
}

/// `a, b, c and 2 more`.
fn listed(names: &[String]) -> String {
    const SHOWN: usize = 4;
    let shown = names[..names.len().min(SHOWN)].join(", ");
    match names.len().saturating_sub(SHOWN) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

/// Why a resource must be replaced, as the rest of a sentence.
fn why_replaced(r: &ResourceChange) -> String {
    let mut names: Vec<String> = r
        .change
        .replace_paths
        .iter()
        .filter_map(|path| path.first())
        .map(text_of)
        .collect();
    names.dedup();
    match r.action_reason.as_deref() {
        Some("replace_because_tainted") => ": the last attempt to create it failed".into(),
        Some("replace_by_request" | "replace_by_triggers") => {
            ": something it is replaced with changes".into()
        }
        _ if !names.is_empty() => {
            format!(": {} cannot be changed in place", listed(&names))
        }
        _ => String::new(),
    }
}

fn why_deleted(reason: Option<&str>) -> &'static str {
    match reason {
        Some("delete_because_no_resource_config" | "delete_because_no_module") => {
            ": the .tf files no longer declare it"
        }
        Some(
            "delete_because_count_index"
            | "delete_because_each_key"
            | "delete_because_wrong_repetition",
        ) => ": its `count` or `for_each` no longer includes it",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use rstest::rstest;
    use serde_json::json;

    const KEY: [u8; 32] = [9; 32];

    fn module(plan: Value) -> ModulePlan {
        let key = InstallKey::from_bytes(KEY);
        let mut known = SecretStore::new();
        known.insert(Secret::new("CF", "cf-t0ken".into(), &key));
        let tofu = TofuPlan::parse(&plan.to_string()).unwrap();
        let shown = Shown {
            declared: &Redactor::new(&known),
            redactor: &Redactor::new(&tofu.sensitive_values(&known, &key)),
            key: &key,
        };
        tofu.module_plan("dns", &shown)
    }

    /// The step of the only resource, `x.a`, with `change` and whatever
    /// `more` says of it.
    fn planned(change: Value, more: Value) -> Planned {
        let mut resource =
            json!({ "address": "x.a", "mode": "managed", "type": "x", "change": change });
        for (k, v) in more.as_object().unwrap() {
            resource[k] = v.clone();
        }
        let mut plan = module(json!({ "resource_changes": [resource] }));
        plan.steps.remove(0).planned
    }

    #[rstest]
    #[case::nothing(json!({"actions": ["no-op"]}), json!({}), "noop", "")]
    #[case::renamed(json!({"actions": ["no-op"]}), json!({"previous_address": "x.b"}), "opaque", "x.b")]
    #[case::imported(json!({"actions": ["no-op"], "importing": {"id": "z1"}}), json!({}), "opaque", "import z1")]
    #[case::imported_and_changed(
        json!({"actions": ["update"], "importing": {"id": "z1"}, "before": {"a": 1}, "after": {"a": 2}}),
        json!({}),
        "update",
        "import z1, then update a"
    )]
    #[case::forgotten(json!({"actions": ["forget"]}), json!({}), "opaque", "in place")]
    #[case::deleted(
        json!({"actions": ["delete"]}),
        json!({"action_reason": "delete_because_no_resource_config"}),
        "delete",
        "no longer declare"
    )]
    #[case::replaced(
        json!({"actions": ["create", "delete"], "replace_paths": [["name"]]}),
        json!({}),
        "replace",
        "new one first: name cannot"
    )]
    #[case::from_a_later_version(json!({"actions": ["renew"]}), json!({}), "delete", "does not know")]
    fn an_action_is_described(
        #[case] change: Value,
        #[case] more: Value,
        #[case] kind: &str,
        #[case] says: &str,
    ) {
        let planned = planned(change, more);
        let json = serde_json::to_value(&planned).unwrap();
        let actual = json["diff"]["kind"].as_str().unwrap_or("noop");
        assert_eq!(actual, kind);
        let summary = json["diff"]["summary"].as_str().unwrap_or_default();
        assert!(summary.contains(says), "{summary}");
    }

    fn text(planned: &Planned) -> &str {
        match planned {
            Planned::Change {
                diff: Diff::Create {
                    preview: Some(t), ..
                },
            } => t.get(),
            Planned::Change {
                diff: Diff::Update {
                    unified: Some(t), ..
                },
            } => t.get(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_new_resource_is_written_out() {
        let planned = planned(
            json!({
                "actions": ["create"],
                "after": {
                    "name": "www", "ttl": 300, "comment": null, "tags": {"a b": "c"},
                    "rules": [{"port": 80}], "script": "one\ntwo\n",
                },
                "after_unknown": {"id": true, "rules": [{"id": true}]},
            }),
            json!({}),
        );
        assert_eq!(
            text(&planned),
            r#"id = (known after apply)
name = "www"
rules = [
  {
    id = (known after apply)
    port = 80
  },
]
script = <<EOT
  one
  two
EOT
tags = {
  "a b" = "c"
}
ttl = 300
"#
        );
    }

    #[test]
    fn an_update_shows_only_what_differs() {
        let planned = planned(
            json!({
                "actions": ["update"],
                "before": {"name": "www", "ttl": 300, "etag": "1"},
                "after": {"name": "www", "ttl": 60},
                "after_unknown": {"etag": true},
            }),
            json!({}),
        );
        let text = text(&planned);
        assert!(text.contains("-ttl = 300") && text.contains("+ttl = 60"));
        assert!(!text.contains("www"), "{text}");
        let Planned::Change { diff } = &planned else {
            unreachable!()
        };
        assert_eq!(diff.summary(), "update ttl");
    }

    /// Neither a marked value nor an unmarked copy of it is shown, and a
    /// change of one changes the plan.
    #[test]
    fn a_sensitive_value_shows_as_a_fingerprint() {
        let plan = |password: &str| {
            planned(
                json!({
                    "actions": ["update"],
                    "before": {"password": "old-pass", "copy": "x old-pass", "token": "cf-t0ken"},
                    "after": {"password": password, "copy": format!("x {password}"), "token": "new cf-t0ken"},
                    "before_sensitive": {"password": true},
                    "after_sensitive": {"password": true},
                }),
                json!({}),
            )
        };
        let planned = plan("new-pass");
        let shown = text(&planned);
        for hidden in ["old-pass", "new-pass", "cf-t0ken"] {
            assert!(!shown.contains(hidden), "{shown}");
        }
        assert!(shown.contains("secret:x.a.password@") && shown.contains("secret:CF@"));
        assert_eq!(planned, plan("new-pass"));
        assert_ne!(planned, plan("other-pass"));
    }

    #[test]
    fn data_sources_and_unchanged_outputs_are_left_out() {
        let plan = module(json!({
            "resource_changes": [
                {"address": "data.x.a", "mode": "data", "type": "x", "change": {"actions": ["read"]}},
                {"address": "x.a", "mode": "managed", "type": "x", "change": {"actions": ["no-op"]}},
                {"address": "x.a", "mode": "managed", "type": "x", "deposed": "1a", "change": {"actions": ["delete"]}},
            ],
            "output_changes": {
                "same": {"actions": ["no-op"], "before": 1, "after": 1},
                "gone": {"actions": ["delete"], "before": 1},
                "new": {"actions": ["create"], "after_unknown": true},
            },
        }));
        let steps: Vec<(&str, bool)> = plan
            .steps
            .iter()
            .map(|s| {
                let destructive =
                    matches!(&s.planned, Planned::Change { diff } if diff.is_destructive());
                (s.resource.key.as_str(), destructive)
            })
            .collect();
        assert_eq!(
            steps,
            [
                ("x.a", false),
                ("x.a (deposed 1a)", true),
                ("gone", false),
                ("new", false)
            ]
        );
    }

    #[test]
    fn drift_is_reported_where_the_plan_undoes_it() {
        let drifted = |address: &str| {
            json!({"address": address, "mode": "managed", "type": "x", "change": {
                "actions": ["update"], "before": {"ttl": 1, "n": 1}, "after": {"ttl": 2, "n": 1},
            }})
        };
        let plan = json!({
            "resource_drift": [drifted("x.a"), drifted("x.b")],
            "resource_changes": [
                {"address": "x.a", "mode": "managed", "type": "x", "change": {"actions": ["update"]}},
                {"address": "x.b", "mode": "managed", "type": "x", "change": {"actions": ["no-op"]}},
            ],
        });
        assert_eq!(
            TofuPlan::parse(&plan.to_string()).unwrap().drift_warnings(),
            ["x.a was changed outside Buckle (ttl)."]
        );
    }
}
