//! The task contract and its registry.
//!
//! A task kind is a unit struct implementing [`Task`] and registered with
//! [`crate::register_task!`]. The engine never sees the typed `Spec`; it
//! works through the object-safe [`DynTask`], which is blanket-implemented.

use crate::model::RemovalPolicy;
use crate::plan::{Planned, ResourceKey};
use crate::secrets::SecretStore;
use crate::selectors::HostContext;
use crate::state::ResourceRecord;
use crate::system::System;
use crate::template::Templater;
use crate::{Platform, Platforms};
use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::any::Any;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

/// Whether the engine is planning (read-only) or applying.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Plan,
    Apply,
}

/// Read access to the module's files in the revision tree.
#[async_trait]
pub trait Source: Send + Sync {
    /// Reads `path` relative to the module's `files/` directory. `Ok(None)` when absent.
    async fn read(&self, path: &Path) -> crate::Result<Option<Vec<u8>>>;

    /// Lists files under `path` (relative), recursively, as relative paths.
    async fn list(&self, path: &Path) -> crate::Result<Vec<PathBuf>>;

    /// Whether `path` is there, for a source that can say without reading.
    fn has(&self, _path: &Path) -> Option<bool> {
        None
    }
}

/// A [`Source`] over a directory on disk.
#[derive(Debug, Clone)]
pub struct DirSource {
    pub root: PathBuf,
}

impl DirSource {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn resolve(&self, path: &Path) -> crate::Result<PathBuf> {
        // `has_root` catches `/abs` on Windows too, where `is_absolute` wants a drive letter.
        if path.is_absolute()
            || path.has_root()
            || path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(crate::error::user(
                format!(
                    "The source path '{}' must be relative and may not contain '..'.",
                    path.display()
                ),
                &["Reference files relative to the unit's folder."],
            ));
        }
        Ok(self.root.join(path))
    }
}

#[async_trait]
impl Source for DirSource {
    async fn read(&self, path: &Path) -> crate::Result<Option<Vec<u8>>> {
        use crate::error::HumanizableResult;
        match tokio::fs::read(self.resolve(path)?).await {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).to_human_error(),
        }
    }

    async fn list(&self, path: &Path) -> crate::Result<Vec<PathBuf>> {
        let base = self.resolve(path)?;
        let mut out = Vec::new();
        let mut stack = vec![base.clone()];
        while let Some(dir) = stack.pop() {
            let mut rd = match tokio::fs::read_dir(&dir).await {
                Ok(rd) => rd,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(crate::error::HumanizableError::to_human_error(e)),
            };
            while let Some(entry) = rd
                .next_entry()
                .await
                .map_err(crate::error::HumanizableError::to_human_error)?
            {
                let p = entry.path();
                if p.is_dir() {
                    stack.push(p);
                } else if let Ok(rel) = p.strip_prefix(&base) {
                    out.push(rel.to_path_buf());
                }
            }
        }
        out.sort();
        Ok(out)
    }

    fn has(&self, path: &Path) -> Option<bool> {
        Some(self.resolve(path).is_ok_and(|p| p.exists()))
    }
}

/// A [`Source`] with no files, for contexts that have no module behind them
/// (fact collection, removals of resources whose module left the revision).
#[derive(Debug, Clone, Copy, Default)]
pub struct EmptySource;

#[async_trait]
impl Source for EmptySource {
    async fn read(&self, _path: &Path) -> crate::Result<Option<Vec<u8>>> {
        Ok(None)
    }

    async fn list(&self, _path: &Path) -> crate::Result<Vec<PathBuf>> {
        Ok(Vec::new())
    }
}

/// A credential a task asks for on the host's behalf: a Buckle-issued
/// identity for `purpose`, exchanged the way the cluster takes it (a Nomad
/// ACL token, a Kubernetes bearer token), or, with the purpose `audience`,
/// the identity itself for the `fleet.identities` entry `target` names.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CredentialRequest {
    /// The cluster target, as `fleet.targets` names it; for the purpose
    /// `audience`, the name of a `fleet.identities` entry.
    pub target: String,
    /// `read`, `deploy`, `drain` or `audience`.
    pub purpose: String,
    pub kind: crate::model::ClusterKind,
    /// The API the credential is exchanged at; `None`: the local default.
    pub api: Option<String>,
}

