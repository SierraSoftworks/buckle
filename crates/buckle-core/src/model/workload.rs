//! Units of the `nomad` and `kubernetes` drivers: an ordered list of
//! `resources` (jobs, volumes, variables and the other cluster entities; on
//! Kubernetes manifests and secrets) applied top to bottom and removed
//! bottom to top.

use super::{
    ApprovalPolicy, ClusterKind, DriftPolicy, FailureBudget, HealthDecl, Need, Parallelism,
};
use crate::Filter;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

/// What happens to a workload's objects when it leaves the configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkloadRemoval {
    /// Stop the job (delete the manifests); keep the data: volumes,
    /// variables, namespaces and other entities stay.
    #[default]
    Stop,
    /// Also delete the entities that hold state (volumes, variables,
    /// secrets); namespaces are kept. Destructive: `if_destructive` gates it.
    Purge,
    /// Leave everything in the cluster; only forget it.
    Keep,
}

/// Where a Nomad ACL policy attaches: a job, or a group or task within it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyAttach {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    pub job: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
}

/// The items of a variable or a Secret: name to value, where a value may
/// reference `secrets.*` (it then reaches the cluster through the API sink
/// and is planned by fingerprint).
pub type Items = IndexMap<String, String>;

/// What one `resources` entry is. The kind decides which scheduler the
/// workload runs on, which fields the entry may carry and what removal does
/// with the object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    // ---- Nomad
    Job,
    Volume,
    Policy,
    Namespace,
    NodePool,
    Quota,
    // ---- Kubernetes
    Manifest,
    // ---- both
    /// Inline items the executor writes to the cluster's own secret store:
    /// a Nomad variable at the path, or a Kubernetes Secret with the name.
    Secret,
    /// Plain items, inline or read from files beside `unit.yaml`, written to a
    /// Nomad variable at the path or a Kubernetes ConfigMap with the name;
    /// jobs read them at run time (`nomadVar`, a mounted ConfigMap).
    Config,
}

impl ResourceKind {
    pub const ALL: &'static [ResourceKind] = &[
        ResourceKind::Job,
        ResourceKind::Volume,
        ResourceKind::Policy,
        ResourceKind::Namespace,
        ResourceKind::NodePool,
        ResourceKind::Quota,
        ResourceKind::Manifest,
        ResourceKind::Secret,
        ResourceKind::Config,
    ];

    /// The file suffixes that imply each kind (after a trailing `.j2` is
    /// dropped). `*.hcl` without one of these needs `kind:`.
    pub const SUFFIXES: &'static [(&'static str, ResourceKind)] = &[
        (".nomad.hcl", ResourceKind::Job),
        (".job.hcl", ResourceKind::Job),
        (".volume.hcl", ResourceKind::Volume),
        (".policy.hcl", ResourceKind::Policy),
        (".namespace.hcl", ResourceKind::Namespace),
        (".pool.hcl", ResourceKind::NodePool),
        (".node_pool.hcl", ResourceKind::NodePool),
        (".quota.hcl", ResourceKind::Quota),
        (".yaml", ResourceKind::Manifest),
        (".yml", ResourceKind::Manifest),
        (".json", ResourceKind::Manifest),
    ];

    /// The kind a file name implies, if any.
    pub fn from_file(file: &str) -> Option<ResourceKind> {
        let file = file.strip_suffix(".j2").unwrap_or(file);
        Self::SUFFIXES
            .iter()
            .find(|(suffix, _)| file.ends_with(suffix))
            .map(|(_, kind)| *kind)
    }

    /// The kind as written in `kind:` (`node_pool`).
    pub fn as_str(self) -> &'static str {
        match self {
            ResourceKind::Job => "job",
            ResourceKind::Volume => "volume",
            ResourceKind::Policy => "policy",
            ResourceKind::Namespace => "namespace",
            ResourceKind::NodePool => "node_pool",
            ResourceKind::Quota => "quota",
            ResourceKind::Manifest => "manifest",
            ResourceKind::Secret => "secret",
            ResourceKind::Config => "config",
        }
    }

    /// The kind in prose (`node pool`).
    pub fn label(self) -> &'static str {
        match self {
            ResourceKind::NodePool => "node pool",
            other => other.as_str(),
        }
    }

    pub fn parse(text: &str) -> Option<ResourceKind> {
        Self::ALL.iter().copied().find(|k| k.as_str() == text)
    }

    /// Which scheduler applies this kind of object; `None` for a kind both
    /// have (a secret, a config).
    pub fn scheduler(self) -> Option<ClusterKind> {
        match self {
            ResourceKind::Manifest => Some(ClusterKind::Kubernetes),
            ResourceKind::Secret | ResourceKind::Config => None,
            _ => Some(ClusterKind::Nomad),
        }
    }

    /// Whether the entry names a file beside `unit.yaml` (as against inline
    /// items).
    pub fn is_file(self) -> bool {
        !self.is_items()
    }

    /// Whether the entry is a named set of items (a secret, a config): on
    /// Nomad both are variables, and two entries may share one path.
    pub fn is_items(self) -> bool {
        matches!(self, ResourceKind::Secret | ResourceKind::Config)
    }

    /// Whether the executor diffs this object field by field, so that
    /// `ignore` has fields to leave alone. Volumes are created once and never
    /// updated; a policy's rules are one text.
    pub fn supports_ignore(self) -> bool {
        matches!(
            self,
            ResourceKind::Job
                | ResourceKind::Namespace
                | ResourceKind::NodePool
                | ResourceKind::Quota
                | ResourceKind::Manifest
        )
    }

    /// Whether this is something that runs (a job, a manifest), as against
    /// an entity it uses. The ordering lint expects entities first.
    pub fn runs(self) -> bool {
        matches!(self, ResourceKind::Job | ResourceKind::Manifest)
    }
}

