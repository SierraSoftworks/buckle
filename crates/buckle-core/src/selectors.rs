//! The filt-rs context for a target: everything a `when:` selector, a group
//! definition or a phase selector may reference, as flat dotted keys. They
//! are the same for every driver:
//!
//! * `target.id`, `target.driver`, `target.labels.<k>`, `target.groups`
//!   (tuple) and `target.facts.<path.to.leaf>` (facts tree, leaves only;
//!   objects are null)
//! * `unit.id`, `unit.path` (`nomad/grafana`), `unit.driver` and
//!   `unit.labels.<k>`, where there is a unit: in the unit itself, and for a
//!   placement in groups and phases. A host is rolled out as a whole, so
//!   they are null there.
//! * `vars.<name>` (scalars and lists)
//! * `secrets.<name>` (a redacting secret value), `secrets.<name>.present`, `secrets.<name>.fingerprint`
//! * `task.kind`, `task.id`, `task.tags` when evaluating inside a task
//!
//! What decides trust (who may serve a target, hold a secret or a token)
//! reads `plugin.*` alone: see [`PluginIdentity`].

use crate::model::{Driver, UnitId};
use crate::secrets::SecretStore;
use crate::{FilterValue, Filterable};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, LazyLock};

/// What a rollout deploys to: a host (an enrolled agent), a cluster (a
/// virtual target an executor speaks for), a workload placement (one
/// workload on one cluster, the unit a rollout moves clusters by) or a
/// Terraform stack (run by a host of its runner).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    #[default]
    Host,
    Cluster,
    Workload,
    Stack,
}

impl TargetKind {
    /// Whether the target lives on a cluster (a cluster row or a placement).
    pub fn on_cluster(self) -> bool {
        matches!(self, TargetKind::Cluster | TargetKind::Workload)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            TargetKind::Host => "host",
            TargetKind::Cluster => "cluster",
            TargetKind::Workload => "workload",
            TargetKind::Stack => "stack",
        }
    }
}

impl std::fmt::Display for TargetKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The fact a host's verified tags are read through. For a host the server
/// authenticated over the tailnet, the server puts the tags its own
/// tailscaled reports here, in place of what the agent says.
pub const VERIFIED_TAGS_FACT: &str = "tailscale.tags";

static QUOTED: LazyLock<regex::Regex> = LazyLock::new(|| {
    // A raw string first (`r"…"`, `r#"…"#`, `r##"…"##`), whose text has no
    // escapes; its `r` is no word of the selector.
    regex::Regex::new(
        r###"(?s)\br##"(?P<raw2>.*?)"##|\br#"(?P<raw1>.*?)"#|\br"(?P<raw0>[^"]*)"|"(?P<double>(?:[^"\\]|\\.)*)"|'(?P<single>(?:[^'\\]|\\.)*)'"###,
    )
    .expect("static regex compiles")
});
static KEY_REF: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"\b[A-Za-z_][A-Za-z0-9_-]*(?:\.[A-Za-z0-9_/:-]+)+")
        .expect("static regex compiles")
});

/// The dotted keys a selector reads, lowercased, in order of appearance and
/// without repeats.
pub fn references(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for m in KEY_REF.find_iter(&QUOTED.replace_all(raw, "\"\"")) {
        let key = m.as_str().to_ascii_lowercase();
        if !out.contains(&key) {
            out.push(key);
        }
    }
    out
}

static WORD: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"[A-Za-z_0-9][A-Za-z0-9_.:/-]*(\s*\()?").expect("static regex compiles")
});

/// The words of a selector that stand alone where a key would (`groups` in
/// `groups contains "x"`), which no context has.
fn bare_words(raw: &str) -> Vec<String> {
    const LANGUAGE: &[&str] = &[
        "true",
        "false",
        "null",
        "contains",
        "in",
        "startswith",
        "endswith",
        "like",
        "matches",
        "contains_cs",
        "in_cs",
        "startswith_cs",
        "endswith_cs",
        "like_cs",
    ];
    WORD.captures_iter(&QUOTED.replace_all(raw, "\"\""))
        .filter(|c| c.get(1).is_none())
        .map(|c| c[0].to_owned())
        .filter(|w| !w.contains('.') && !w.starts_with(|c: char| c.is_ascii_digit()))
        .filter(|w| !LANGUAGE.contains(&w.as_str()))
        .collect()
}

/// The text literals of a selector, without their quotes.
pub(crate) fn literals(raw: &str) -> Vec<String> {
    QUOTED
        .captures_iter(raw)
        .filter_map(|c| c.iter().skip(1).flatten().next())
        .map(|m| m.as_str().to_owned())
        .collect()
}

/// Whether `served_by` lets in the job or service account `subject` of the
/// fleet's `issuer`. It has to name both: one that would also take another
/// subject, or the same subject of any issuer, was not written for this one
/// (`plugin.host != "edge"`) and lets it in by accident.
pub fn admits_workload(served_by: &crate::Filter, issuer: &str, subject: &str) -> bool {
    takes(served_by, issuer, subject)
        && !admits_anyone(served_by, issuer)
        && !takes(served_by, NOBODY, subject)
}

/// Whether `served_by` takes subjects of `issuer` that nobody can have named
/// in it, of each form that there is.
pub(crate) fn admits_anyone(served_by: &crate::Filter, issuer: &str) -> bool {
    [NOBODY, "\u{0}/\u{0}", "system:serviceaccount:\u{0}:\u{0}"]
        .iter()
        .any(|subject| takes(served_by, issuer, subject))
}