/// What a host asks a cluster's steward to do to the host's own node. The
/// host holds no credential for it: the server checks the request and the
/// steward acts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum NodeOp {
    /// Read the node's state; changes nothing.
    Status,
    /// Hand the node back to the scheduler: stop a drain, mark it eligible
    /// (Kubernetes: uncordon).
    Undrain,
    /// Take the node out of scheduling and move its work elsewhere
    /// (Kubernetes: cordon and evict).
    Drain,
    /// A token the node presents to join the cluster, for the pool the
    /// server picks.
    Join,
}

impl NodeOp {
    pub fn as_str(self) -> &'static str {
        match self {
            NodeOp::Status => "status",
            NodeOp::Undrain => "undrain",
            NodeOp::Drain => "drain",
            NodeOp::Join => "join",
        }
    }
}

impl std::fmt::Display for NodeOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A node operation on `target` (a cluster, as `fleet.targets` names it).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NodeRequest {
    pub target: String,
    pub op: NodeOp,
    /// `drain`: how long the node's work gets to move before it is stopped;
    /// `None`: the steward's default.
    pub deadline: Option<std::time::Duration>,
}

/// How a node operation went, and the node's state after it.
#[derive(Clone, Default)]
pub struct NodeReply {
    /// Whether the scheduler knows a live node of the host's name.
    pub registered: bool,
    /// Whether the scheduler places work on it.
    pub eligible: bool,
    pub draining: bool,
    /// Whether the operation changed anything.
    pub changed: bool,
    /// What happened, one line.
    pub summary: String,
    /// `join`: the pool the token is for (empty: the scheduler's default).
    pub pool: String,
    /// `join`: the token.
    pub token: Option<secrecy::SecretString>,
}

impl std::fmt::Debug for NodeReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeReply")
            .field("registered", &self.registered)
            .field("eligible", &self.eligible)
            .field("draining", &self.draining)
            .field("changed", &self.changed)
            .field("summary", &self.summary)
            .field("pool", &self.pool)
            .finish_non_exhaustive()
    }
}

/// Issues cluster credentials to tasks. The agent provides one; local runs
/// have none.
#[async_trait]
pub trait ClusterCredentials: Send + Sync + std::fmt::Debug {
    async fn credential(&self, request: &CredentialRequest)
    -> crate::Result<secrecy::SecretString>;

    /// Asks the cluster's steward, through the server, for an operation on
    /// this host's own node.
    async fn node(&self, request: &NodeRequest) -> crate::Result<NodeReply> {
        Err(crate::error::user(
            format!(
                "Nothing here can ask {}'s steward for a node operation.",
                request.target
            ),
            &["Run it through the Buckle server on an enrolled agent."],
        ))
    }
}

/// Everything a task needs while planning or applying.
#[derive(Clone)]
pub struct Cx {
    pub mode: Mode,
    pub system: Arc<dyn System>,
    /// The host context scoped to the current module and task.
    pub host: Arc<HostContext>,
    pub templater: Arc<Templater>,
    /// The current module's files.
    pub source: Arc<dyn Source>,
    pub module: String,
    /// Secrets available to this host (also reachable via `host.secrets`).
    pub secrets: Arc<SecretStore>,
    /// Checks waived for this run (module/check names), for `continue` after a failure.
    pub waived_checks: Arc<Vec<String>>,
    /// The resource's existing record from state, so a task knows what Buckle
    /// itself installed, enabled or wrote before (and can diff against the
    /// previous shadow). `None` when the resource is new, and for handlers.
    pub previous: Option<Arc<ResourceRecord>>,
    /// Cluster credentials, when the host's agent can obtain them.
    pub clusters: Option<Arc<dyn ClusterCredentials>>,
    /// Where a step being applied says how far it got (the last line its
    /// command printed). Quiet outside an apply.
    pub progress: Progress,
}

