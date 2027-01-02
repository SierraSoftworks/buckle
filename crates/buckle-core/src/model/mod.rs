//! The configuration model: `buckle.yaml` (the fleet) and the `unit.yaml` of
//! each driver's units: [`ModuleConfig`] for `host`, [`WorkloadConfig`] for
//! `nomad` and `kubernetes`, [`StackConfig`] for `terraform`.
//!
//! Everything here is plain data with serde derives. Selectors are
//! [`filt_rs::Filter`]s; string fields that may contain `{{ }}` are kept as raw
//! strings and rendered by the engine with the host's context.

/// Written and read as its name.
macro_rules! by_name {
    ($ty:ty) => {
        impl serde::Serialize for $ty {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str())
            }
        }
        impl<'de> serde::Deserialize<'de> for $ty {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                String::deserialize(d)?
                    .parse()
                    .map_err(serde::de::Error::custom)
            }
        }
    };
}

mod action_decl;
mod cluster;
mod outside;
mod schedule;
mod stack;
mod target;
mod task_decl;
mod unit;
mod workload;

pub use action_decl::{ActionDecl, RESUME_ACTION, SUSPEND_ACTION, reserved_action};
pub use cluster::{
    Bounds, ClusterDecl, ClusterIdentity, ClusterKind, ClusterPool, ClusterScope, ClusterWatch,
    DrainPolicy, NodeMaintenance, PoolChoice, yaml_scalar_text,
};
pub use outside::Outside;
pub use schedule::{Parsed as ParsedSchedule, ScheduleApproval, ScheduleDecl};
pub use stack::{
    RunnerDecl, StackApproval, StackConfig, StackIdentity, StackRemoval, StackTimeouts, StackWatch,
    StateSection,
};
pub use target::{IssuerDecl, keys_problem};
pub use task_decl::{RetryPolicy, TaskDecl};
pub(crate) use unit::brief;
pub(crate) use unit::moved_key;
pub use unit::{DriftPolicy, Driver, Need, Traits, UnitId, UnitRemoval, selector_labels};
pub use workload::{
    DispatchSpec, IMPLICIT_ACTIONS, ImplicitAction, Items, PolicyAttach, ResourceEntry,
    ResourceKind, WORKLOAD_ACTION_KINDS, WorkloadConfig, WorkloadRemoval, WorkloadTimeouts,
};

use crate::Filter;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;

/// `buckle.yaml` at the root of a configuration repository.
#[derive(Debug, Clone)]
pub struct FleetConfig {
    /// Configuration schema version. v3 is the only supported value.
    pub version: u32,
    pub fleet: FleetSection,
    /// Variable overlays applied in order; later entries win. An omitted list is
    /// the empty set.
    pub vars: Vec<VarsOverlay>,
    /// Secret references by name. Values are resolved by a provider, never stored here.
    pub secrets: IndexMap<String, SecretDecl>,
    pub rollout: RolloutPolicy,
}

/// `buckle.yaml` as written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFleetConfig {
    version: u32,
    #[serde(default)]
    fleet: RawFleetSection,
    #[serde(default)]
    vars: Vec<VarsOverlay>,
    #[serde(default)]
    secrets: IndexMap<String, SecretDecl>,
    #[serde(default)]
    rollout: RolloutPolicy,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct RawFleetSection {
    groups: IndexMap<String, Filter>,
    targets: IndexMap<String, target::TargetDecl>,
    issuers: IndexMap<String, IssuerDecl>,
    state: Option<StateSection>,
    labels: LabelsSection,
    identities: IndexMap<String, IdentityDecl>,
}

/// The version of the configuration layout this Buckle reads.
pub const CONFIG_VERSION: u32 = 3;