impl std::fmt::Display for ResourceKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// One entry of `resources`, written as a bare file name, as
/// `{ file, kind?, … }`, or inline as `{ secret: NAME, items }` or
/// `{ config: NAME, items, files }`. Applied in list order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceEntry {
    pub kind: ResourceKind,
    /// The spec beside `unit.yaml` for file-backed kinds.
    pub file: Option<String>,
    /// A secret's or config's name (a Nomad variable path, a Kubernetes
    /// Secret or ConfigMap name), or a policy's name (defaults to the file
    /// stem).
    pub name: Option<String>,
    /// The inline items of a secret or config.
    pub items: Items,
    /// Field paths of the live object that may differ from the spec without
    /// counting as a change or drift; the live value is kept when applying
    /// (`TaskGroups[*].Tasks[*].Config.image`, `spec.replicas`).
    pub ignore: Vec<String>,
    /// Jobs: variables another tool owns once the job runs (an updater's
    /// pinned digest). The live submission's value is the input to the next
    /// plan, unless the workload's own value changed since Buckle last wrote
    /// it.
    pub live_vars: Vec<String>,
    /// Jobs: files passed to this job as string variables, by variable name,
    /// over the workload's `files`. Configs: items read from files, by item
    /// name (a bare list names each item after its file, less `.j2`).
    pub files: IndexMap<String, String>,
    /// Policies: the job, group or task the policy attaches to.
    pub attach: Option<PolicyAttach>,
    /// Secrets: the Secret's `type` (default `Opaque`).
    pub secret_type: Option<String>,
}

impl ResourceEntry {
    fn new(kind: ResourceKind) -> Self {
        Self {
            kind,
            file: None,
            name: None,
            items: Items::new(),
            ignore: Vec::new(),
            live_vars: Vec::new(),
            files: IndexMap::new(),
            attach: None,
            secret_type: None,
        }
    }

    /// A file-backed entry of `kind`.
    pub fn of(kind: ResourceKind, file: impl Into<String>) -> Self {
        Self {
            file: Some(file.into()),
            ..Self::new(kind)
        }
    }

    /// A bare file name: the kind comes from its suffix.
    pub fn file(file: impl Into<String>) -> Result<Self, String> {
        let file = file.into();
        match ResourceKind::from_file(&file) {
            Some(kind) => Ok(Self::of(kind, file)),
            None => Err(unknown_kind(&file)),
        }
    }

    /// A secret called `name`: a Nomad variable at that path, a Kubernetes
    /// Secret with that name.
    pub fn secret(name: impl Into<String>, items: Items) -> Self {
        Self {
            name: Some(name.into()),
            items,
            ..Self::new(ResourceKind::Secret)
        }
    }

    /// A config called `name`: a Nomad variable at that path, a Kubernetes
    /// ConfigMap with that name, holding `items` and the contents of `files`.
    pub fn config(name: impl Into<String>, items: Items, files: IndexMap<String, String>) -> Self {
        Self {
            name: Some(name.into()),
            items,
            files,
            ..Self::new(ResourceKind::Config)
        }
    }

    /// What identifies the entry in the workload: its file, or the secret's
    /// or config's name. `restart_on` names entries by this.
    pub fn id(&self) -> &str {
        self.file
            .as_deref()
            .or(self.name.as_deref())
            .unwrap_or_default()
    }

    /// Every item name the entry holds: inline items, then file items.
    pub fn item_names(&self) -> impl Iterator<Item = &str> {
        self.items
            .keys()
            .chain(self.files.keys())
            .map(String::as_str)
    }

    /// `job paste.nomad.hcl`, `secret nomad/jobs/paste`.
    pub fn describe(&self) -> String {
        format!("{} {}", self.kind, self.id())
    }
}