/// Reports how far a step being applied got, while it runs: the latest
/// message replaces the one before. Cheap to clone; the default reports
/// nothing.
#[derive(Clone, Default)]
pub struct Progress(Option<Arc<ReportFn>>);

type ReportFn = dyn Fn(&str) + Send + Sync;

impl Progress {
    pub fn new(report: impl Fn(&str) + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(report)))
    }

    /// Whether anything listens: a task need not gather progress otherwise.
    pub fn is_active(&self) -> bool {
        self.0.is_some()
    }

    pub fn report(&self, message: &str) {
        if let Some(report) = &self.0 {
            report(message);
        }
    }
}

impl std::fmt::Debug for Progress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.is_active() {
            "Progress(active)"
        } else {
            "Progress(none)"
        })
    }
}

impl Cx {
    pub fn platform(&self) -> Platform {
        self.system.platform()
    }

    /// Renders a template string that must not reference secrets.
    pub fn render_plain(&self, source: &str) -> crate::Result<String> {
        if Templater::needs_render(source) {
            self.templater.render_plain(source, &self.host)
        } else {
            Ok(source.to_owned())
        }
    }
}

/// A typed, idempotent operation on the host.
#[async_trait]
pub trait Task: Send + Sync + 'static {
    /// Deserialised from the YAML under the kind key, after the engine has
    /// rendered string scalars with [`Templater::render_plain`].
    type Spec: DeserializeOwned + Serialize + schemars::JsonSchema + Send + Sync + 'static;

    /// `file.template`, `apt.package`, …
    const KIND: &'static str;

    /// Resource locks the executor serialises on across modules.
    const LOCKS: &'static [&'static str] = &[];

    const PLATFORMS: Platforms = Platforms::ALL;

    /// Default removal policy for the kind. Cleanup for every kind; `command.run`
    /// has nothing to infer and reports "no cleanup defined" unless given `remove:`.
    const REMOVAL_DEFAULT: RemovalPolicy = RemovalPolicy::Cleanup;

    /// Removal of this kind can take unrelated things down (packages, users, groups);
    /// plans flag it with a caution.
    const REMOVAL_CAUTION: bool = false;

    /// One-line description of the kind for the catalog.
    const DESCRIPTION: &'static str = "";

    /// Stable identity for state tracking: a path, a package name, a unit name.
    fn key(spec: &Self::Spec) -> String;

    /// A human summary of the desired state, for plans: "nomad present", "/etc/x (0644 root:root)".
    fn describe(spec: &Self::Spec) -> String {
        Self::key(spec)
    }

    /// The locks a particular spec needs; by default [`Task::LOCKS`]. A kind
    /// can add spec-specific locks such as `file:/etc/hosts` so that two
    /// tasks editing the same file serialise across modules.
    fn locks(spec: &Self::Spec) -> Vec<String> {
        let _ = spec;
        Self::LOCKS.iter().map(|l| (*l).to_owned()).collect()
    }

    /// Whether this task runs on every apply because it has no idempotency
    /// guard (a `command.run` without `creates`, `unless`, `only_if` or
    /// `changed_when`). Plans flag such steps so the author sees the smell.
    fn always_runs(spec: &Self::Spec) -> bool {
        let _ = spec;
        false
    }

    /// Inspect the host. Pure: must not change anything.
    async fn plan(&self, cx: &Cx, spec: &Self::Spec) -> crate::Result<Planned>;

    /// Make it so. Only called when `plan` returned a change. Returns what to record.
    async fn apply(&self, cx: &Cx, spec: &Self::Spec, planned: &Planned) -> crate::Result<Applied>;

    /// Describe what `remove` would do for a recorded resource (shown as a plan warning).
    fn describe_removal(&self, record: &ResourceRecord) -> String {
        format!("remove {}", record.key)
    }

    /// Undo a previously applied resource.
    async fn remove(&self, cx: &Cx, record: &ResourceRecord) -> crate::Result<Applied> {
        let _ = (cx, record);
        Ok(Applied::skipped("this task kind does not define a cleanup"))
    }
}

