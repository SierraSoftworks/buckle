//! Tells a repository in the layout of Buckle 2 what to change. Nothing of
//! it is loaded: each old folder, key and name is listed once, so the move
//! can be made and checked in one go.

use crate::model::{Driver, Need, moved_key};
use crate::selectors::{references, renamed, trusted_name};
use serde_yaml::Value;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::LazyLock;

/// The old folders: the name, what its manifest was called, and the driver.
const OLD: [(&str, &str, Option<Driver>); 3] = [
    ("modules", "module.yaml", Some(Driver::Host)),
    // Nomad's or Kubernetes', by what it lists.
    ("workloads", "workload.yaml", None),
    ("stacks", "stack.yaml", Some(Driver::Terraform)),
];

/// What is inside `{{ }}` and `{% %}`.
static TEMPLATE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?s)\{\{.*?\}\}|\{%.*?%\}").expect("static regex compiles")
});
static OUTPUT: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r#"\bstacks\s*(?:\.\w|\[)"#).expect("static regex compiles")
});

const OLD_LAYOUT: &str =
    "This repository is in the layout of Buckle 2, which Buckle 3 does not read.";

/// A change that this many units need is listed once, for all of them.
const SHARED: usize = 3;

/// Whether `error` refuses a repository for its 2.x layout.
pub fn is_old_layout(error: &crate::Error) -> bool {
    error.message().starts_with(OLD_LAYOUT)
}

/// The error for a repository that is still in the old layout, or has parts
/// that are; `None` when it has none.
pub(super) fn refusal(root: &Path, fleet: &str) -> Option<crate::Error> {
    let yaml: Value = serde_yaml::from_str(fleet).unwrap_or_default();
    let old_version = yaml.get("version").and_then(Value::as_u64) == Some(2);
    let units: Vec<(String, &str, Option<Driver>)> = OLD
        .iter()
        .flat_map(|(folder, manifest, driver)| {
            super::loader::folders(&root.join(folder))
                .into_iter()
                .filter(move |id| root.join(folder).join(id).join(manifest).is_file())
                .map(move |id| (format!("{folder}/{id}"), *manifest, *driver))
        })
        .collect();
    if !old_version && units.is_empty() {
        return None;
    }

    let mut out = String::new();
    section(&mut out, "buckle.yaml", fleet_changes(&yaml, fleet));
    let changes: Vec<(String, Vec<String>)> = units
        .iter()
        .map(|(path, manifest, driver)| unit_changes(root, path, manifest, *driver))
        .collect();
    let mut shared: indexmap::IndexMap<&str, usize> = indexmap::IndexMap::new();
    for change in changes.iter().flat_map(|(_, c)| c) {
        *shared.entry(change).or_default() += 1;
    }
    shared.retain(|_, units| *units >= SHARED);
    section(
        &mut out,
        "In every unit that has it",
        shared.keys().map(|c| (*c).to_owned()).collect(),
    );
    for (title, changes) in &changes {
        let own: Vec<String> = changes
            .iter()
            .filter(|c| !shared.contains_key(c.as_str()))
            .cloned()
            .collect();
        let _ = write!(out, "\n{title}\n");
        for change in own {
            let _ = writeln!(out, "  - {change}");
        }
    }
    for id in super::loader::folders(&root.join("terraform")) {
        if !root.join("terraform").join(&id).join("unit.yaml").is_file() && !id.starts_with('_') {
            section(
                &mut out,
                &format!("terraform/{id} -> terraform/_shared/{id}"),
                vec![format!("units that use it read it as `../_shared/{id}`")],
            );
        }
    }
    for folder in ["schedules", "vars"] {
        for path in super::loader::walk(&root.join(folder)) {
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let mut changes = Vec::new();
            let yaml: Value = serde_yaml::from_str(&text).unwrap_or_default();
            for (key, example) in [("module", "host"), ("workload", "nomad")] {
                if let Some(id) = yaml.get(key).and_then(Value::as_str) {
                    changes.push(format!("`{key}: {id}` is now `unit: {example}/{id}`"));
                }
            }
            changes.extend(old_names(&text, &yaml));
            section(&mut out, &super::loader::shown(root, &path), changes);
        }
    }
    Some(crate::error::user(
        format!("{OLD_LAYOUT} What has to change:\n{}", out.trim_end()),
        &[
            "Move it in one commit, as https://buckle.sierrasoftworks.com/operations/upgrading.html#from-2-x-to-3-0 describes, and run `buckle validate` again.",
        ],
    ))
}