fn unknown_kind(file: &str) -> String {
    let suffixes: Vec<String> = ResourceKind::SUFFIXES
        .iter()
        .map(|(s, _)| format!("`*{s}`"))
        .collect();
    format!(
        "the file '{file}' does not say what it is: name it with one of the suffixes {}, or set `kind:` ({}) on the entry",
        suffixes.join(", "),
        ResourceKind::ALL
            .iter()
            .map(|k| k.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// `resources` as written: the bare-string and map forms.
#[derive(Deserialize)]
#[serde(untagged)]
enum RawEntry {
    File(String),
    Full(Box<RawEntryMap>),
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RawEntryMap {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file: Option<String>,
    /// `secret: NAME`: inline items for the cluster's secret store (a Nomad
    /// variable path, a Kubernetes Secret name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    secret: Option<String>,
    /// `config: NAME`: plain items and files (a Nomad variable path, a
    /// Kubernetes ConfigMap name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    config: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    items: Items,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ignore: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    live_vars: Vec<String>,
    #[serde(default, skip_serializing_if = "RawFiles::is_empty")]
    files: RawFiles,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    attach: Option<PolicyAttach>,
    /// A Secret's type; on a file entry without `kind`, the entity type of
    /// the former `resources: [{ type, file }]` form.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    ty: Option<String>,
}

/// `files` as written: `{ name: file }`, or a bare list of files.
#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum RawFiles {
    Map(IndexMap<String, String>),
    List(Vec<String>),
}

impl Default for RawFiles {
    fn default() -> Self {
        RawFiles::Map(IndexMap::new())
    }
}

impl RawFiles {
    fn is_empty(&self) -> bool {
        match self {
            RawFiles::Map(m) => m.is_empty(),
            RawFiles::List(l) => l.is_empty(),
        }
    }
}

impl RawEntryMap {
    fn resolve(self) -> Result<ResourceEntry, String> {
        let named = match (&self.secret, &self.config) {
            (Some(_), Some(_)) => {
                return Err("a resource entry is a `secret` or a `config`, not both".to_owned());
            }
            (Some(_), None) => Some(ResourceKind::Secret),
            (None, Some(_)) => Some(ResourceKind::Config),
            (None, None) => None,
        };
        let kind = match (&self.kind, named, &self.file) {
            (Some(k), ..) => ResourceKind::parse(k).ok_or_else(|| {
                format!(
                    "'{k}' is not a resource kind; use one of {}",
                    ResourceKind::ALL
                        .iter()
                        .map(|k| k.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?,
            (None, Some(kind), None) => kind,
            (None, None, Some(file)) => match (&self.ty, ResourceKind::from_file(file)) {
                (Some(ty), _) => ResourceKind::parse(ty)
                    .filter(|k| k.is_file())
                    .ok_or_else(|| format!("'{ty}' is not a resource type Buckle can apply"))?,
                (None, Some(kind)) => kind,
                (None, None) => return Err(unknown_kind(file)),
            },
            (None, None, None) => {
                return Err("a resource entry names a `file`, a `secret` or a `config`".to_owned());
            }
            (None, Some(_), Some(_)) => {
                return Err(
                    "a resource entry is a `file`, a `secret` or a `config`, not one and another"
                        .to_owned(),
                );
            }
        };
        let mut entry = ResourceEntry::new(kind);
        let fail = |field: &str| format!("`{field}` does not apply to a {}", kind.label());
        if kind.is_file() {
            entry.file = Some(
                self.file
                    .ok_or_else(|| format!("a {} entry names its `file`", kind.label()))?,
            );
            if self.secret.is_some() {
                return Err(fail("secret"));
            }
            if self.config.is_some() {
                return Err(fail("config"));
            }
            if !self.items.is_empty() {
                return Err(fail("items"));
            }
        } else {
            if self.file.is_some() {
                return Err(fail("file"));
            }
            let written = match kind {
                ResourceKind::Secret => self.secret,
                _ => self.config,
            };
            entry.name = Some(written.or(self.name.clone()).ok_or_else(|| {
                format!(
                    "a {k} entry names its {k}: `{k}: nomad/jobs/NAME` (a Nomad variable path) or `{k}: NAME` (a Kubernetes {})",
                    if kind == ResourceKind::Secret { "Secret" } else { "ConfigMap" },
                    k = kind.as_str(),
                )
            })?);
            entry.items = self.items;
        }
        if kind == ResourceKind::Policy {
            entry.name = self.name;
        } else if self.name.is_some() && kind.is_file() {
            return Err(fail("name"));
        }
        if !self.ignore.is_empty() {
            if !kind.supports_ignore() {
                return Err(format!(
                    "`ignore` does not apply to a {}: only jobs, namespaces, node pools, quotas and manifests are diffed field by field",
                    kind.label()
                ));
            }
            entry.ignore = self.ignore;
        }
        if !self.live_vars.is_empty() {
            if kind != ResourceKind::Job {
                return Err(fail("live_vars"));
            }
            entry.live_vars = self.live_vars;
        }
        if !self.files.is_empty() {
            entry.files = match (kind, self.files) {
                (ResourceKind::Job | ResourceKind::Config, RawFiles::Map(map)) => map,
                (ResourceKind::Config, RawFiles::List(list)) => list
                    .into_iter()
                    .map(|file| {
                        let name = file.strip_suffix(".j2").unwrap_or(&file).to_owned();
                        (name, file)
                    })
                    .collect(),
                (ResourceKind::Job, RawFiles::List(_)) => {
                    return Err("a job's `files` map variable names to files: `files: { app_config: config.yaml }`, read as `var.app_config`".to_owned());
                }
                _ => return Err(fail("files")),
            };
            if let Some(name) = entry.files.keys().find(|k| entry.items.contains_key(*k)) {
                return Err(format!(
                    "the item '{name}' is both in `items` and in `files`"
                ));
            }
        }
        if self.attach.is_some() {
            if kind != ResourceKind::Policy {
                return Err(fail("attach"));
            }
            entry.attach = self.attach;
        }
        if kind == ResourceKind::Secret {
            entry.secret_type = self.ty;
        }
        Ok(entry)
    }
}

impl<'de> Deserialize<'de> for ResourceEntry {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let entry = match RawEntry::deserialize(d)? {
            RawEntry::File(file) => ResourceEntry::file(file),
            RawEntry::Full(map) => map.resolve(),
        };
        entry.map_err(serde::de::Error::custom)
    }
}

impl Serialize for ResourceEntry {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut raw = RawEntryMap {
            kind: Some(self.kind.as_str().to_owned()),
            file: self.file.clone(),
            items: self.items.clone(),
            ignore: self.ignore.clone(),
            live_vars: self.live_vars.clone(),
            files: RawFiles::Map(self.files.clone()),
            attach: self.attach.clone(),
            ty: self.secret_type.clone(),
            ..RawEntryMap::default()
        };
        match self.kind {
            ResourceKind::Secret => raw.secret = self.name.clone(),
            ResourceKind::Config => raw.config = self.name.clone(),
            _ => raw.name = self.name.clone(),
        }
        raw.serialize(s)
    }
}

/// How long an apply waits on the scheduler for a workload's objects.
/// Scheduler-neutral: each executor maps them onto what its scheduler
/// reports.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkloadTimeouts {
    /// For a placement the scheduler cannot make yet (Nomad's blocked
    /// evaluation, say a static port the old allocation still holds),
    /// before the apply fails.
    #[serde(
        default,
        with = "humantime_serde",
        skip_serializing_if = "Option::is_none"
    )]
    pub placement: Option<std::time::Duration>,
    /// For a rollout to finish (Nomad's deployment) once placed. The
    /// scheduler's own deadlines (`progress_deadline`) usually end it first.
    #[serde(
        default,
        with = "humantime_serde",
        skip_serializing_if = "Option::is_none"
    )]
    pub rollout: Option<std::time::Duration>,
}