/// What an apply or remove did, for state and telemetry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Applied {
    pub changed: bool,
    pub summary: String,
    /// Things created on the host that removal should undo.
    #[serde(default)]
    pub artefacts: Vec<Artefact>,
    /// Redacted render of written content, kept in state for future diffs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadow: Option<crate::secrets::Redacted<String>>,
    /// Digest of the real content written, for drift detection without reading secrets back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_digest: Option<crate::Digest>,
    /// The host must reboot for this change to take effect. The engine folds
    /// the requests of a run into [`crate::engine::ApplyOutcome::reboot`]; the
    /// task never reboots the host itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reboot: Option<crate::reboot::RebootRequest>,
}

impl Applied {
    pub fn changed(summary: impl Into<String>) -> Self {
        Self {
            changed: true,
            summary: summary.into(),
            ..Default::default()
        }
    }

    pub fn unchanged(summary: impl Into<String>) -> Self {
        Self {
            changed: false,
            summary: summary.into(),
            ..Default::default()
        }
    }

    pub fn skipped(reason: impl Into<String>) -> Self {
        Self::unchanged(reason)
    }

    pub fn with_artefact(mut self, artefact: Artefact) -> Self {
        self.artefacts.push(artefact);
        self
    }

    /// Asks for a reboot once the run has finished.
    pub fn with_reboot(mut self, request: crate::reboot::RebootRequest) -> Self {
        self.reboot = Some(request);
        self
    }

    pub fn with_shadow(
        mut self,
        shadow: crate::secrets::Redacted<String>,
        digest: crate::Digest,
    ) -> Self {
        self.shadow = Some(shadow);
        self.content_digest = Some(digest);
        self
    }
}

/// Something a task created that removal should undo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Artefact {
    File {
        path: PathBuf,
    },
    Directory {
        path: PathBuf,
    },
    Symlink {
        path: PathBuf,
    },
    Package {
        manager: String,
        name: String,
    },
    Repository {
        manager: String,
        name: String,
    },
    Unit {
        name: String,
        enabled: bool,
        started: bool,
        unit_file: Option<PathBuf>,
    },
    User {
        name: String,
    },
    Group {
        name: String,
    },
    Line {
        path: PathBuf,
        marker: String,
    },
    Rule {
        subsystem: String,
        id: String,
    },
    /// A path that existed before Buckle touched it (Buckle manages only its
    /// permissions): removal leaves it alone.
    Adopted {
        path: PathBuf,
    },
    Other {
        description: String,
    },
}

/// The description prefix buckle-std uses for an [`Artefact::Other`] that
/// marks an adopted path (before [`Artefact::Adopted`] existed).
pub const ADOPTED_OTHER_PREFIX: &str = "adopted (existed before Buckle; permissions only): ";

impl Artefact {
    /// The adopted path, for [`Artefact::Adopted`] and for the legacy
    /// [`Artefact::Other`] whose description starts with
    /// [`ADOPTED_OTHER_PREFIX`]. Removal must leave such a path alone.
    pub fn adopted_path(&self) -> Option<PathBuf> {
        match self {
            Artefact::Adopted { path } => Some(path.clone()),
            Artefact::Other { description } => description
                .strip_prefix(ADOPTED_OTHER_PREFIX)
                .map(PathBuf::from),
            _ => None,
        }
    }

    /// The text of the line a `file.line`-style [`Artefact::Line`] added or
    /// replaced, read from its JSON marker (`{"Added": {"line": …}}`), if any.
    pub fn line_text(&self) -> Option<String> {
        fn find(v: &serde_json::Value) -> Option<String> {
            match v {
                serde_json::Value::Object(map) => map
                    .get("line")
                    .and_then(|l| l.as_str().map(str::to_owned))
                    .or_else(|| map.values().find_map(find)),
                _ => None,
            }
        }
        match self {
            Artefact::Line { marker, .. } => {
                serde_json::from_str(marker).ok().as_ref().and_then(find)
            }
            _ => None,
        }
    }