fn section(out: &mut String, title: &str, changes: Vec<String>) {
    if changes.is_empty() {
        return;
    }
    let _ = write!(out, "\n{title}\n");
    for change in changes {
        let _ = writeln!(out, "  - {change}");
    }
}

fn fleet_changes(yaml: &Value, text: &str) -> Vec<String> {
    let mut out = Vec::new();
    if yaml.get("version").and_then(Value::as_u64) == Some(2) {
        out.push("`version: 2` is now `version: 3`".to_owned());
    }
    let has = |path: &[&str]| path.iter().try_fold(yaml, |v, k| v.get(k)).is_some();
    let named = |section: Option<&Value>, key: &str| -> Vec<String> {
        section
            .and_then(Value::as_mapping)
            .into_iter()
            .flatten()
            .filter(|(_, v)| v.get(key).is_some())
            .filter_map(|(k, _)| k.as_str().map(str::to_owned))
            .collect()
    };
    let fleet = yaml.get("fleet");
    if has(&["fleet", "clusters"]) {
        out.push("`fleet.clusters` goes into `fleet.targets`: `kind` is `driver`, `executors` is `served_by`, `nodes` is `hosts`, and `api`, `ui`, `identity`, `cluster`, `namespaces`, `watch`, `pools` and `maintenance` go under `spec`".to_owned());
        for name in named(fleet.and_then(|f| f.get("clusters")), "trust") {
            out.push(format!("`trust` of the cluster `{name}` is now an entry of `fleet.issuers`, with its `subjects` in `served_by` (`plugin.issuer == \"{name}\" && plugin.subject == \"…\"`)"));
        }
    }
    if has(&["fleet", "runners"]) {
        out.push("`fleet.runners` goes into `fleet.targets` with `driver: terraform`: `hosts` is `served_by`, and `parallel` and `env` go under `spec`".to_owned());
    }
    if has(&["fleet", "stacks"]) {
        out.push("`fleet.stacks.state_key` is now `fleet.state.key`".to_owned());
    }
    for name in named(fleet.and_then(|f| f.get("identities")), "hosts") {
        out.push(format!(
            "`hosts` of the identity `{name}` is now `allow`, over `plugin.*`"
        ));
    }
    for name in named(yaml.get("secrets"), "hosts") {
        out.push(format!(
            "`hosts` of the secret `{name}` is now `allow`, over `plugin.*`"
        ));
    }
    out.extend(old_names(text, yaml));
    out
}