/// The task kinds a workload's `actions:` may use.
pub const WORKLOAD_ACTION_KINDS: &[&str] = &["dispatch"];

/// An action every workload with a job offers without declaring it. The
/// names are scheduler-neutral: on Nomad, `restart` restarts the jobs'
/// allocations, `stop` stops the jobs and `revert` re-registers each job's
/// last stable version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImplicitAction {
    pub name: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub confirm: bool,
}

/// The implicit actions, in the order the UI lists them.
pub const IMPLICIT_ACTIONS: &[ImplicitAction] = &[
    ImplicitAction {
        name: "restart",
        label: "Restart",
        description: "Restart the running allocations of the workload's jobs in place.",
        confirm: false,
    },
    ImplicitAction {
        name: "stop",
        label: "Stop",
        description: "Stop the workload's jobs; their volumes and variables stay. The next rollout that changes the workload starts them again.",
        confirm: true,
    },
    ImplicitAction {
        name: "revert",
        label: "Roll back",
        description: "Re-register each job's newest stable version older than the running one.",
        confirm: true,
    },
];

/// `dispatch:`, the workload action kind that dispatches a parameterized
/// job with fixed meta (and payload).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchSpec {
    /// The parameterized job's id.
    pub job: String,
    /// The job's namespace; absent: the workload's, else `default`.
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    pub meta: IndexMap<String, String>,
    /// The dispatch payload, as text.
    #[serde(default)]
    pub payload: Option<String>,
}