    /// A namespaced identity for overlap checks between resources
    /// (`path:/etc/x`, `package:apt:nomad`, `user:sierra`…), or `None` for
    /// [`Artefact::Other`].
    pub fn identity(&self) -> Option<String> {
        Some(match self {
            Artefact::File { path } | Artefact::Directory { path } | Artefact::Symlink { path } => {
                format!("path:{}", path.to_string_lossy())
            }
            Artefact::Package { manager, name } => format!("package:{manager}:{name}"),
            Artefact::Repository { manager, name } => format!("repository:{manager}:{name}"),
            Artefact::Unit { name, .. } => format!("unit:{name}"),
            Artefact::User { name } => format!("user:{name}"),
            Artefact::Group { name } => format!("group:{name}"),
            Artefact::Line { path, marker } => {
                format!("line:{}:{marker}", path.to_string_lossy())
            }
            Artefact::Rule { subsystem, id } => format!("rule:{subsystem}:{id}"),
            Artefact::Adopted { path } => format!("path:{}", path.to_string_lossy()),
            Artefact::Other { .. } => format!("path:{}", self.adopted_path()?.to_string_lossy()),
        })
    }
}

/// Identities a desired spec claims from its fields: an absolute `path` or
/// `dest` names a filesystem path, and a `path` with a `line` names that line
/// in that file (so re-keying a `file.line` from its line to its regex is a
/// take-over, not a removal that reverts the line just written).
pub fn spec_identities(spec: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    for field in ["path", "dest"] {
        if let Some(id) = spec
            .get(field)
            .and_then(|v| v.as_str())
            .and_then(key_identity)
        {
            out.push(id);
        }
    }
    if let (Some(path), Some(line)) = (
        spec.get("path").and_then(|v| v.as_str()),
        spec.get("line").and_then(|v| v.as_str()),
    ) {
        out.push(format!("line-text:{path}:{line}"));
    }
    out
}

/// The identity a resource key implies on its own: an absolute path names a
/// filesystem path whatever the kind (`file.copy`, `file.template`, …).
pub fn key_identity(key: &str) -> Option<String> {
    let windows_abs = key.len() > 2
        && key.as_bytes()[0].is_ascii_alphabetic()
        && key.as_bytes()[1] == b':'
        && matches!(key.as_bytes()[2], b'/' | b'\\');
    (key.starts_with('/') || windows_abs).then(|| format!("path:{key}"))
}

/// Type-erased spec: a boxed `Task::Spec` plus the raw JSON it came from.
pub struct ErasedSpec {
    inner: Box<dyn Any + Send + Sync>,
    pub json: serde_json::Value,
}

impl ErasedSpec {
    pub fn downcast<S: 'static>(&self) -> Option<&S> {
        self.inner.downcast_ref::<S>()
    }
}

impl std::fmt::Debug for ErasedSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ErasedSpec({})", self.json)
    }
}

/// Object-safe view of a task kind used by the engine.
#[async_trait]
pub trait DynTask: Send + Sync {
    fn kind(&self) -> &'static str;
    fn locks(&self) -> &'static [&'static str];
    fn platforms(&self) -> Platforms;
    fn removal_default(&self) -> RemovalPolicy;
    fn removal_caution(&self) -> bool;
    fn description(&self) -> &'static str;
    fn schema(&self) -> schemars::Schema;
    /// Parses a (string-rendered) spec. Errors name the kind and the field.
    fn parse(&self, raw: serde_json::Value) -> crate::Result<ErasedSpec>;
    fn key(&self, spec: &ErasedSpec) -> String;
    fn describe(&self, spec: &ErasedSpec) -> String;
    /// See [`Task::locks`]. Defaults to [`DynTask::locks`].
    fn locks_for(&self, spec: &ErasedSpec) -> Vec<String> {
        let _ = spec;
        self.locks().iter().map(|l| (*l).to_owned()).collect()
    }
    /// See [`Task::always_runs`]. Defaults to `false`.
    fn always_runs(&self, spec: &ErasedSpec) -> bool {
        let _ = spec;
        false
    }
    async fn plan(&self, cx: &Cx, spec: &ErasedSpec) -> crate::Result<Planned>;
    async fn apply(&self, cx: &Cx, spec: &ErasedSpec, planned: &Planned) -> crate::Result<Applied>;
    fn describe_removal(&self, record: &ResourceRecord) -> String;
    async fn remove(&self, cx: &Cx, record: &ResourceRecord) -> crate::Result<Applied>;
}