fn unit_changes(
    root: &Path,
    path: &str,
    manifest: &str,
    driver: Option<Driver>,
) -> (String, Vec<String>) {
    let text = std::fs::read_to_string(root.join(path).join(manifest)).unwrap_or_default();
    let yaml: Value = serde_yaml::from_str(&text).unwrap_or_default();
    let id = path.split_once('/').map_or(path, |(_, id)| id);
    let driver = driver.unwrap_or_else(|| {
        let kubernetes = text.contains(".yaml") || yaml.get("manifests").is_some();
        let nomad = text.contains(".hcl") || yaml.get("job").is_some();
        if kubernetes && !nomad {
            Driver::Kubernetes
        } else {
            Driver::Nomad
        }
    });
    let mut out = vec![format!("`{manifest}` is now `unit.yaml`")];
    if driver != Driver::Terraform && root.join(path).join("files").is_dir() {
        out.push("what is in `files/` goes beside it".to_owned());
    }
    let keys = yaml.as_mapping().into_iter().flatten();
    for key in keys.filter_map(|(k, _)| k.as_str()) {
        if let Some(instead) = moved_key(key) {
            out.push(format!("`{key}`: {instead}"));
        }
    }
    for need in yaml
        .get("needs")
        .and_then(Value::as_sequence)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        // A bare name meant a unit of the same kind.
        if !need.contains([':', '/']) {
            out.push(format!("`needs: {need}` is now `{driver}/{need}`"));
        } else if let Err(why) = need.parse::<Need>() {
            out.push(format!("`needs`: {why}"));
        }
    }
    if let Some(policy) = yaml.get("removal").and_then(|r| r.get("policy")) {
        out.push(match policy.as_str() {
            Some("leave") => "`removal: { policy: leave }` is now `removal: keep`".to_owned(),
            _ => "`removal: { policy: cleanup }` is now `removal: remove`".to_owned(),
        });
    }
    for (old, new) in [("stop", "remove"), ("destroy", "purge")] {
        if yaml.get("removal").and_then(Value::as_str) == Some(old) {
            out.push(format!("`removal: {old}` is now `removal: {new}`"));
        }
    }
    let mut nested = Vec::new();
    entries(&yaml, &mut nested);
    for (key, value) in nested {
        match (key, value.as_str()) {
            ("removal", Some(old @ ("cleanup" | "leave"))) => {
                let new = if old == "leave" { "keep" } else { "remove" };
                out.push(format!("`removal: {old}` of a task is now `{new}`"));
            }
            ("notify", _) => {
                let mut names = Vec::new();
                super::validate::yaml_strings(value, &mut names);
                for name in names.into_iter().filter(|n| n.contains(':')) {
                    out.push(format!("`notify: {name}` is now `host/{name}`"));
                }
            }
            _ => {}
        }
    }
    out.extend(
        old_names(&text, &yaml)
            .into_iter()
            .map(|change| format!("{manifest} {change}")),
    );
    for file in super::loader::walk(&root.join(path)) {
        if file.extension().is_none_or(|e| e != "j2") {
            continue;
        }
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        let shown = super::loader::shown(&root.join(path), &file);
        out.extend(
            old_names(&text, &Value::Null)
                .into_iter()
                .map(|change| format!("{shown} {change}")),
        );
    }
    let mut seen = std::collections::BTreeSet::new();
    out.retain(|change| seen.insert(change.clone()));
    (format!("{path} -> {driver}/{id}"), out)
}

/// Every `key: value` of `yaml`, at any depth.
fn entries<'a>(yaml: &'a Value, out: &mut Vec<(&'a str, &'a Value)>) {
    match yaml {
        Value::Mapping(map) => {
            for (k, v) in map {
                out.extend(k.as_str().map(|k| (k, v)));
                entries(v, out);
            }
        }
        Value::Sequence(items) => items.iter().for_each(|v| entries(v, out)),
        _ => {}
    }
}

/// The names of 2.x that the templates in `text` and the selectors in its
/// `yaml` read, each with the lines it is on and what it is now.
fn old_names(text: &str, yaml: &Value) -> Vec<String> {
    let mut found: BTreeMap<String, String> = BTreeMap::new();
    let mut trusted: BTreeMap<String, String> = BTreeMap::new();
    let mut read = |source: &str| {
        for key in references(source) {
            if let Some(new) = renamed(&key) {
                found.insert(key, new);
            }
        }
    };
    let mut nested = Vec::new();
    entries(yaml, &mut nested);
    let groups = yaml.get("fleet").and_then(|f| f.get("groups"));
    for (key, value) in nested {
        let Some(source) = value.as_str() else {
            continue;
        };
        match key {
            "when" | "select" | "nodes" | "expr" => read(source),
            "executors" | "hosts" => trusted.extend(
                references(source)
                    .into_iter()
                    .filter_map(|key| Some((key.clone(), trusted_name(renamed(&key)?)))),
            ),
            _ => {}
        }
    }
    for (_, value) in groups.and_then(Value::as_mapping).into_iter().flatten() {
        read(value.as_str().unwrap_or_default());
    }
    for m in TEMPLATE.find_iter(text) {
        read(m.as_str());
    }
    let lines = |found: &dyn Fn(&str) -> bool| {
        let numbers: Vec<String> = text
            .lines()
            .enumerate()
            .filter(|(_, l)| !l.trim_start().starts_with('#') && found(l))
            .map(|(i, _)| (i + 1).to_string())
            .collect();
        match numbers.len() {
            0 => String::new(),
            1 => format!("line {}: ", numbers[0]),
            _ => format!("lines {}: ", numbers.join(", ")),
        }
    };
    let mut out: Vec<String> = found
        .iter()
        .map(|(old, new)| {
            let at = lines(&|l| references_raw(l, old));
            format!("{at}`{old}` is now `{new}`")
        })
        .collect();
    out.extend(trusted.iter().map(|(old, new)| {
        let at = lines(&|l| references_raw(l, old) && SERVES.is_match(l));
        format!("{at}`{old}` is now `{new}` in `served_by` and `allow`")
    }));
    if TEMPLATE
        .find_iter(text)
        .any(|m| OUTPUT.is_match(m.as_str()))
    {
        let at = lines(&|l| OUTPUT.is_match(l));
        out.push(format!(
            "{at}`stacks.NAME.outputs.KEY` is now `units['terraform/NAME'].outputs.KEY`; put a value that holds it in double quotes"
        ));
    }
    out
}