/// A name that no issuer, job or account has.
const NOBODY: &str = "\u{0}";

/// What `filter` itself says of `subject` of `issuer`.
fn takes(filter: &crate::Filter, issuer: &str, subject: &str) -> bool {
    let plugin = PluginIdentity {
        issuer: Some(issuer.to_owned()),
        subject: Some(subject.to_owned()),
        ..Default::default()
    };
    filter.matches(&plugin).unwrap_or(false)
}

/// What a selector decides, and so what it may read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectorUse<'a> {
    /// Which targets or placements something applies to.
    Select,
    /// Who may serve a target, or hold a secret or a token: only what the
    /// server itself verified, with the label keys it reserves.
    Trust { reserved: &'a [String] },
}

/// A selector over the tasks of a run (`--select`), refused when it reads a
/// key that does not exist.
pub fn task_selector(raw: &str) -> crate::Result<filt_rs::Filter> {
    const ADVICE: &[&str] = &[
        "Example: --select 'task.tags contains \"network\"', or --select 'unit.path == \"host/web\"'.",
    ];
    let filter = filt_rs::Filter::new(raw).map_err(|e| {
        crate::error::wrap_user(
            e,
            format!("The selector '{raw}' is not a valid filt-rs expression."),
            ADVICE,
        )
    })?;
    match selector_problems(raw, SelectorUse::Select).as_slice() {
        [] => Ok(filter),
        problems => Err(crate::error::user(
            format!("The selector '{raw}' {}.", problems.join("; ")),
            ADVICE,
        )),
    }
}

/// Why each key that `raw` reads is not one it can, in words that follow
/// the selector's name. Such a key is always null, so the selector would
/// quietly match nothing, or everything once negated.
pub fn selector_problems(raw: &str, used: SelectorUse<'_>) -> Vec<String> {
    let bare = bare_words(raw).into_iter().map(|word| {
        let example = match used {
            SelectorUse::Select => "`target.groups` or `unit.labels.tier`",
            SelectorUse::Trust { .. } => "`plugin.host` or `plugin.tags`",
        };
        format!("reads `{word}`, which does not exist: keys are written in full, as in {example}, and text goes in quotes")
    });
    references(raw)
        .iter()
        .filter_map(|key| {
            if let Some(new) = renamed(key) {
                let new = match used {
                    SelectorUse::Select => new,
                    SelectorUse::Trust { .. } => trusted_name(new),
                };
                return Some(format!("reads `{key}`, which is now `{new}`"));
            }
            let (namespace, rest) = key.split_once('.')?;
            let known = match (used, namespace) {
                (SelectorUse::Trust { reserved }, "plugin") => match rest.strip_prefix("labels.") {
                    Some(label) => {
                        if !reserved.iter().any(|r| r.eq_ignore_ascii_case(label)) {
                            return Some(format!(
                                "decides trust but reads `{key}`, a label its agent could set itself; add `{label}` to `fleet.labels.reserved`, so that only the server sets it"
                            ));
                        }
                        true
                    }
                    None => ["host", "tags", "issuer", "subject"].contains(&rest),
                },
                (SelectorUse::Trust { .. }, _) => {
                    return Some(format!(
                        "decides trust but reads `{key}`; what the server can verify is `plugin.host`, `plugin.tags`, `plugin.issuer`, `plugin.subject` and the `plugin.labels` in `fleet.labels.reserved`"
                    ));
                }
                (SelectorUse::Select, "plugin") => {
                    return Some(format!(
                        "reads `{key}`, which only `served_by`, `allow` and a pool's `when` can; select on `target.*` or `unit.*`"
                    ));
                }
                (SelectorUse::Select, "target") => {
                    ["id", "driver", "groups"].contains(&rest)
                        || rest.starts_with("labels.")
                        || rest.starts_with("facts.")
                }
                (SelectorUse::Select, "unit") => {
                    ["id", "path", "driver"].contains(&rest) || rest.starts_with("labels.")
                }
                (SelectorUse::Select, "task") => ["kind", "id", "tags"].contains(&rest),
                (SelectorUse::Select, "vars" | "secrets") => true,
                (SelectorUse::Select, _) => false,
            };
            (!known).then(|| format!("reads `{key}`, which does not exist"))
        })
        .chain(bare)
        .collect()
}

/// The 3.0 name of a key that 2.x selectors and templates read.
pub fn renamed(key: &str) -> Option<String> {
    let (namespace, rest) = key.split_once('.')?;
    Some(match (namespace, rest) {
        ("cluster", "kind") => "target.driver".to_owned(),
        ("stack", "runner") => "target.id".to_owned(),
        ("workload" | "stack", "groups") => "target.groups".to_owned(),
        ("host" | "cluster", rest) => format!("target.{rest}"),
        ("workload" | "stack" | "module", "name") => "unit.id".to_owned(),
        ("workload" | "stack" | "module", "tags") => "unit.labels.…".to_owned(),
        ("workload" | "stack" | "module", rest) => format!("unit.{rest}"),
        _ => return None,
    })
}