impl std::fmt::Debug for dyn DynTask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DynTask({})", self.kind())
    }
}

fn wrong_spec(kind: &str) -> crate::Error {
    crate::error::system(
        format!("A spec of the wrong type was passed to the '{kind}' task."),
        &["This is a bug in the engine; please report it."],
    )
}

#[async_trait]
impl<T: Task> DynTask for T {
    fn kind(&self) -> &'static str {
        T::KIND
    }
    fn locks(&self) -> &'static [&'static str] {
        T::LOCKS
    }
    fn platforms(&self) -> Platforms {
        T::PLATFORMS
    }
    fn removal_default(&self) -> RemovalPolicy {
        T::REMOVAL_DEFAULT
    }
    fn removal_caution(&self) -> bool {
        T::REMOVAL_CAUTION
    }
    fn description(&self) -> &'static str {
        T::DESCRIPTION
    }
    fn schema(&self) -> schemars::Schema {
        schemars::schema_for!(T::Spec)
    }
    fn parse(&self, raw: serde_json::Value) -> crate::Result<ErasedSpec> {
        let spec: T::Spec = serde_json::from_value(raw.clone()).map_err(|e| {
            crate::error::wrap_user(
                e,
                format!("The '{}' task has an invalid spec.", T::KIND),
                &["Compare the task's fields against the kind's documentation (`buckle catalog`)."],
            )
        })?;
        Ok(ErasedSpec {
            inner: Box::new(spec),
            json: raw,
        })
    }
    fn key(&self, spec: &ErasedSpec) -> String {
        spec.downcast::<T::Spec>().map(T::key).unwrap_or_default()
    }
    fn describe(&self, spec: &ErasedSpec) -> String {
        spec.downcast::<T::Spec>()
            .map(T::describe)
            .unwrap_or_default()
    }
    fn always_runs(&self, spec: &ErasedSpec) -> bool {
        spec.downcast::<T::Spec>()
            .map(T::always_runs)
            .unwrap_or(false)
    }
    fn locks_for(&self, spec: &ErasedSpec) -> Vec<String> {
        spec.downcast::<T::Spec>()
            .map(<T as Task>::locks)
            .unwrap_or_else(|| T::LOCKS.iter().map(|l| (*l).to_owned()).collect())
    }
    async fn plan(&self, cx: &Cx, spec: &ErasedSpec) -> crate::Result<Planned> {
        let spec = spec
            .downcast::<T::Spec>()
            .ok_or_else(|| wrong_spec(T::KIND))?;
        Task::plan(self, cx, spec).await
    }
    async fn apply(&self, cx: &Cx, spec: &ErasedSpec, planned: &Planned) -> crate::Result<Applied> {
        let spec = spec
            .downcast::<T::Spec>()
            .ok_or_else(|| wrong_spec(T::KIND))?;
        Task::apply(self, cx, spec, planned).await
    }
    fn describe_removal(&self, record: &ResourceRecord) -> String {
        Task::describe_removal(self, record)
    }
    async fn remove(&self, cx: &Cx, record: &ResourceRecord) -> crate::Result<Applied> {
        Task::remove(self, cx, record).await
    }
}