impl FleetConfig {
    pub fn parse(yaml: &str) -> crate::Result<Self> {
        let invalid = |why: &str| {
            crate::error::user(
                format!("buckle.yaml is not valid: {why}."),
                &["Fix the file and run `buckle validate` again."],
            )
        };
        let read: Result<serde_yaml::Value, _> = serde_yaml::from_str(yaml);
        if let Some(twice) = read.as_ref().err().and_then(unit::repeated) {
            return Err(invalid(&twice));
        }
        let raw: RawFleetConfig = serde_yaml::from_str(yaml).map_err(|e| {
            let text = unit::brief(&e.to_string());
            let key = text
                .split_once("unknown field `")
                .and_then(|(_, rest)| rest.split('`').next());
            let driver = |key: &str| {
                let targets = read.as_ref().ok()?.get("fleet")?.get("targets")?;
                let mut holding = targets
                    .as_mapping()?
                    .values()
                    .filter(|t| t.get(key).is_some());
                match (holding.next(), holding.next()) {
                    (Some(target), None) => target.get("driver")?.as_str(),
                    _ => None,
                }
            };
            let moved = |k: &str| target::moved_target_key(k, driver(k));
            match key.and_then(|k| Some((k, moved(k)?))) {
                Some((key, now)) => invalid(&format!("{text}; `{key}` {now}")),
                None => invalid(&text),
            }
        })?;
        if raw.version != CONFIG_VERSION {
            return Err(crate::error::user(
                format!(
                    "This configuration declares version {}, but this Buckle only understands version {CONFIG_VERSION}.",
                    raw.version
                ),
                &[
                    "Move the repository to the new layout and set `version: 3` in buckle.yaml: see https://buckle.sierrasoftworks.com/operations/upgrading.html#from-2-x-to-3-0.",
                ],
            ));
        }
        let targets = target::sort(raw.fleet.targets)?;
        Ok(FleetConfig {
            version: raw.version,
            fleet: FleetSection {
                groups: raw.fleet.groups,
                clusters: targets.clusters,
                runners: targets.runners,
                issuers: raw.fleet.issuers,
                state: raw.fleet.state,
                labels: raw.fleet.labels,
                identities: raw.fleet.identities,
            },
            vars: raw.vars,
            secrets: raw.secrets,
            rollout: raw.rollout,
        })
    }

    /// The label keys only the server may set (`fleet.labels.reserved`).
    pub fn reserved_labels(&self) -> &[String] {
        &self.fleet.labels.reserved
    }

    /// The part of its cluster the declared target `name` may touch: its
    /// own `scope` when it is a scoped target, and the namespaces of the
    /// targets scoped to it when it is their cluster.
    pub fn bounds(&self, name: &str) -> Bounds {
        let clusters = &self.fleet.clusters;
        let Some(decl) = clusters.get(name) else {
            return Bounds::default();
        };
        Bounds {
            namespaces: decl.scope.namespaces.clone(),
            excluded: clusters
                .values()
                .filter(|c| c.cluster.as_deref() == Some(name))
                .flat_map(|c| c.scope.namespaces.iter().cloned())
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct FleetSection {
    /// Derived groups: name → selector over `target.*` and `unit.*`.
    pub groups: IndexMap<String, Filter>,
    /// The targets of the `nomad` and `kubernetes` drivers, by name.
    pub clusters: IndexMap<String, ClusterDecl>,
    /// The targets of the `terraform` driver, by name.
    pub runners: IndexMap<String, RunnerDecl>,
    /// Whose tokens may say who a plugin is, by name (`plugin.issuer`).
    pub issuers: IndexMap<String, IssuerDecl>,
    /// Declared once a unit keeps state.
    pub state: Option<StateSection>,
    pub labels: LabelsSection,
    /// Identities hosts may ask the server for beyond cluster credentials,
    /// by name: a token for another system (a secrets store, say) to verify.
    pub identities: IndexMap<String, IdentityDecl>,
}

/// `fleet.labels`: how host labels are governed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabelsSection {
    /// Label keys only the server sets. An agent's own value for one is
    /// ignored, so selectors that decide trust may read it.
    #[serde(default)]
    pub reserved: Vec<String>,
}

impl LabelsSection {
    pub fn is_empty(&self) -> bool {
        self.reserved.is_empty()
    }
}

/// One entry of `fleet.identities`: a token audience and who may ask for it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentityDecl {
    /// The token's `aud`. Defaults to the entry's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience: Option<String>,
    /// Who may be issued one: a trust selector over `plugin.*`.
    pub allow: Filter,
}

impl IdentityDecl {
    /// The `aud` of tokens issued for the entry called `name`.
    pub fn audience<'a>(&'a self, name: &'a str) -> &'a str {
        self.audience.as_deref().unwrap_or(name)
    }
}

/// One entry in the `vars` list.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VarsOverlay {
    /// Applies to every host when absent.
    #[serde(default)]
    pub when: Option<Filter>,
    /// A YAML file of values, relative to the repository root.
    #[serde(default)]
    pub file: Option<PathBuf>,
    /// Inline values.
    #[serde(default)]
    pub values: IndexMap<String, serde_yaml::Value>,
}