/// What a trust selector reads in place of `name`, the 3.0 name of a key.
pub fn trusted_name(name: String) -> String {
    match name.strip_prefix("target.") {
        Some("id") => "plugin.host".to_owned(),
        Some("groups") => "plugin.tags` or `plugin.labels".to_owned(),
        Some(rest) => format!("plugin.{rest}"),
        None => name,
    }
}

/// Labels as reported by the agent and managed on the server: string keys to
/// scalar JSON values (strings, numbers, booleans).
pub type Labels = IndexMap<String, serde_json::Value>;

/// A label value given as text (`--labels`, agent.yaml): `true`/`false`
/// become booleans, `3` and `1.5` numbers, a quoted `"3"` or `'x'` the string
/// inside the quotes, anything else the text itself.
pub fn label_value(raw: &str) -> serde_json::Value {
    let raw = raw.trim();
    match serde_yaml::from_str::<serde_yaml::Value>(raw) {
        Ok(serde_yaml::Value::Bool(b)) => serde_json::Value::Bool(b),
        Ok(serde_yaml::Value::Number(n)) => n
            .as_i64()
            .map(serde_json::Value::from)
            .or_else(|| n.as_u64().map(serde_json::Value::from))
            .or_else(|| {
                n.as_f64()
                    .and_then(serde_json::Number::from_f64)
                    .map(serde_json::Value::Number)
            })
            .unwrap_or_else(|| serde_json::Value::String(raw.to_owned())),
        Ok(serde_yaml::Value::String(s)) => serde_json::Value::String(s),
        _ => serde_json::Value::String(raw.to_owned()),
    }
}

/// Labels from text values, typed with [`label_value`].
pub fn typed_labels<'a>(pairs: impl IntoIterator<Item = (&'a String, &'a String)>) -> Labels {
    pairs
        .into_iter()
        .map(|(k, v)| (k.clone(), label_value(v)))
        .collect()
}

/// Variables after overlay resolution.
pub type Vars = IndexMap<String, serde_json::Value>;

/// Identity and attributes of the target being planned, read as `target.*`:
/// a host, a cluster, or the `terraform` target a stack runs on.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HostIdentity {
    pub id: String,
    #[serde(default)]
    pub labels: Labels,
}

/// The evaluation context for selectors and templates on one target.
#[derive(Clone)]
pub struct HostContext {
    pub host: HostIdentity,
    pub target: TargetKind,
    /// The target's driver.
    pub driver: Driver,
    /// The unit in hand, read as `unit.*`: always there for a placement and
    /// a stack, and on a host while one of its units is.
    pub unit: Option<UnitScope>,
    pub groups: Vec<String>,
    /// The facts tree as collected by fact providers, mounted at `target.facts`.
    pub facts: Arc<serde_json::Value>,
    pub vars: Vars,
    pub secrets: Arc<SecretStore>,
    pub task: Option<TaskScope>,
    /// Collects what templates rendered in this context emit (see
    /// [`crate::template::Emitted`]); `None` leaves renders untraced.
    pub emitted: Option<Arc<crate::template::Emitted>>,
}

impl Default for HostContext {
    fn default() -> Self {
        Self {
            host: HostIdentity::default(),
            target: TargetKind::Host,
            driver: Driver::Host,
            unit: None,
            groups: Vec::new(),
            facts: Default::default(),
            vars: Vars::new(),
            secrets: Default::default(),
            task: None,
            emitted: None,
        }
    }
}

/// A unit, as `unit.*` reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct UnitScope {
    pub path: UnitId,
    pub labels: Labels,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaskScope {
    pub kind: String,
    pub id: String,
    pub tags: Vec<String>,
}

impl std::fmt::Debug for HostContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostContext")
            .field("host", &self.host)
            .field("target", &self.target)
            .field("unit", &self.unit)
            .field("groups", &self.groups)
            .field("vars", &self.vars.keys().collect::<Vec<_>>())
            .field("secrets", &self.secrets.names().collect::<Vec<_>>())
            .field("task", &self.task)
            .finish()
    }
}

impl HostContext {
    pub fn new(host: HostIdentity) -> Self {
        Self {
            host,
            ..Default::default()
        }
    }

    /// This context with the host's verified tags in place of whatever the
    /// facts tree says they are.
    pub fn with_verified_tags(mut self, tags: &[String]) -> Self {
        let tags = serde_json::json!(tags);
        // Agents mostly say the same: the shared tree then stays shared.
        if !says(&self.facts, VERIFIED_TAGS_FACT, &tags) {
            set_path(Arc::make_mut(&mut self.facts), VERIFIED_TAGS_FACT, tags);
        }
        self
    }

    /// The context of a cluster target.
    pub fn for_cluster(identity: HostIdentity, driver: Driver) -> Self {
        Self {
            host: identity,
            target: TargetKind::Cluster,
            driver,
            ..Default::default()
        }
    }

    /// The context of a placement of `unit` on the cluster this describes.
    /// Groups are the cluster's until re-evaluated for the placement.
    pub fn for_placement(&self, unit: UnitScope) -> Self {
        let mut c = self.in_unit(unit);
        c.target = TargetKind::Workload;
        c
    }

    /// The context of the stack `unit` on its `terraform` target.
    pub fn for_stack(target: HostIdentity, unit: UnitScope) -> Self {
        Self {
            host: target,
            target: TargetKind::Stack,
            driver: Driver::Terraform,
            unit: Some(unit),
            ..Default::default()
        }
    }