/// Whether `line` has `key`, whole.
fn references_raw(line: &str, key: &str) -> bool {
    let line = line.to_ascii_lowercase();
    line.match_indices(key).any(|(i, _)| {
        let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.';
        !line[..i].ends_with(word) && !line[i + key.len()..].starts_with(word)
    })
}

/// A line that says who may serve a target or hold a secret.
static SERVES: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\b(executors|hosts)\s*:").expect("static regex compiles"));

#[cfg(test)]
mod tests {
    use crate::engine::loader::load_dir;
    use crate::plan::RevisionId;

    fn refused(files: &[(&str, &str)]) -> String {
        let repo = tempfile::tempdir().unwrap();
        for (path, content) in files {
            let path = repo.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        let err = load_dir(repo.path(), RevisionId::new("r")).unwrap_err();
        assert!(err.is(crate::error::Kind::User));
        err.message()
    }

    #[test]
    fn a_v2_repository_is_refused_with_everything_it_has_to_change() {
        let message = refused(&[
            (
                "buckle.yaml",
                "version: 2\nfleet:\n  clusters:\n    home: { kind: nomad, nodes: 'host.groups contains \"n\"' }\n  runners:\n    pi: { host: pi }\n",
            ),
            (
                "modules/nomad/module.yaml",
                "name: nomad\nneeds: [docker]\ntasks:\n  - file.template: { src: n.j2, dest: /n }\n    notify: [docker:restart]\n",
            ),
            ("modules/nomad/files/n.j2", "a\n{{ host.id }}\n"),
            (
                "workloads/web/workload.yaml",
                "name: web\nneeds: ['stack:dns']\nwhen: 'cluster.kind == \"nomad\"'\nresources: [web.nomad.hcl]\n",
            ),
            (
                "stacks/dns/stack.yaml",
                "name: dns\nrunner: pi\nenv: { A: '{{ stacks.other.outputs.x }}' }\n",
            ),
            ("terraform/record/main.tf", ""),
            (
                "schedules/s.yaml",
                "cron: '0 1 * * *'\nmodule: nomad\naction: a\n",
            ),
        ]);
        for expected in [
            "host/nomad",
            "nomad/web",
            "terraform/dns",
            "terraform/_shared/record",
            "fleet.targets",
            "`version: 3`",
            "host/docker",
            "terraform/dns",
            "line 2: `host.id` is now `target.id`",
            "target.driver",
            "units['terraform/NAME'].outputs.KEY",
            "schedules/s.yaml",
        ] {
            assert!(message.contains(expected), "{expected}: {message}");
        }
    }

    #[test]
    fn an_old_manifest_is_refused_beside_a_new_buckle_yaml() {
        let message = refused(&[
            ("buckle.yaml", "version: 3\n"),
            ("modules/a/module.yaml", "name: a\n"),
            ("host/b/unit.yaml", ""),
        ]);
        assert!(message.contains("host/a"), "{message}");
    }
}