/// One entry of `secrets`: where the value comes from, and optionally who may
/// ever receive it. Written as the reference's one-key map with `allow`
/// beside it: `{ env: NAME, allow: 'plugin.labels.zone == "home"' }`.
#[derive(Debug, Clone)]
pub struct SecretDecl {
    pub source: SecretRef,
    /// A cap on who receives the secret, whatever units reference it: a
    /// trust selector over `plugin.*`, checked against the plugin that
    /// would.
    pub allow: Option<Filter>,
}

impl From<SecretRef> for SecretDecl {
    fn from(source: SecretRef) -> Self {
        Self {
            source,
            allow: None,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSecretDecl {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exec: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    allow: Option<Filter>,
}

impl Serialize for SecretDecl {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        let mut raw = RawSecretDecl {
            env: None,
            file: None,
            exec: None,
            allow: self.allow.clone(),
        };
        match &self.source {
            SecretRef::Env { env } => raw.env = Some(env.clone()),
            SecretRef::File { file } => raw.file = Some(file.clone()),
            SecretRef::Exec { exec } => raw.exec = Some(exec.clone()),
        }
        raw.serialize(s)
    }
}

impl<'de> Deserialize<'de> for SecretDecl {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let raw = RawSecretDecl::deserialize(d)?;
        let source = match (raw.env, raw.file, raw.exec) {
            (Some(env), None, None) => SecretRef::Env { env },
            (None, Some(file), None) => SecretRef::File { file },
            (None, None, Some(exec)) => SecretRef::Exec { exec },
            _ => {
                return Err(serde::de::Error::custom(
                    "a secret names exactly one of `env`, `file` or `exec`",
                ));
            }
        };
        Ok(Self {
            source,
            allow: raw.allow,
        })
    }
}

/// Where a secret's value comes from. Written as a one-key map in YAML:
/// `{ env: NAME }`, `{ file: /path }` or `{ exec: [prog, args…] }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum SecretRef {
    /// An environment variable of the resolving process.
    Env { env: String },
    /// A file whose contents are the value (one trailing newline trimmed).
    File { file: PathBuf },
    /// A command whose stdout is the value. Allowed only where server config lists the program.
    Exec { exec: Vec<String> },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RolloutPolicy {
    #[serde(default)]
    pub trigger: RolloutTrigger,
    #[serde(default)]
    pub supersede: SupersedePolicy,
    #[serde(default)]
    pub on_failure: FailurePolicy,
    /// Flap tolerance: a required check must fail continuously this long before it counts.
    #[serde(default = "RolloutPolicy::default_settle", with = "humantime_serde")]
    pub settle: Duration,
    #[serde(default)]
    pub health: HealthPolicy,
    #[serde(default)]
    pub local_rollback: LocalRollbackPolicy,
    #[serde(default)]
    pub phases: Vec<PhasePolicy>,
    #[serde(default)]
    pub stragglers: StragglersPolicy,
    /// How `needs` edges that cross phases are treated.
    #[serde(default)]
    pub dependencies: DependenciesPolicy,
}

impl RolloutPolicy {
    fn default_settle() -> Duration {
        Duration::from_secs(120)
    }
}

/// How a rollout treats a target whose `needs` point at a target of a later
/// phase (a workload needing one the next phase rolls out).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DependenciesPolicy {
    #[serde(default)]
    pub across_phases: AcrossPhases,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AcrossPhases {
    /// Validation warns; the dependent waits for what it needs to be
    /// running (applied and healthy, in this rollout or before it) and
    /// otherwise misses its phase and finishes in the stragglers stage.
    #[default]
    Warn,
    /// Validation rejects the revision; a dependent whose need is not yet
    /// running when its step opens fails.
    Refuse,
}

impl Default for RolloutPolicy {
    fn default() -> Self {
        Self {
            trigger: RolloutTrigger::default(),
            supersede: SupersedePolicy::default(),
            on_failure: FailurePolicy::default(),
            settle: Self::default_settle(),
            health: HealthPolicy::default(),
            local_rollback: LocalRollbackPolicy::default(),
            phases: Vec::new(),
            stragglers: StragglersPolicy::default(),
            dependencies: DependenciesPolicy::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RolloutTrigger {
    #[default]
    Auto,
    Manual,
}

/// What happens to a revision that arrives while a rollout is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SupersedePolicy {
    /// Finish the current rollout, then roll out only the newest queued
    /// revision; the queued ones in between are skipped. (`queue` is the
    /// older name.)
    #[default]
    #[serde(alias = "queue")]
    Latest,
    /// Finish the current rollout, then roll out every queued revision in
    /// the order it arrived.
    Sequential,
    /// Abort the current rollout and start the new one at once.
    Replace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FailurePolicy {
    #[default]
    Pause,
    Rollback,
    Continue,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthPolicy {
    /// How long the next phase waits after a phase's last apply of a target
    /// it changed (a phase's own `bake` overrides it). A target bakes on its
    /// own only for the `bake` of the modules or workloads its run changed,
    /// else for one health reading.
    #[serde(default = "HealthPolicy::default_bake", with = "humantime_serde")]
    pub bake: Duration,
    #[serde(default)]
    pub baseline: BaselinePolicy,
}

impl HealthPolicy {
    fn default_bake() -> Duration {
        Duration::from_secs(300)
    }
}

impl Default for HealthPolicy {
    fn default() -> Self {
        Self {
            bake: Self::default_bake(),
            baseline: BaselinePolicy::default(),
        }
    }
}

/// What to do with a host whose pre-apply baseline health is failing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BaselinePolicy {
    /// Wait for an operator to force or skip the host.
    #[default]
    Hold,
    /// Exclude the host from this rollout.
    Skip,
    /// Apply anyway.
    Ignore,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalRollbackPolicy {
    #[serde(default = "LocalRollbackPolicy::default_enabled")]
    pub enabled: bool,
    /// Connected before apply, no session for this long after it → roll back.
    #[serde(
        default = "LocalRollbackPolicy::default_after",
        with = "humantime_serde"
    )]
    pub after: Duration,
    /// Required checks failing past `settle` while disconnected also trigger it.
    #[serde(default = "LocalRollbackPolicy::default_enabled")]
    pub on_health: bool,
}

impl LocalRollbackPolicy {
    fn default_enabled() -> bool {
        true
    }
    fn default_after() -> Duration {
        Duration::from_secs(300)
    }
}

impl Default for LocalRollbackPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            after: Self::default_after(),
            on_health: true,
        }
    }
}