    pub fn with_facts(mut self, facts: impl Into<Arc<serde_json::Value>>) -> Self {
        self.facts = facts.into();
        self
    }

    pub fn with_groups(mut self, groups: Vec<String>) -> Self {
        self.groups = groups;
        self
    }

    pub fn with_vars(mut self, vars: Vars) -> Self {
        self.vars = vars;
        self
    }

    /// The secrets, and with them the stack outputs, that templates may read.
    pub fn with_secrets(mut self, secrets: Arc<SecretStore>) -> Self {
        self.secrets = secrets;
        self
    }

    /// A copy scoped to a unit (for its `when` and templates).
    pub fn in_unit(&self, unit: UnitScope) -> Self {
        let mut c = self.clone();
        c.unit = Some(unit);
        c.task = None;
        c
    }

    /// A copy whose renders are traced into `emitted`.
    pub fn with_emitted(mut self, emitted: Arc<crate::template::Emitted>) -> Self {
        self.emitted = Some(emitted);
        self
    }

    /// The host values a traced context's templates emitted, by path; `None`
    /// when renders were not traced.
    pub fn emitted_paths(&self) -> Option<Vec<String>> {
        self.emitted.as_ref().map(|e| e.paths())
    }

    /// `planned`'s diff text with the host values a traced context's
    /// templates emitted as placeholders ([`crate::template::Emitted::display`]).
    pub fn emitted_display(&self, planned: &crate::plan::Planned) -> Option<String> {
        self.emitted.as_ref().and_then(|e| e.display(planned))
    }

    /// The target's string values by template path, as the fleet view names
    /// them: `target.id`, `target.labels.site`, `target.facts.net.ipv4[0]`.
    pub fn host_leaves(&self) -> Vec<(String, String)> {
        let host = serde_json::json!({
            "id": self.host.id,
            "labels": self.host.labels,
            "facts": self.facts,
        });
        let mut out = Vec::new();
        flatten_leaves("target", &host, &mut out);
        out
    }

    /// A copy scoped to a task within the current unit.
    pub fn in_task(&self, kind: &str, id: &str, tags: &[String]) -> Self {
        let mut c = self.clone();
        c.task = Some(TaskScope {
            kind: kind.to_owned(),
            id: id.to_owned(),
            tags: tags.to_vec(),
        });
        c
    }

    /// Evaluates a selector against this host, treating an evaluation error as
    /// "no match". Use [`HostContext::try_matches`] where an error must not be
    /// mistaken for a definite `false` (module selection, which drives removal).
    pub fn matches(&self, filter: &crate::Filter) -> bool {
        self.try_matches(filter).unwrap_or(false)
    }

    /// Evaluates a selector against this target, reporting evaluation
    /// errors. The error text names the filter, never the values it
    /// compared.
    pub fn try_matches(&self, filter: &crate::Filter) -> Result<bool, String> {
        filter.matches(self).map_err(|e| {
            format!(
                "the selector `{}` could not be evaluated: {e}",
                filter.raw()
            )
        })
    }

    /// The template context (`target`, `unit`, `vars`, `task`) as JSON.
    /// Secrets and units' outputs are added by the templater as special
    /// objects, never as JSON.
    pub fn template_json(&self) -> serde_json::Value {
        let mut root = serde_json::json!({
            "target": {
                "id": self.host.id,
                "driver": self.driver.as_str(),
                "labels": self.host.labels,
                "groups": self.groups,
                "facts": self.facts,
            },
            "vars": self.vars,
        });
        if let Some(u) = &self.unit {
            root["unit"] = serde_json::json!({
                "id": u.path.id,
                "path": u.path.to_string(),
                "driver": u.path.driver.as_str(),
                "labels": u.labels,
            });
        }
        if let Some(t) = &self.task {
            root["task"] = serde_json::to_value(t).unwrap_or_default();
        }
        root
    }
}

/// String leaves of `value` by template path. Keys that are not identifiers
/// are written `["key"]`; buckle-api's fleet plan names paths the same way.
fn flatten_leaves(path: &str, value: &serde_json::Value, out: &mut Vec<(String, String)>) {
    match value {
        serde_json::Value::String(s) => out.push((path.to_owned(), s.clone())),
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                let simple = !k.is_empty()
                    && !k.starts_with(|c: char| c.is_ascii_digit())
                    && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                let child = if simple {
                    format!("{path}.{k}")
                } else {
                    format!("{path}[{}]", serde_json::Value::String(k.clone()))
                };
                flatten_leaves(&child, v, out);
            }
        }
        serde_json::Value::Array(items) => {
            for (i, v) in items.iter().enumerate() {
                flatten_leaves(&format!("{path}[{i}]"), v, out);
            }
        }
        _ => {}
    }
}

/// Converts a JSON leaf to a filter value. Objects become null because filt-rs
/// has no nested values; address their leaves with dotted keys instead.
pub fn json_to_filter_value(v: &serde_json::Value) -> FilterValue<'static> {
    match v {
        serde_json::Value::Null => FilterValue::Null,
        serde_json::Value::Bool(b) => FilterValue::Bool(*b),
        serde_json::Value::Number(n) => FilterValue::Number(n.as_f64().unwrap_or(f64::NAN)),
        serde_json::Value::String(s) => FilterValue::String(s.clone().into()),
        serde_json::Value::Array(items) => {
            FilterValue::Tuple(items.iter().map(json_to_filter_value).collect())
        }
        serde_json::Value::Object(_) => FilterValue::Null,
    }
}