/// An `inventory` entry: a `'static` task kind.
pub struct TaskRegistration(pub &'static dyn DynTask);

impl TaskRegistration {
    pub const fn new<T: DynTask>(task: &'static T) -> Self {
        Self(task)
    }
}

inventory::collect!(TaskRegistration);

/// All registered task kinds by name. Built once; duplicate kinds are a startup panic.
pub fn registry() -> &'static HashMap<&'static str, &'static dyn DynTask> {
    static REGISTRY: LazyLock<HashMap<&'static str, &'static dyn DynTask>> = LazyLock::new(|| {
        let mut map = HashMap::new();
        for reg in inventory::iter::<TaskRegistration> {
            if map.insert(reg.0.kind(), reg.0).is_some() {
                panic!("two task kinds are registered as '{}'", reg.0.kind());
            }
        }
        map
    });
    &REGISTRY
}

/// Looks up a task kind, with a helpful error listing the known kinds.
pub fn lookup(kind: &str) -> crate::Result<&'static dyn DynTask> {
    registry().get(kind).copied().ok_or_else(|| {
        let mut known: Vec<&str> = registry().keys().copied().collect();
        known.sort_unstable();
        crate::error::user(
            format!(
                "'{kind}' is not a task kind this Buckle knows about. Known kinds: {}.",
                known.join(", ")
            ),
            &[
                "Check the spelling of the task kind in unit.yaml.",
                "Run `buckle catalog` to list the available kinds.",
            ],
        )
    })
}