/// Parallelism within a phase: an absolute count or a percentage of the phase's hosts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Parallelism {
    Count(u32),
    Percent(u8),
}

impl Parallelism {
    /// The number of hosts to run at once for a phase of `total` hosts; never zero for a non-empty phase.
    pub fn resolve(self, total: usize) -> usize {
        match self {
            Parallelism::Count(n) => (n as usize).max(1).min(total.max(1)),
            Parallelism::Percent(p) => {
                let n = (total as f64 * p as f64 / 100.0).ceil() as usize;
                n.max(1).min(total.max(1))
            }
        }
    }
}

impl Default for Parallelism {
    fn default() -> Self {
        Parallelism::Count(1)
    }
}

impl Serialize for Parallelism {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Parallelism::Count(n) => s.serialize_u32(*n),
            Parallelism::Percent(p) => s.serialize_str(&format!("{p}%")),
        }
    }
}

impl<'de> Deserialize<'de> for Parallelism {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Count(u32),
            Text(String),
        }
        match Raw::deserialize(d)? {
            Raw::Count(n) => Ok(Parallelism::Count(n)),
            Raw::Text(t) => {
                let t = t.trim();
                if let Some(p) = t.strip_suffix('%') {
                    let p: u8 = p.trim().parse().map_err(|_| {
                        serde::de::Error::custom(format!(
                            "'{t}' is not a valid percentage (expected e.g. 50%)"
                        ))
                    })?;
                    if p == 0 || p > 100 {
                        return Err(serde::de::Error::custom(
                            "a percentage must be between 1% and 100%",
                        ));
                    }
                    Ok(Parallelism::Percent(p))
                } else {
                    t.parse::<u32>().map(Parallelism::Count).map_err(|_| {
                        serde::de::Error::custom(format!(
                            "'{t}' is not a valid parallelism (expected a count or a percentage)"
                        ))
                    })
                }
            }
        }
    }
}