/// Walks `a.b.c` through nested JSON objects. Keys may themselves contain dots
/// (e.g. `disk./` is not supported; facts providers flatten such keys).
pub fn lookup_path<'a>(root: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    let mut current = root;
    if path.is_empty() {
        return Some(current);
    }
    for part in path.split('.') {
        current = match current {
            serde_json::Value::Object(map) => map.get(part)?,
            serde_json::Value::Array(items) => items.get(part.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

/// Sets the value at a dotted `path` in `root`, making objects on the way
/// (anything else found there is replaced). Keys that differ from a path
/// segment only by case are dropped, since lookups ignore case and must not
/// find another spelling first.
fn set_path(root: &mut serde_json::Value, path: &str, value: serde_json::Value) {
    let mut current = root;
    for part in path.split('.') {
        if !current.is_object() {
            *current = serde_json::Value::Object(Default::default());
        }
        let serde_json::Value::Object(map) = current else {
            return;
        };
        map.retain(|k, _| k == part || !k.eq_ignore_ascii_case(part));
        current = map.entry(part).or_insert(serde_json::Value::Null);
    }
    *current = value;
}

/// Whether [`set_path`] would change nothing: `path` holds `value`, and no
/// segment of it has another spelling that lookups could find first.
fn says(root: &serde_json::Value, path: &str, value: &serde_json::Value) -> bool {
    let mut current = root;
    for part in path.split('.') {
        let serde_json::Value::Object(map) = current else {
            return false;
        };
        let mut spellings = map.iter().filter(|(k, _)| k.eq_ignore_ascii_case(part));
        match (spellings.next(), spellings.next()) {
            (Some((k, v)), None) if k == part => current = v,
            _ => return false,
        }
    }
    current == value
}

/// The value of the label `name`, whatever its case.
fn label<'a>(labels: &'a Labels, name: &str) -> FilterValue<'a> {
    labels
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map_or(FilterValue::Null, |(_, v)| json_to_filter_value(v))
}

fn tuple(items: &[String]) -> FilterValue<'_> {
    FilterValue::Tuple(
        items
            .iter()
            .map(|t| FilterValue::String(t.as_str().into()))
            .collect(),
    )
}

impl Filterable for HostContext {
    fn get(&self, key: &str) -> FilterValue<'_> {
        let lower = key.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("target.") {
            return match rest {
                "id" => self.host.id.as_str().into(),
                "driver" => self.driver.as_str().into(),
                "groups" => tuple(&self.groups),
                _ => match rest.split_once('.') {
                    Some(("labels", name)) => label(&self.host.labels, name),
                    // Facts are matched case-insensitively segment by segment.
                    Some(("facts", fact)) => lookup_path_ci(&self.facts, fact)
                        .map_or(FilterValue::Null, json_to_filter_value),
                    _ => FilterValue::Null,
                },
            };
        }
        if let Some(rest) = lower.strip_prefix("unit.") {
            let Some(unit) = &self.unit else {
                return FilterValue::Null;
            };
            return match rest {
                "id" => unit.path.id.as_str().into(),
                "path" => FilterValue::String(unit.path.to_string().into()),
                "driver" => unit.path.driver.as_str().into(),
                _ => rest
                    .strip_prefix("labels.")
                    .map_or(FilterValue::Null, |name| label(&unit.labels, name)),
            };
        }
        if let Some(var) = lower.strip_prefix("vars.") {
            return self
                .vars
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(var))
                .map(|(_, v)| json_to_filter_value(v))
                .or_else(|| {
                    // Allow dotted access into structured vars.
                    let (head, tail) = var.split_once('.')?;
                    let (_, v) = self
                        .vars
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(head))?;
                    lookup_path_ci(v, tail).map(json_to_filter_value)
                })
                .unwrap_or(FilterValue::Null);
        }
        if let Some(rest) = lower.strip_prefix("secrets.") {
            let (name, attr) = match rest.rsplit_once('.') {
                Some((n, a)) if a == "present" || a == "fingerprint" => (n, Some(a)),
                _ => (rest, None),
            };
            let secret = self
                .secrets
                .iter()
                .find(|s| s.name().eq_ignore_ascii_case(name));
            return match (secret, attr) {
                (Some(_), Some("present")) => FilterValue::Bool(true),
                (None, Some("present")) => FilterValue::Bool(false),
                (Some(s), Some("fingerprint")) => {
                    FilterValue::String(s.fingerprint().as_hex().into())
                }
                (Some(s), None) => s.as_filter_value(),
                _ => FilterValue::Null,
            };
        }
        if let Some(rest) = lower.strip_prefix("task.") {
            return match (&self.task, rest) {
                (Some(t), "kind") => t.kind.as_str().into(),
                (Some(t), "id") => t.id.as_str().into(),
                (Some(t), "tags") => tuple(&t.tags),
                _ => FilterValue::Null,
            };
        }
        FilterValue::Null
    }
}

/// Who a plugin is, as far as the server itself could verify: what
/// `served_by`, `allow` and a pool's `when` are evaluated against. Nothing
/// the plugin says about itself is in it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PluginIdentity {
    /// The enrolled host it runs on as its agent (`plugin.host`).
    pub host: Option<String>,
    /// The tailnet tags the server verified (`plugin.tags`).
    pub tags: Option<Vec<String>>,
    /// The host's reserved labels, which only the server sets
    /// (`plugin.labels.*`).
    pub labels: Labels,
    /// The entry of `fleet.issuers` whose token it presented
    /// (`plugin.issuer`), and whom the token names (`plugin.subject`).
    pub issuer: Option<String>,
    pub subject: Option<String>,
}