/// The `unit.yaml` of a unit that each of its targets takes by itself: a
/// `nomad` or `kubernetes` unit, or one of an outside driver.
#[derive(Debug, Clone, Serialize)]
pub struct WorkloadConfig {
    /// The driver it is a unit of.
    pub kind: ClusterKind,
    /// The unit's id.
    pub name: String,
    pub description: String,
    pub labels: IndexMap<String, serde_yaml::Value>,
    /// Selects among its driver's targets. Absent means every one.
    pub when: Option<Filter>,
    /// Units and groups that must apply before this one.
    pub needs: Vec<Need>,
    /// Defaults; fleet vars override. On Nomad they become the job's HCL2
    /// variables.
    pub vars: IndexMap<String, serde_yaml::Value>,
    /// When a plan waits for an operator; the stricter of this and the
    /// phase's holds.
    pub approval: Option<ApprovalPolicy>,
    /// How many placements of this workload a rollout changes at once,
    /// across every phase. Absent: only the phase's `parallel` limits them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallel: Option<Parallelism>,
    /// Failed placements of this workload a rollout tolerates before it
    /// starts no further one and holds what needs them. Absent: none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_failures: Option<FailureBudget>,
    /// How long a rollout watches the placement after a run that changed
    /// this workload (else one health reading).
    #[serde(with = "humantime_serde")]
    pub bake: Option<std::time::Duration>,
    pub drift: Option<DriftPolicy>,
    /// Extra checks beside the implicit ones (each job's deployment and
    /// allocations; a Deployment's rollout and pods).
    pub health: Vec<HealthDecl>,
    pub removal: WorkloadRemoval,
    /// Files passed to every job as string variables, by variable name.
    pub files: IndexMap<String, String>,
    /// The objects the workload consists of, in the order they apply.
    pub resources: Vec<ResourceEntry>,
    /// The namespace the workload's entities live in; created if missing.
    /// On Nomad it is the namespace of the variables (and of a job whose
    /// spec names none); on Kubernetes the one objects without a namespace
    /// land in. Absent: the scheduler's default namespace.
    pub namespace: Option<String>,
    /// How long an apply waits on the scheduler; absent: the driver's
    /// defaults.
    pub timeouts: WorkloadTimeouts,
    /// Entries (by file or secret name) whose change restarts the jobs even
    /// when their specs did not change.
    pub restart_on: Vec<String>,
    /// Extra actions beside the implicit ones (Restart, Stop and Roll back
    /// on every job), in a host unit's shape; their kinds are the workload
    /// action kinds (`dispatch`).
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub actions: IndexMap<String, super::ActionDecl>,
    /// The `spec` of an outside driver's unit, as written.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spec: Option<serde_json::Value>,
}