/// How many failures a phase tolerates before pausing.
pub type FailureBudget = Parallelism;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPolicy {
    #[default]
    Auto,
    Required,
    /// Require approval only when the plan contains removals or other destructive steps.
    IfDestructive,
}

impl ApprovalPolicy {
    /// The policy that holds where both apply.
    pub fn stricter(self, other: Self) -> Self {
        match (self, other) {
            (Self::Required, _) | (_, Self::Required) => Self::Required,
            (Self::IfDestructive, _) | (_, Self::IfDestructive) => Self::IfDestructive,
            (Self::Auto, Self::Auto) => Self::Auto,
        }
    }

    /// Whether it approves a plan, which deletes something or not, by itself.
    pub fn approves(self, destructive: bool) -> bool {
        match self {
            Self::Auto => true,
            Self::Required => false,
            Self::IfDestructive => !destructive,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhasePolicy {
    pub name: String,
    /// Hosts matching this selector (and no earlier phase) belong to the phase.
    pub select: Filter,
    #[serde(default)]
    pub parallel: Parallelism,
    #[serde(default)]
    pub approval: ApprovalPolicy,
    /// Overrides `rollout.health.bake` for this phase.
    #[serde(default, with = "humantime_serde")]
    pub bake: Option<Duration>,
    /// Failures tolerated before the phase pauses. Default: zero.
    #[serde(default = "PhasePolicy::default_max_failures")]
    pub max_failures: FailureBudget,
}

impl PhasePolicy {
    fn default_max_failures() -> FailureBudget {
        Parallelism::Count(0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StragglersPolicy {
    #[serde(default = "StragglersPolicy::default_parallel")]
    pub parallel: Parallelism,
    #[serde(default)]
    pub approval: ApprovalPolicy,
}

impl StragglersPolicy {
    fn default_parallel() -> Parallelism {
        Parallelism::Count(1)
    }
}

impl Default for StragglersPolicy {
    fn default() -> Self {
        Self {
            parallel: Self::default_parallel(),
            approval: ApprovalPolicy::Auto,
        }
    }
}

/// `host/ID/unit.yaml`.
#[derive(Debug, Clone, Serialize)]
pub struct ModuleConfig {
    /// The unit's id.
    pub name: String,
    pub description: String,
    pub labels: IndexMap<String, serde_yaml::Value>,
    /// Selects the hosts this module applies to. Absent means every host.
    pub when: Option<Filter>,
    /// What must apply before this one: another host unit, on the same host
    /// (ordering and fact dependency), or what a rollout must have deployed
    /// before a host running this module starts (resolved by the rollout
    /// controller, not here).
    pub needs: Vec<Need>,
    /// Module defaults; fleet vars override.
    pub vars: IndexMap<String, serde_yaml::Value>,
    /// When a plan that changes this module waits for an operator; the
    /// stricter of this and the phase's holds.
    pub approval: Option<ApprovalPolicy>,
    /// How many hosts running this module a rollout changes at once, across
    /// every phase. Absent: only the phase's `parallel` limits them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallel: Option<Parallelism>,
    /// Failed hosts whose failure is this module's that a rollout tolerates
    /// before it starts no further host running the module and holds what
    /// needs them. Absent: none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_failures: Option<FailureBudget>,
    /// How long a rollout watches a host after a run that changed this
    /// module (else one health reading); a run that changed nothing does not
    /// bake.
    #[serde(with = "humantime_serde")]
    pub bake: Option<Duration>,
    pub drift: Option<DriftPolicy>,
    pub health: Vec<HealthDecl>,
    pub removal: RemovalConfig,
    pub tasks: Vec<TaskDecl>,
    /// Handlers are tasks run once at the end of the module when notified.
    pub handlers: IndexMap<String, TaskDecl>,
    /// Named tasks an operator runs on demand (from the UI or the API, or
    /// across many hosts as an action rollout), in the order the UI lists
    /// them: the first is the one on the Actions button's face.
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub actions: IndexMap<String, ActionDecl>,
    /// What a run that changes this module disrupts beyond the module
    /// itself: `node`, the work a cluster schedules on the host (the
    /// scheduler's own agent, its container runtime). A rollout drains the
    /// host's node first where the cluster's `maintenance` says so.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disrupts: Option<Disrupts>,
    pub facts: ModuleFacts,
}

/// What a host unit's changes disrupt (`disrupts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Disrupts {
    /// The work the clusters the host is a node of schedule on it.
    Node,
}

impl ModuleConfig {
    /// The modules this module needs on its own host: its `needs` of other
    /// host units, without those that order its host against other targets.
    pub fn module_needs(&self) -> Vec<String> {
        self.needs
            .iter()
            .filter_map(|n| n.on(Driver::Host).map(str::to_owned))
            .collect()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModuleFacts {
    /// Fact providers to re-run after this module applies; dependents are planned afterwards.
    #[serde(default)]
    pub provides: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemovalConfig {
    /// The module's default for its tasks. Precedence: a task's own `removal`,
    /// then this, then the task kind's default. Absent means "use the kind's
    /// default" (cleanup for every kind except handler-style kinds).
    #[serde(default)]
    pub policy: Option<RemovalPolicy>,
}

/// What happens to a resource when it leaves the desired set.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum RemovalPolicy {
    /// Run the task kind's `remove`.
    #[default]
    Cleanup,
    /// Forget the resource without touching the host.
    Leave,
}

/// A health check declaration. The check kind is the single non-reserved key.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthDecl {
    #[serde(default)]
    pub name: Option<String>,
    /// How often the check repeats inside the bake window.
    #[serde(default = "HealthDecl::default_interval", with = "humantime_serde")]
    pub interval: Duration,
    #[serde(default = "HealthDecl::default_timeout", with = "humantime_serde")]
    pub timeout: Duration,
    /// A failing required check fails the run; an informational one only reports.
    #[serde(default = "HealthDecl::default_required")]
    pub required: bool,
    /// The check kind and its spec, e.g. `http: { url: ... }`.
    #[serde(flatten)]
    pub check: KindSpec,
}

impl HealthDecl {
    fn default_interval() -> Duration {
        Duration::from_secs(30)
    }
    fn default_timeout() -> Duration {
        Duration::from_secs(10)
    }
    fn default_required() -> bool {
        true
    }
    /// The display name: explicit `name`, else the kind.
    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.check.kind)
    }
}

/// A `kind: spec` pair captured from a map that has exactly one non-reserved key.
#[derive(Debug, Clone, PartialEq)]
pub struct KindSpec {
    pub kind: String,
    pub spec: serde_yaml::Value,
}

impl Serialize for KindSpec {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = s.serialize_map(Some(1))?;
        map.serialize_entry(&self.kind, &self.spec)?;
        map.end()
    }
}

impl<'de> Deserialize<'de> for KindSpec {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let map: IndexMap<String, serde_yaml::Value> = IndexMap::deserialize(d)?;
        let mut iter = map.into_iter();
        match (iter.next(), iter.next()) {
            (Some((kind, spec)), None) => Ok(KindSpec { kind, spec }),
            (None, _) => Err(serde::de::Error::custom(
                "expected exactly one kind key (e.g. `http: {...}`), found none",
            )),
            (Some((a, _)), Some((b, _))) => Err(serde::de::Error::custom(format!(
                "expected exactly one kind key, found both '{a}' and '{b}'"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest::rstest]
    #[case::two_targets_of_one_name(
        "fleet:\n  targets:\n    nas: { driver: nomad }\n    nas: { driver: terraform }\n",
        "writes twice the key \"nas\""
    )]
    #[case::a_target_no_id_can_hold(
        "fleet:\n  targets:\n    a/b: { driver: nomad }\n",
        "cannot name a target"
    )]
    #[case::a_list_as_a_label(
        "fleet:\n  targets:\n    a: { driver: terraform, labels: { x: [1] } }\n",
        "the label 'x'"
    )]
    #[case::an_old_key(
        "fleet:\n  clusters: {}\n",
        "`clusters` is now part of `fleet.targets`"
    )]
    #[case::a_cluster_key_beside_the_driver(
        "fleet:\n  targets:\n    a: { driver: nomad, watch: { drift: 5m } }\n",
        "`watch` goes under `spec`"
    )]
    #[case::a_cluster_key_on_a_plugins_target(
        "fleet:\n  targets:\n    a: { driver: sprinkler, watch: { drift: 5m } }\n",
        "a unit's `drift.every`"
    )]
    #[case::a_terraform_key_on_a_plugins_target(
        "fleet:\n  targets:\n    a: { driver: sprinkler, env: { A: b } }\n",
        "`env` is only for `terraform` targets"
    )]
    fn what_is_wrong_with_the_fleet_is_named(#[case] yaml: &str, #[case] says: &str) {
        let err = FleetConfig::parse(&format!("version: 3\n{yaml}")).unwrap_err();
        assert!(err.message().contains(says), "{}", err.message());
    }

    const FLEET: &str = r#"