impl PluginIdentity {
    /// Whether `filter` lets this plugin in. One that cannot be evaluated
    /// does not. A plugin known by its token alone has to be meant
    /// ([`admits_workload`]), unless `filter` is for everyone (`true`).
    pub fn matches(&self, filter: &crate::Filter) -> bool {
        match (&self.issuer, &self.subject) {
            (Some(issuer), Some(subject)) if !references(filter.raw()).is_empty() => {
                admits_workload(filter, issuer, subject)
            }
            _ => filter.matches(self).unwrap_or(false),
        }
    }
}

impl std::fmt::Display for PluginIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.host, &self.issuer, &self.subject) {
            (Some(host), ..) => f.write_str(host),
            (None, Some(issuer), Some(subject)) => write!(f, "{subject} ({issuer})"),
            (None, Some(issuer), None) => write!(f, "a plugin known to {issuer}"),
            (None, None, _) => f.write_str("an unknown plugin"),
        }
    }
}

impl Filterable for PluginIdentity {
    fn get(&self, key: &str) -> FilterValue<'_> {
        let lower = key.to_ascii_lowercase();
        let text = |v: &'_ Option<String>| {
            v.clone()
                .map_or(FilterValue::Null, |v| FilterValue::String(v.into()))
        };
        match lower.strip_prefix("plugin.") {
            Some("host") => text(&self.host),
            Some("issuer") => text(&self.issuer),
            Some("subject") => text(&self.subject),
            Some("tags") => self.tags.as_deref().map_or(FilterValue::Null, tuple),
            Some(rest) => rest
                .strip_prefix("labels.")
                .map_or(FilterValue::Null, |name| label(&self.labels, name)),
            None => FilterValue::Null,
        }
    }
}