impl WorkloadConfig {
    /// The actions the workload offers without declaring them: none for a
    /// workload without a job.
    pub fn implicit_actions(&self) -> &'static [ImplicitAction] {
        if self.jobs().next().is_some() {
            IMPLICIT_ACTIONS
        } else {
            &[]
        }
    }

    /// The job entries, in order.
    pub fn jobs(&self) -> impl Iterator<Item = &ResourceEntry> {
        self.resources
            .iter()
            .filter(|r| r.kind == ResourceKind::Job)
    }

    /// The entries of `kind`, in order.
    pub fn of_kind(&self, kind: ResourceKind) -> impl Iterator<Item = &ResourceEntry> {
        self.resources.iter().filter(move |r| r.kind == kind)
    }

    /// What `restart_on` may name: each entry's id.
    pub fn resource_ids(&self) -> Vec<&str> {
        self.resources.iter().map(ResourceEntry::id).collect()
    }

    /// Every file beside `unit.yaml` the workload references, with the kind that
    /// names it.
    pub fn referenced_files(&self) -> Vec<(ResourceKind, &str)> {
        let mut out: Vec<(ResourceKind, &str)> = Vec::new();
        for r in &self.resources {
            if let Some(file) = &r.file {
                out.push((r.kind, file.as_str()));
            }
            out.extend(r.files.values().map(|f| (r.kind, f.as_str())));
        }
        out.extend(self.files.values().map(|f| (ResourceKind::Job, f.as_str())));
        out
    }

    /// The files the scheduler stores in clear (job specs, manifests), which
    /// must not carry secret values.
    pub fn spec_files(&self) -> Vec<&str> {
        self.resources
            .iter()
            .filter(|r| r.kind.runs())
            .filter_map(|r| r.file.as_deref())
            .collect()
    }

    /// Entries that are declared twice (same kind and id).
    pub fn duplicates(&self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for r in &self.resources {
            if !seen.insert((r.kind, r.id().to_owned())) {
                out.push(r.describe());
            }
        }
        out
    }

    /// Items set twice within the entries of one kind and name (two
    /// `config` entries for one ConfigMap, say). A `secret` and a `config`
    /// of the same name are different objects on Kubernetes and one Nomad
    /// variable, so the Nomad executor checks their items against each other
    /// when it merges them.
    pub fn item_collisions(&self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for r in self.resources.iter().filter(|r| r.kind.is_items()) {
            for item in r.item_names() {
                if !seen.insert((r.kind, r.id(), item)) {
                    out.push(format!("sets the item '{item}' of {} twice", r.describe()));
                }
            }
        }
        out
    }

    /// The first job or manifest that precedes an entity of the same
    /// workload, if any: almost always the other way round was meant.
    pub fn ordering_problem(&self) -> Option<String> {
        let first_run = self.resources.iter().position(|r| r.kind.runs())?;
        let later_entity = self.resources[first_run + 1..]
            .iter()
            .find(|r| !r.kind.runs())?;
        Some(format!(
            "lists {} before {}; resources apply in list order, so the {} should usually come first",
            self.resources[first_run].describe(),
            later_entity.describe(),
            later_entity.kind,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Driver;
    use rstest::rstest;
    use std::time::Duration;

    fn nomad(yaml: &str) -> crate::Result<WorkloadConfig> {
        WorkloadConfig::parse(ClusterKind::Nomad, "w", yaml)
    }

    fn kubernetes(yaml: &str) -> crate::Result<WorkloadConfig> {
        WorkloadConfig::parse(ClusterKind::Kubernetes, "w", yaml)
    }

    const NOMAD: &str = r#"description: Atuin shell-history sync server.
when: 'target.groups contains "home-cluster"'
needs: [nomad/postgresql, host/nomad]
vars:
  atuin_version: "18.6.1"
health:
  - name: api
    http: { url: 'http://atuin.example/', expect: { status: 200 } }
    required: false
spec:
  resources:
    - secret: nomad/jobs/atuin
      items:
        DATABASE_URL: 'postgres://atuin:{{ secrets.ATUIN_DB_PASSWORD }}@db/atuin'
        ATUIN_OPEN_REGISTRATION: "false"
    - { file: atuin.policy.hcl, attach: { job: atuin } }
    - anonymous.policy.hcl
    - { file: atuin.nomad.hcl, live_vars: [atuin_version], ignore: ['Meta[autoupdate.*]'], files: { config: config.toml } }
    - atuin-backup.job.hcl
"#;

    #[test]
    fn a_nomad_workload_parses_in_list_order() {
        let w = nomad(NOMAD).expect("workload parses");
        assert_eq!(
            w.needs,
            vec![
                Need::unit(Driver::Nomad, "postgresql"),
                Need::unit(Driver::Host, "nomad")
            ]
        );
        let kinds: Vec<ResourceKind> = w.resources.iter().map(|r| r.kind).collect();
        assert_eq!(
            kinds,
            vec![
                ResourceKind::Secret,
                ResourceKind::Policy,
                ResourceKind::Policy,
                ResourceKind::Job,
                ResourceKind::Job
            ]
        );
        assert_eq!(w.resources[0].id(), "nomad/jobs/atuin");
        assert_eq!(w.resources[0].items.len(), 2);
        assert_eq!(w.resources[1].attach.as_ref().unwrap().job, "atuin");
        assert!(w.resources[2].attach.is_none());
        let job = &w.resources[3];
        assert_eq!(job.live_vars, vec!["atuin_version"]);
        assert_eq!(job.ignore, vec!["Meta[autoupdate.*]"]);
        assert_eq!(job.files["config"], "config.toml");
        assert_eq!(w.jobs().count(), 2);
        assert_eq!(w.health[0].display_name(), "api");
        assert!(!w.health[0].required);
        assert_eq!(w.removal, WorkloadRemoval::Stop);
        let files: Vec<&str> = w.referenced_files().into_iter().map(|(_, f)| f).collect();
        assert_eq!(
            files,
            vec![
                "atuin.policy.hcl",
                "anonymous.policy.hcl",
                "atuin.nomad.hcl",
                "config.toml",
                "atuin-backup.job.hcl"
            ]
        );
        assert_eq!(
            w.spec_files(),
            vec!["atuin.nomad.hcl", "atuin-backup.job.hcl"]
        );
        assert!(w.ordering_problem().is_none());
        assert!(w.duplicates().is_empty());
    }

    #[test]
    fn a_kubernetes_workload_parses() {
        let w = kubernetes(
            r#"removal: purge
spec:
  namespace: monitoring
  resources:
    - secret: grafana-admin
      type: Opaque
      items: { admin-password: '{{ secrets.GRAFANA_ADMIN_PASSWORD }}' }
    - grafana.yaml.j2
    - { file: web.json, ignore: [spec.replicas] }
"#,
        )
        .unwrap();
        let kinds: Vec<ResourceKind> = w.resources.iter().map(|r| r.kind).collect();
        assert_eq!(
            kinds,
            vec![
                ResourceKind::Secret,
                ResourceKind::Manifest,
                ResourceKind::Manifest
            ]
        );
        assert_eq!(w.resources[0].secret_type.as_deref(), Some("Opaque"));
        assert_eq!(w.removal, WorkloadRemoval::Purge);
    }

    #[test]
    fn an_entity_only_workload_parses_with_explicit_kinds() {
        let w = nomad(
            "removal: keep\nspec:\n  resources:\n    - team-a.namespace.hcl\n    - pis.pool.hcl\n    - { kind: quota, file: team-a.hcl }\n",
        )
        .unwrap();
        let kinds: Vec<ResourceKind> = w.resources.iter().map(|r| r.kind).collect();
        assert_eq!(
            kinds,
            vec![
                ResourceKind::Namespace,
                ResourceKind::NodePool,
                ResourceKind::Quota
            ]
        );
        assert_eq!(w.removal, WorkloadRemoval::Keep);
    }

    #[rstest]
    #[case::nothing(ClusterKind::Nomad, "", true)]
    #[case::a_secret_on_either(ClusterKind::Kubernetes, "{ secret: s, items: { a: b } }", true)]
    #[case::a_job(ClusterKind::Nomad, "x.nomad.hcl", true)]
    #[case::a_job_on_kubernetes(ClusterKind::Kubernetes, "x.nomad.hcl", false)]
    #[case::a_manifest_on_nomad(ClusterKind::Nomad, "x.yaml", false)]
    fn a_unit_lists_only_what_its_driver_applies(
        #[case] kind: ClusterKind,
        #[case] resource: &str,
        #[case] valid: bool,
    ) {
        let yaml = format!("spec:\n  resources: [{resource}]\n");
        assert_eq!(WorkloadConfig::parse(kind, "w", &yaml).is_ok(), valid);
    }

    #[test]
    fn a_config_lists_its_files_as_items_and_may_share_a_secrets_name() {
        let w = nomad(
            "spec:\n  resources:\n    - { secret: nomad/jobs/x, items: { token: '{{ secrets.T }}' } }\n    - { config: nomad/jobs/x, files: [config.yaml, extra.toml.j2], items: { mode: fast } }\n    - { config: other, files: { app.conf: app.conf.j2 } }\n    - x.nomad.hcl\n",
        )
        .unwrap();
        let config = &w.resources[1];
        assert_eq!(config.kind, ResourceKind::Config);
        assert_eq!(config.id(), "nomad/jobs/x");
        assert_eq!(config.describe(), "config nomad/jobs/x");
        assert_eq!(
            config.item_names().collect::<Vec<_>>(),
            vec!["mode", "config.yaml", "extra.toml"]
        );
        assert_eq!(config.files["extra.toml"], "extra.toml.j2");
        assert_eq!(w.resources[2].files["app.conf"], "app.conf.j2");
        assert!(w.duplicates().is_empty());
        assert!(w.item_collisions().is_empty());
        let files: Vec<(ResourceKind, &str)> = w.referenced_files();
        assert!(files.contains(&(ResourceKind::Config, "config.yaml")));
        assert!(files.contains(&(ResourceKind::Config, "app.conf.j2")));
        assert!(w.resource_ids().contains(&"other"));
        // Serialising keeps the entry a config.
        let yaml = serde_yaml::to_string(&w).unwrap();
        assert!(yaml.contains("config: nomad/jobs/x"), "{yaml}");
    }

    #[test]
    fn an_item_set_twice_within_one_config_is_a_collision() {
        let w = nomad(
            "spec:\n  resources:\n    - { config: c, files: [a.yaml] }\n    - { config: c, items: { a.yaml: text } }\n    - { secret: c, items: { a.yaml: 's' } }\n",
        )
        .unwrap();
        assert_eq!(
            w.item_collisions(),
            vec!["sets the item 'a.yaml' of config c twice"]
        );
    }

    #[test]
    fn ordering_and_duplicates_are_pointed_out() {
        let w = nomad("spec:\n  resources: [x.nomad.hcl, x.volume.hcl, x.nomad.hcl]\n").unwrap();
        let problem = w.ordering_problem().unwrap();
        assert!(
            problem.contains("job x.nomad.hcl before volume x.volume.hcl"),
            "{problem}"
        );
        assert_eq!(w.duplicates(), vec!["job x.nomad.hcl"]);
        // A policy attached to a job may follow it.
        let w = nomad("spec:\n  resources: [x.volume.hcl, x.nomad.hcl]\n").unwrap();
        assert!(w.ordering_problem().is_none());
    }

    #[rstest]
    #[case::tasks("spec:\n  tasks: []\n", "unknown field")]
    #[case::handlers("spec:\n  handlers: {}\n", "unknown field")]
    #[case::facts("spec:\n  facts: { provides: [a] }\n", "unknown field")]
    #[case::removal("removal: delete\n", "unknown variant")]
    #[case::unknown_suffix("spec:\n  resources: [x.hcl]\n", "does not say what it is")]
    #[case::unknown_kind(
        "spec:\n  resources: [{ kind: deployment, file: x.yaml }]\n",
        "not a resource kind"
    )]
    #[case::attach_on_a_job(
        "spec:\n  resources: [{ file: x.nomad.hcl, attach: { job: a } }]\n",
        "does not apply to a job"
    )]
    #[case::job_files_as_a_list(
        "spec:\n  resources: [{ file: x.nomad.hcl, files: [config.yaml] }]\n",
        "map variable names to files"
    )]
    #[case::config_and_secret("spec:\n  resources: [{ config: c, secret: s }]\n", "not both")]
    #[case::config_item_twice(
        "spec:\n  resources: [{ config: c, files: [a.yaml], items: { a.yaml: x } }]\n",
        "both in `items` and in `files`"
    )]
    #[case::config_with_a_file(
        "spec:\n  resources: [{ config: c, file: a.yaml }]\n",
        "not one and another"
    )]
    #[case::files_on_a_volume(
        "spec:\n  resources: [{ file: x.volume.hcl, files: { a: a.yaml } }]\n",
        "does not apply to a volume"
    )]
    #[case::live_vars_on_a_volume(
        "spec:\n  resources: [{ file: x.volume.hcl, live_vars: [v] }]\n",
        "does not apply to a volume"
    )]
    #[case::ignore_on_a_volume(
        "spec:\n  resources: [{ file: x.volume.hcl, ignore: [Name] }]\n",
        "does not apply to a volume"
    )]
    #[case::items_on_a_file(
        "spec:\n  resources: [{ file: x.nomad.hcl, items: { a: b } }]\n",
        "does not apply to a job"
    )]
    #[case::nothing_named("spec:\n  resources: [{ kind: job }]\n", "names its `file`")]
    #[case::two_things(
        "spec:\n  resources: [{ file: x.nomad.hcl, secret: p }]\n",
        "not one and another"
    )]
    #[case::empty_map(
        "spec:\n  resources: [{ ignore: [a] }]\n",
        "names a `file`, a `secret` or a `config`"
    )]
    #[case::key_of_2x("policies: [x.policy.hcl]\n", "under `spec.resources`")]
    #[case::spec_key_at_the_top("resources: [x.nomad.hcl]\n", "goes under `spec`")]
    fn bad_workloads_are_rejected(#[case] yaml: &str, #[case] needle: &str) {
        let err = nomad(yaml).expect_err(yaml);
        let text = format!("{} {}", err.message(), err.description());
        assert!(text.contains(needle), "{yaml}: {text}");
    }

    #[rstest]
    #[case::absent("", WorkloadTimeouts::default())]
    #[case::placement(
        "timeouts: { placement: 10m }",
        WorkloadTimeouts { placement: Some(Duration::from_secs(600)), rollout: None }
    )]
    #[case::both(
        "timeouts: { placement: 30s, rollout: 2h }",
        WorkloadTimeouts {
            placement: Some(Duration::from_secs(30)),
            rollout: Some(Duration::from_secs(7200)),
        }
    )]
    fn timeouts_are_optional_durations(#[case] yaml: &str, #[case] expected: WorkloadTimeouts) {
        let w = nomad(&format!("spec: {{ {yaml} }}")).unwrap();
        assert_eq!(w.timeouts, expected);
    }

    #[test]
    fn unknown_timeouts_are_refused() {
        assert!(nomad("spec: { timeouts: { plaecment: 10m } }").is_err());
    }

    #[rstest]
    #[case("paste.nomad.hcl", Some(ResourceKind::Job))]
    #[case("paste.job.hcl.j2", Some(ResourceKind::Job))]
    #[case("data.volume.hcl", Some(ResourceKind::Volume))]
    #[case("pis.pool.hcl", Some(ResourceKind::NodePool))]
    #[case("grafana.yaml.j2", Some(ResourceKind::Manifest))]
    #[case("grafana.yml", Some(ResourceKind::Manifest))]
    #[case("paste.hcl", None)]
    #[case("config.toml", None)]
    fn kinds_come_from_file_suffixes(#[case] file: &str, #[case] kind: Option<ResourceKind>) {
        assert_eq!(ResourceKind::from_file(file), kind);
    }
}