version: 3
fleet:
  groups:
    nomad: 'target.labels.role == "worker"'
    home-cluster: 'target.labels.cluster == "home"'
  targets:
    home-nomad: { driver: nomad, labels: { cluster: home }, served_by: 'plugin.host == "pi"', hosts: 'target.groups contains "nomad"', spec: { api: 'http://127.0.0.1:4646' } }
vars:
  - file: vars/defaults.yaml
  - when: 'target.groups contains "home"'
    values: { swap_mb: 1024 }
secrets:
  admin_password: { file: /secrets/admin_password }
  rustic_password: { env: RUSTIC_PASSWORD }
rollout:
  phases:
    - { name: canary, select: 'target.labels.canary == true', parallel: 1, approval: required, bake: 15m }
    - { name: rest, select: 'true', parallel: 50%, max_failures: 10% }
  stragglers: { parallel: 2 }
"#;

    #[test]
    fn fleet_config_parses_the_documented_shape() {
        let cfg = FleetConfig::parse(FLEET).expect("fleet config parses");
        assert_eq!(cfg.fleet.groups.len(), 2);
        let cluster = &cfg.fleet.clusters["home-nomad"];
        assert_eq!(cluster.kind, ClusterKind::Nomad);
        assert_eq!(cluster.api.as_deref(), Some("http://127.0.0.1:4646"));
        assert_eq!(cluster.identity, ClusterIdentity::BuckleJwt);
        assert_eq!(cluster.text_labels()["cluster"], "home");
        assert_eq!(cfg.vars.len(), 2);
        assert!(
            cfg.vars[0].when.is_none(),
            "an overlay without `when` applies everywhere"
        );
        assert_eq!(
            cfg.secrets["rustic_password"].source,
            SecretRef::Env {
                env: "RUSTIC_PASSWORD".into()
            }
        );
        assert_eq!(
            cfg.secrets["admin_password"].source,
            SecretRef::File {
                file: "/secrets/admin_password".into()
            }
        );
        assert_eq!(cfg.rollout.phases[0].approval, ApprovalPolicy::Required);
        assert_eq!(cfg.rollout.phases[0].bake, Some(Duration::from_secs(900)));
        assert_eq!(cfg.rollout.phases[1].parallel, Parallelism::Percent(50));
        assert_eq!(cfg.rollout.phases[1].max_failures, Parallelism::Percent(10));
        assert_eq!(cfg.rollout.settle, Duration::from_secs(120));
        assert_eq!(cfg.rollout.stragglers.parallel, Parallelism::Count(2));
    }

    #[rstest]
    #[case("version: 2\n")]
    #[case("version: 4\n")]
    fn fleet_config_rejects_other_versions(#[case] yaml: &str) {
        let err = FleetConfig::parse(yaml).expect_err(yaml);
        assert!(err.is(crate::error::Kind::User));
    }

    #[test]
    fn fleet_config_rejects_unknown_fields() {
        assert!(FleetConfig::parse("version: 3\nbogus: 1\n").is_err());
    }

    #[rstest]
    #[case(Parallelism::Count(1), 10, 1)]
    #[case(Parallelism::Count(0), 10, 1)]
    #[case(Parallelism::Count(50), 10, 10)]
    #[case(Parallelism::Percent(50), 5, 3)]
    #[case(Parallelism::Percent(10), 3, 1)]
    #[case(Parallelism::Percent(100), 7, 7)]
    #[case(Parallelism::Percent(50), 0, 1)]
    fn parallelism_resolves_to_at_least_one(
        #[case] p: Parallelism,
        #[case] total: usize,
        #[case] expected: usize,
    ) {
        assert_eq!(p.resolve(total), expected);
    }

    #[rstest]
    #[case("0%")]
    #[case("150%")]
    #[case("many")]
    fn parallelism_rejects_nonsense(#[case] raw: &str) {
        let yaml = format!("parallel: '{raw}'\nselect: 'true'");
        assert!(serde_yaml::from_str::<PhasePolicy>(&yaml).is_err());
    }

    const MODULE: &str = r#"when: 'target.groups contains "nomad"'