fn lookup_path_ci<'a>(root: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    let mut current = root;
    for part in path.split('.') {
        current = match current {
            serde_json::Value::Object(map) => map
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(part))
                .map(|(_, v)| v)?,
            serde_json::Value::Array(items) => items.get(part.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case("true", serde_json::json!(true))]
    #[case("False", serde_json::json!(false))]
    #[case("3", serde_json::json!(3))]
    #[case("1.5", serde_json::json!(1.5))]
    #[case("\"3\"", serde_json::json!("3"))]
    #[case("'true'", serde_json::json!("true"))]
    #[case("worker", serde_json::json!("worker"))]
    #[case("yes", serde_json::json!("yes"))]
    #[case("", serde_json::json!(""))]
    #[case("[a]", serde_json::json!("[a]"))]
    fn label_values_parse_as_typed_scalars(#[case] raw: &str, #[case] expected: serde_json::Value) {
        assert_eq!(label_value(raw), expected);
    }
    use crate::Filter;
    use crate::secrets::{InstallKey, Secret, SecretStore};
    use rstest::rstest;

    fn unit(path: &str, labels: &[(&str, &str)]) -> UnitScope {
        UnitScope {
            path: path.parse().unwrap(),
            labels: labels
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).into()))
                .collect(),
        }
    }

    fn ctx() -> HostContext {
        let mut labels = Labels::new();
        labels.insert("role".into(), "worker".into());
        labels.insert("canary".into(), true.into());
        let mut vars = Vars::new();
        vars.insert("swap_mb".into(), 1024.into());
        vars.insert("ports".into(), serde_json::json!([80, 443]));
        vars.insert("nomad".into(), serde_json::json!({"datacenter": "dc1"}));
        let mut secrets = SecretStore::new();
        secrets.insert(Secret::new(
            "db_password",
            "hunter2".into(),
            &InstallKey::from_bytes([1u8; 32]),
        ));
        HostContext::new(HostIdentity {
            id: "pi-1".into(),
            labels,
        })
        .with_groups(vec!["home".into(), "nomad".into()])
        .with_facts(serde_json::json!({
            "os": {"family": "debian", "codename": "bookworm"},
            "arch": "aarch64",
            "mem": {"total_mb": 8192},
            "tailscale": null,
            "disks": [{"mount": "/", "free_percent": 42}]
        }))
        .with_vars(vars)
        .with_secrets(Arc::new(secrets))
        .in_unit(unit("host/nomad", &[("tier", "config")]))
        .in_task("file.template", "nomad.hcl", &["network".into()])
    }

    #[rstest]
    #[case::host(r#"plugin.host == "boundary""#, true)]
    #[case::tag(r#"plugin.tags contains "tag:z2""#, true)]
    #[case::reserved_label(r#"plugin.labels.Zone == "home""#, true)]
    #[case::no_token(r#"plugin.issuer == "nomad""#, false)]
    #[case::its_own_word(r#"target.labels.zone == "home""#, false)]
    fn a_plugin_is_known_by_what_the_server_verified(#[case] expr: &str, #[case] expected: bool) {
        let agent = PluginIdentity {
            host: Some("boundary".into()),
            tags: Some(vec!["tag:z2".into()]),
            labels: [("zone".to_owned(), "home".into())].into_iter().collect(),
            ..Default::default()
        };
        assert_eq!(agent.matches(&Filter::new(expr).unwrap()), expected);
        let executor = PluginIdentity {
            issuer: Some("nomad".into()),
            subject: Some("default/buckle-agent".into()),
            ..Default::default()
        };
        let named = r#"plugin.issuer == "nomad" && plugin.subject == "default/buckle-agent""#;
        assert!(executor.matches(&Filter::new(named).unwrap()));
        assert!(!agent.matches(&Filter::new(named).unwrap()));
    }

    #[rstest]
    #[case::fine(
        r#"target.groups contains "home" && !(unit.labels.tier == "host.id")"#,
        None
    )]
    #[case::old_host("host.labels.role == \"x\"", Some("now `target.labels.role`"))]
    #[case::old_kind("cluster.kind == \"nomad\"", Some("now `target.driver`"))]
    #[case::old_name("workload.name == \"a\"", Some("now `unit.id`"))]
    #[case::a_typo("target.label.x == 1", Some("does not exist"))]
    #[case::a_bare_word("!(groups contains \"x\") && 1 < 2", Some("reads `groups`"))]
    #[case::words_of_the_language(
        "!(target.groups contains \"x\") && target.id in [\"a b\"] && target.facts.n > 1.5 && true",
        None
    )]
    #[case::raw_strings(
        r##"target.id matches r"^pi-\d+$" || target.id == r#"a "b" c"#"##,
        None
    )]
    #[case::trust_only("plugin.host == \"a\"", Some("only `served_by`"))]
    fn a_selector_says_which_of_its_names_are_wrong(
        #[case] raw: &str,
        #[case] problem: Option<&str>,
    ) {
        let found = selector_problems(raw, SelectorUse::Select);
        match problem {
            None => assert_eq!(found, Vec::<String>::new()),
            Some(text) => assert!(found[0].contains(text), "{found:?}"),
        }
    }

    #[rstest]
    #[case::fine(r#"plugin.host == "a" || plugin.labels.Zone == "home""#, None)]
    #[case::a_bare_word("zone != \"public\"", Some("reads `zone`"))]
    #[case::unreserved("plugin.labels.role == \"x\"", Some("fleet.labels.reserved"))]
    #[case::a_target("target.labels.zone == \"x\"", Some("decides trust"))]
    #[case::old("host.id == \"a\"", Some("plugin.host"))]
    fn a_trust_selector_reads_only_what_is_verified(
        #[case] raw: &str,
        #[case] problem: Option<&str>,
    ) {
        let reserved = ["zone".to_owned()];
        let found = selector_problems(
            raw,
            SelectorUse::Trust {
                reserved: &reserved,
            },
        );
        match problem {
            None => assert_eq!(found, Vec::<String>::new()),
            Some(text) => assert!(found[0].contains(text), "{found:?}"),
        }
    }

    /// A plugin known by its token alone is let in where it is named, not
    /// where a selector about hosts happens to hold for it.
    #[rstest]
    #[case::named("plugin.issuer == \"k3s\" && plugin.subject == \"ns/job\"", true)]
    #[case::beside_a_host(
        "plugin.host == \"a\" || (plugin.issuer == \"k3s\" && plugin.subject == \"ns/job\")",
        true
    )]
    #[case::a_namespace("plugin.issuer == \"k3s\" && plugin.subject like \"ns/*\"", true)]
    #[case::for_everyone("true", true)]
    #[case::not_a_host("plugin.host != \"edge\"", false)]
    #[case::the_whole_issuer("plugin.issuer == \"k3s\"", false)]
    #[case::any_issuer("plugin.subject == \"ns/job\"", false)]
    #[case::any_subject("plugin.issuer == \"k3s\" && plugin.subject like \"*/*\"", false)]
    fn a_job_is_let_in_only_by_name(#[case] filter: &str, #[case] admitted: bool) {
        let job = PluginIdentity {
            issuer: Some("k3s".into()),
            subject: Some("ns/job".into()),
            ..Default::default()
        };
        let filter = crate::Filter::new(filter).unwrap();
        assert_eq!(job.matches(&filter), admitted);
    }

    #[test]
    fn verified_tags_replace_whatever_the_agent_reported() {
        let reported = serde_json::json!({
            "tailscale": {"tags": ["tag:z2"], "hostname": "pi-1"},
            "Tailscale": {"tags": ["tag:z2"]},
        });
        let ctx = HostContext::new(HostIdentity {
            id: "pi-1".into(),
            labels: Labels::new(),
        })
        .with_facts(reported)
        .with_verified_tags(&["tag:z0".to_owned()]);
        let has = |tag: &str| {
            ctx.matches(
                &Filter::new(format!(r#"target.facts.tailscale.tags contains "{tag}""#)).unwrap(),
            )
        };
        assert!(has("tag:z0"));
        assert!(!has("tag:z2"));
        assert!(ctx.matches(&Filter::new(r#"target.facts.tailscale.hostname == "pi-1""#).unwrap()));
    }

    #[rstest]
    #[case(r#"target.id == "pi-1""#, true)]
    #[case(r#"target.labels.role == "worker""#, true)]
    #[case(r#"target.labels.Role == "WORKER""#, true)]
    #[case(r#"target.labels.canary == true"#, true)]
    #[case(r#"target.labels.missing == true"#, false)]
    #[case(r#"target.groups contains "home""#, true)]
    #[case(r#"target.groups contains "cloud""#, false)]
    #[case(
        r#"target.facts.os.family == "debian" && target.facts.arch in ["x86_64", "aarch64"]"#,
        true
    )]
    #[case(r#"target.facts.mem.total_mb >= 4096"#, true)]
    #[case(r#"target.facts.tailscale.hostname == "x""#, false)]
    #[case(r#"target.facts.disks.0.free_percent > 10"#, true)]
    #[case(r#"vars.swap_mb == 1024"#, true)]
    #[case(r#"vars.ports contains 443"#, true)]
    #[case(r#"vars.nomad.datacenter == "dc1""#, true)]
    #[case(r#"secrets.db_password.present"#, true)]
    #[case(r#"secrets.other.present"#, false)]
    #[case(r#"secrets.db_password == "hunter2""#, true)]
    #[case(r#"secrets.db_password == "wrong""#, false)]
    #[case(r#"unit.path == "host/nomad" && unit.labels.tier == "config""#, true)]
    #[case(
        r#"task.kind == "file.template" && task.tags contains "network""#,
        true
    )]
    #[case(r#"target.facts.os == "debian""#, false)]
    fn selectors_resolve_against_the_host_context(#[case] expr: &str, #[case] expected: bool) {
        let filter = Filter::new(expr).expect("filter parses");
        assert_eq!(ctx().matches(&filter), expected, "{expr}");
    }

    fn cluster_ctx() -> HostContext {
        let mut labels = Labels::new();
        labels.insert("cluster".into(), "home".into());
        HostContext::for_cluster(
            HostIdentity {
                id: "home-nomad".into(),
                labels,
            },
            Driver::Nomad,
        )
        .with_groups(vec!["home-cluster".into()])
        .with_facts(serde_json::json!({"version": "1.9.3", "nodes": 3}))
    }

    #[rstest]
    #[case(r#"target.id == "home-nomad""#, true)]
    #[case(r#"target.driver == "nomad""#, true)]
    #[case(r#"target.driver in ["nomad", "kubernetes"]"#, true)]
    #[case(r#"target.labels.cluster == "home""#, true)]
    #[case(r#"target.groups contains "home-cluster""#, true)]
    #[case(r#"target.facts.nodes >= 3"#, true)]
    #[case(r#"target.labels.missing == true"#, false)]
    #[case(r#"!(target.labels.canary == true)"#, true)]
    #[case(r#"unit.id == "paste""#, false)]
    #[case(r#"true"#, true)]
    #[case(
        r#"target.groups contains "home" || target.labels.cluster == "home""#,
        true
    )]
    fn cluster_selectors_resolve_against_a_cluster_context(
        #[case] expr: &str,
        #[case] expected: bool,
    ) {
        let filter = Filter::new(expr).expect("filter parses");
        assert_eq!(cluster_ctx().matches(&filter), expected, "{expr}");
    }

    /// A phase may hold hosts and placements alike.
    #[rstest]
    #[case(r#"unit.labels.tier == "staging""#, true)]
    #[case(r#"unit.path == "nomad/paste" && target.driver == "nomad""#, true)]
    #[case(
        r#"target.groups contains "cloud" || unit.labels.tier == "app""#,
        false
    )]
    #[case(r#"target.labels.cluster == "home""#, true)]
    fn selectors_resolve_against_a_placement(#[case] expr: &str, #[case] expected: bool) {
        let placement = cluster_ctx().for_placement(unit("nomad/paste", &[("tier", "staging")]));
        let filter = Filter::new(expr).expect("filter parses");
        assert_eq!(placement.matches(&filter), expected, "{expr}");
        assert_eq!(placement.template_json()["unit"]["path"], "nomad/paste");
    }

    #[test]
    fn a_cluster_reads_like_any_target_in_a_template() {
        let json = cluster_ctx().template_json();
        assert_eq!(json["target"]["id"], "home-nomad");
        assert_eq!(json["target"]["driver"], "nomad");
        assert_eq!(json["target"]["labels"]["cluster"], "home");
        assert!(json.get("unit").is_none());
    }

    #[test]
    fn secret_fingerprint_is_exposed_but_value_is_redacted_on_display() {
        let c = ctx();
        let fp = match c.get("secrets.db_password.fingerprint") {
            FilterValue::String(s) => s.into_owned(),
            other => panic!("expected a string, got {other:?}"),
        };
        assert_eq!(fp.len(), 8);
        let value = c.get("secrets.db_password");
        assert!(!format!("{value}").contains("hunter2"));
        assert!(!format!("{value:?}").contains("hunter2"));
    }

    #[test]
    fn template_json_contains_host_vars_and_scopes_but_no_secrets() {
        let json = ctx().template_json();
        assert_eq!(json["target"]["id"], "pi-1");
        assert_eq!(json["target"]["facts"]["arch"], "aarch64");
        assert_eq!(json["vars"]["swap_mb"], 1024);
        assert_eq!(json["unit"]["path"], "host/nomad");
        assert_eq!(json["task"]["id"], "nomad.hcl");
        assert!(json.get("secrets").is_none());
        assert!(!json.to_string().contains("hunter2"));
    }

    #[test]
    fn debug_output_lists_secret_names_not_values() {
        let dbg = format!("{:?}", ctx());
        assert!(dbg.contains("db_password"));
        assert!(!dbg.contains("hunter2"));
    }
}