/// Derives the resource key for a task declaration: explicit `id` wins over the kind's key.
pub fn resource_key(
    module: &str,
    task: &'static dyn DynTask,
    spec: &ErasedSpec,
    explicit_id: Option<&str>,
) -> ResourceKey {
    ResourceKey::new(
        module,
        task.kind(),
        explicit_id
            .map(str::to_owned)
            .unwrap_or_else(|| task.key(spec)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A trivial kind used to exercise the erasure layer.
    struct Touch;

    #[derive(Serialize, Deserialize, schemars::JsonSchema)]
    struct TouchSpec {
        path: String,
    }

    #[async_trait]
    impl Task for Touch {
        type Spec = TouchSpec;
        const KIND: &'static str = "test.touch";
        const LOCKS: &'static [&'static str] = &["fs"];
        fn key(spec: &TouchSpec) -> String {
            spec.path.clone()
        }
        async fn plan(&self, _cx: &Cx, spec: &TouchSpec) -> crate::Result<Planned> {
            Ok(Planned::change(crate::plan::Diff::Create {
                summary: format!("touch {}", spec.path),
                preview: None,
            }))
        }
        async fn apply(
            &self,
            _cx: &Cx,
            spec: &TouchSpec,
            _planned: &Planned,
        ) -> crate::Result<Applied> {
            Ok(Applied::changed(format!("touched {}", spec.path)))
        }
    }
    crate::register_task!(Touch);

    /// A kind that locks the file it edits.
    struct Edit;

    #[async_trait]
    impl Task for Edit {
        type Spec = TouchSpec;
        const KIND: &'static str = "test.edit";
        const LOCKS: &'static [&'static str] = &["edit"];
        fn key(spec: &TouchSpec) -> String {
            spec.path.clone()
        }
        fn locks(spec: &TouchSpec) -> Vec<String> {
            vec!["edit".into(), format!("file:{}", spec.path)]
        }
        async fn plan(&self, _cx: &Cx, _spec: &TouchSpec) -> crate::Result<Planned> {
            Ok(Planned::NoOp)
        }
        async fn apply(&self, _: &Cx, _: &TouchSpec, _: &Planned) -> crate::Result<Applied> {
            Ok(Applied::unchanged("nothing"))
        }
    }
    crate::register_task!(Edit);

    #[test]
    fn locks_may_depend_on_the_spec() {
        let spec = serde_json::json!({"path": "/etc/hosts"});
        let edit = lookup("test.edit").unwrap();
        assert_eq!(
            edit.locks_for(&edit.parse(spec.clone()).unwrap()),
            vec!["edit", "file:/etc/hosts"]
        );
        let touch = lookup("test.touch").unwrap();
        assert_eq!(touch.locks_for(&touch.parse(spec).unwrap()), vec!["fs"]);
    }

    #[test]
    fn adopted_paths_are_recognised_in_both_shapes() {
        assert_eq!(
            Artefact::Adopted {
                path: "/etc/x".into()
            }
            .adopted_path(),
            Some(PathBuf::from("/etc/x"))
        );
        let legacy = Artefact::Other {
            description: format!("{ADOPTED_OTHER_PREFIX}/etc/y"),
        };
        assert_eq!(legacy.adopted_path(), Some(PathBuf::from("/etc/y")));
        assert_eq!(legacy.identity().as_deref(), Some("path:/etc/y"));
        assert_eq!(
            Artefact::Other {
                description: "x".into()
            }
            .adopted_path(),
            None
        );
        let json = serde_json::to_value(Artefact::Adopted { path: "/a".into() }).unwrap();
        assert_eq!(json, serde_json::json!({"type": "adopted", "path": "/a"}));
    }

    #[test]
    fn line_artefacts_expose_their_line_text() {
        let a = Artefact::Line {
            path: "/etc/ssh/sshd_config".into(),
            marker: r#"{"Replaced":{"line":"PasswordAuthentication no","original":"x"}}"#.into(),
        };
        assert_eq!(a.line_text().as_deref(), Some("PasswordAuthentication no"));
        assert_eq!(
            spec_identities(
                &serde_json::json!({"path": "/etc/ssh/sshd_config", "line": "PasswordAuthentication no", "regex": "^P"})
            ),
            vec![
                "path:/etc/ssh/sshd_config",
                "line-text:/etc/ssh/sshd_config:PasswordAuthentication no"
            ]
        );
    }

    #[test]
    fn registry_finds_registered_kinds_and_rejects_unknown_ones() {
        let task = lookup("test.touch").expect("registered via register_task!");
        assert_eq!(task.locks(), &["fs"]);
        assert_eq!(task.removal_default(), RemovalPolicy::Cleanup);
        let err = lookup("nope.kind").unwrap_err();
        assert!(err.description().contains("test.touch"));
    }

    #[test]
    fn parse_and_key_go_through_the_typed_spec() {
        let task = lookup("test.touch").unwrap();
        let spec = task.parse(serde_json::json!({"path": "/tmp/x"})).unwrap();
        assert_eq!(task.key(&spec), "/tmp/x");
        assert_eq!(
            resource_key("m", task, &spec, None).to_string(),
            "m/test.touch[/tmp/x]"
        );
        assert_eq!(resource_key("m", task, &spec, Some("custom")).key, "custom");
        let err = task.parse(serde_json::json!({"nope": 1})).unwrap_err();
        assert!(err.is(crate::error::Kind::User));
        assert!(err.description().contains("test.touch"));
    }

    #[test]
    fn schema_is_generated_from_the_spec_type() {
        let schema = lookup("test.touch").unwrap().schema();
        let json = serde_json::to_value(schema).unwrap();
        assert!(json["properties"]["path"].is_object());
    }

    #[tokio::test]
    async fn dir_source_reads_relative_paths_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("etc/sub")).unwrap();
        std::fs::write(dir.path().join("etc/sub/a.conf"), "a").unwrap();
        let src = DirSource::new(dir.path());
        assert_eq!(
            src.read(Path::new("etc/sub/a.conf"))
                .await
                .unwrap()
                .unwrap(),
            b"a"
        );
        assert!(src.read(Path::new("etc/missing")).await.unwrap().is_none());
        assert!(src.read(Path::new("../escape")).await.is_err());
        assert!(src.read(Path::new("/abs")).await.is_err());
        assert_eq!(
            src.list(Path::new("etc")).await.unwrap(),
            vec![PathBuf::from("sub/a.conf")]
        );
        assert!(src.list(Path::new("nothing")).await.unwrap().is_empty());
    }
}