needs: [host/tailscale, host/docker]
vars: { nomad_version: "1.9.3" }
health:
  - name: api
    http: { url: 'http://127.0.0.1:4646/v1/agent/health' }
    interval: 30s
  - systemd: { unit: nomad }
    required: false
removal: remove
spec:
  tasks:
    - apt.package: { name: nomad }
    - file.template:
        src: nomad.hcl.j2
        dest: /etc/nomad.d/nomad.hcl
      notify: [nomad]
      when: 'vars.render_config == true'
    - command.run: { run: ["true"] }
      removal: keep
      id: eligibility
      retry: { limit: 3, delay: 5s }
  handlers:
    nomad: { systemd.restart: { name: nomad } }
  actions:
    restart: { systemd.restart: { name: nomad }, description: Restart the Nomad agent }
    drain: { command.run: { run: [nomad, node, drain, -self, -enable] }, confirm: true }
  facts: { provides: [nomad] }
"#;

    #[test]
    fn module_config_parses_tasks_handlers_and_health() {
        let m = ModuleConfig::parse("m", MODULE).expect("module parses");
        assert_eq!(m.module_needs(), vec!["tailscale", "docker"]);
        assert_eq!(m.tasks.len(), 3);
        assert_eq!(m.tasks[0].kind, "apt.package");
        assert_eq!(m.tasks[1].notify, vec!["nomad"]);
        assert!(m.tasks[1].when.is_some());
        assert_eq!(m.tasks[2].id.as_deref(), Some("eligibility"));
        assert_eq!(m.tasks[2].removal, Some(RemovalPolicy::Leave));
        assert_eq!(m.tasks[2].retry.limit, 3);
        assert_eq!(m.handlers["nomad"].kind, "systemd.restart");
        assert_eq!(
            m.actions.keys().collect::<Vec<_>>(),
            vec!["restart", "drain"],
            "actions keep their declared order"
        );
        assert!(m.actions["drain"].confirm && !m.actions["restart"].confirm);
        assert_eq!(m.health[0].display_name(), "api");
        assert_eq!(m.health[0].check.kind, "http");
        assert_eq!(m.health[1].display_name(), "systemd");
        assert!(!m.health[1].required);
        assert_eq!(m.facts.provides, vec!["nomad"]);
    }

    #[test]
    fn a_module_needs_only_names_modules_on_the_host() {
        let m = ModuleConfig::parse("m", "needs: [host/docker, nomad/postgresql, host/nomad]\n")
            .unwrap();
        assert_eq!(m.module_needs(), vec!["docker", "nomad"]);
        assert_eq!(
            m.needs,
            vec![
                Need::unit(Driver::Host, "docker"),
                Need::unit(Driver::Nomad, "postgresql"),
                Need::unit(Driver::Host, "nomad")
            ]
        );
    }

    #[test]
    fn health_decl_requires_exactly_one_kind() {
        assert!(ModuleConfig::parse("m", "health:\n  - name: a\n").is_err());
        assert!(ModuleConfig::parse("m", "health:\n  - http: {}\n    tcp: {}\n").is_err());
    }
}
