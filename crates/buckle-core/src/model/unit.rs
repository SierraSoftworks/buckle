//! `DRIVER/ID/unit.yaml`: one unit of desired state. Buckle's own keys are
//! the same whatever the driver; what the driver needs is under `spec`.
//!
//! A unit is read into the model its driver works with: [`ModuleConfig`] for
//! `host`, [`WorkloadConfig`] for `nomad` and `kubernetes`, [`StackConfig`]
//! for `terraform`.

use super::{
    ActionDecl, ApprovalPolicy, ClusterKind, Disrupts, FailureBudget, HealthDecl, Items,
    ModuleConfig, ModuleFacts, Outside, Parallelism, RemovalConfig, RemovalPolicy, ResourceEntry,
    StackApproval, StackConfig, StackIdentity, StackRemoval, StackTimeouts, StackWatch, TaskDecl,
    WorkloadConfig, WorkloadRemoval, WorkloadTimeouts,
};
use crate::Filter;
use crate::selectors::UnitScope;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// What knows one kind of system, and its units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Driver {
    Host,
    Nomad,
    Kubernetes,
    Terraform,
    /// Brought by a plugin that is not part of Buckle.
    Outside(Outside),
}
by_name!(Driver);

impl Driver {
    /// Those built into Buckle.
    pub const ALL: [Driver; 4] = [
        Driver::Host,
        Driver::Nomad,
        Driver::Kubernetes,
        Driver::Terraform,
    ];

    /// The name as written in a path and under `driver:`.
    pub fn as_str(self) -> &'static str {
        match self {
            Driver::Host => "host",
            Driver::Nomad => "nomad",
            Driver::Kubernetes => "kubernetes",
            Driver::Terraform => "terraform",
            Driver::Outside(driver) => driver.as_str(),
        }
    }

    /// The names of those built in, for messages.
    pub fn names() -> String {
        Self::ALL.map(Driver::as_str).join(", ")
    }

    /// What the server does differently for it. What an outside driver says
    /// of itself is not known here.
    pub fn traits(self) -> Traits {
        let none = Traits::default();
        match self {
            Driver::Host => Traits {
                whole_target: true,
                machines: true,
                renders: true,
                ..none
            },
            Driver::Nomad | Driver::Kubernetes => Traits {
                machines: true,
                drains: true,
                ..none
            },
            Driver::Terraform => Traits {
                one_target: true,
                state: true,
                outputs: true,
                exact_approval: true,
                ..none
            },
            Driver::Outside(_) => none,
        }
    }

    /// The kind of cluster, for a driver of targets that are not hosts and
    /// take each unit by itself.
    pub fn cluster(self) -> Option<ClusterKind> {
        match self {
            Driver::Nomad => Some(ClusterKind::Nomad),
            Driver::Kubernetes => Some(ClusterKind::Kubernetes),
            Driver::Outside(driver) => Some(ClusterKind::Outside(driver)),
            Driver::Host | Driver::Terraform => None,
        }
    }
}

/// The differences between drivers that the server acts on. Everything else is
/// a driver's own business.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Traits {
    /// One run covers everything on the target. Otherwise each unit has its
    /// own.
    pub whole_target: bool,
    /// A unit is on one target, which it names.
    pub one_target: bool,
    /// Keeps state with the server, and so locks.
    pub state: bool,
    /// Locks a unit while it applies, without keeping state.
    pub lock: bool,
    /// Its units publish values that others read.
    pub outputs: bool,
    /// Lists the machines that a target runs on.
    pub machines: bool,
    /// Takes a machine out of use, and back, when its host asks.
    pub drains: bool,
    /// Renders the templates of its units.
    pub renders: bool,
    /// An approval holds for the very plan that was shown, and not for
    /// another that means to do the same.
    pub exact_approval: bool,
}

impl Traits {
    /// Whether the server locks a unit before its apply.
    pub fn locks(self) -> bool {
        self.state || self.lock
    }
}

impl From<ClusterKind> for Driver {
    fn from(kind: ClusterKind) -> Self {
        match kind {
            ClusterKind::Nomad => Driver::Nomad,
            ClusterKind::Kubernetes => Driver::Kubernetes,
            ClusterKind::Outside(driver) => Driver::Outside(driver),
        }
    }
}

impl std::fmt::Display for Driver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Driver {
    /// The driver called `name`, for what somebody asks about: see
    /// [`Outside::known`].
    pub fn known(name: &str) -> Option<Self> {
        let built_in = Self::ALL.into_iter().find(|d| d.as_str() == name);
        built_in.or_else(|| Outside::known(name).map(Self::Outside))
    }
}

impl std::str::FromStr for Driver {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match Self::ALL.into_iter().find(|d| d.as_str() == s) {
            Some(driver) => Ok(driver),
            None if s == "k8s" => Err("the driver of Kubernetes is called `kubernetes`".to_owned()),
            None => Outside::named(s).map(Self::Outside),
        }
    }
}

/// `DRIVER/ID`: what names a unit everywhere, its folder first.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct UnitId {
    pub driver: Driver,
    pub id: String,
}

impl UnitId {
    pub fn new(driver: Driver, id: impl Into<String>) -> Self {
        Self {
            driver,
            id: id.into(),
        }
    }

    /// The unit's file, from the repository's root.
    pub fn file(&self) -> String {
        format!("{self}/unit.yaml")
    }
}

impl std::fmt::Display for UnitId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.driver, self.id)
    }
}

impl UnitId {
    /// The unit at `path`, for what somebody asks about: see
    /// [`Driver::known`].
    pub fn known(path: &str) -> Option<Self> {
        let (driver, _) = path.trim().split_once('/')?;
        Driver::known(driver)?;
        path.parse().ok()
    }
}

impl std::str::FromStr for UnitId {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().split_once('/') {
            Some((driver, id)) if !id.is_empty() && !id.contains('/') => {
                Ok(Self::new(driver.parse()?, id))
            }
            _ => Err(format!(
                "'{s}' is not a unit; write its path, as in `host/docker` or `nomad/grafana`"
            )),
        }
    }
}

impl Serialize for UnitId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for UnitId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// Something that must be in place first: a unit by its path, wherever it
/// runs or on one target, or every target of a group.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Need {
    /// `DRIVER/ID`.
    Unit(UnitId),
    /// `DRIVER/ID@TARGET`.
    Placement { unit: UnitId, target: String },
    /// `group:NAME`: every target of the group (`fleet.groups`).
    Group(String),
}

impl Need {
    pub fn unit(driver: Driver, id: impl Into<String>) -> Self {
        Need::Unit(UnitId::new(driver, id))
    }

    /// The unit the edge points at, on any target or on one.
    pub fn path(&self) -> Option<&UnitId> {
        match self {
            Need::Unit(unit) | Need::Placement { unit, .. } => Some(unit),
            Need::Group(_) => None,
        }
    }

    /// The id of the unit, when the edge points at one of `driver` on any
    /// target.
    pub fn on(&self, driver: Driver) -> Option<&str> {
        match self {
            Need::Unit(unit) if unit.driver == driver => Some(&unit.id),
            _ => None,
        }
    }
}

impl std::fmt::Display for Need {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Need::Unit(unit) => unit.fmt(f),
            Need::Placement { unit, target } => write!(f, "{unit}@{target}"),
            Need::Group(name) => write!(f, "group:{name}"),
        }
    }
}

impl std::str::FromStr for Need {
    type Err = String;
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let raw = raw.trim();
        if let Some(name) = raw.strip_prefix("group:") {
            let name = name.trim();
            return if name.is_empty() {
                Err("`group:` names no group".to_owned())
            } else {
                Ok(Need::Group(name.to_owned()))
            };
        }
        for (old, new) in [
            ("module:", "host/"),
            ("workload:", "nomad/"),
            ("stack:", "terraform/"),
        ] {
            if let Some(name) = raw.strip_prefix(old) {
                let name = name.replacen(':', "@", 1);
                let hint = match new {
                    "nomad/" => format!("`nomad/{name}` or `kubernetes/{name}`"),
                    _ => format!("`{new}{name}`"),
                };
                return Err(format!("'{raw}' is how 2.x wrote a need; write {hint}"));
            }
        }
        if !raw.contains('/') {
            return Err(format!(
                "'{raw}' does not say which driver's unit it is; write its path, as in `host/{raw}`"
            ));
        }
        match raw.split_once('@') {
            Some((unit, target)) if !target.trim().is_empty() => Ok(Need::Placement {
                unit: unit.parse()?,
                target: target.trim().to_owned(),
            }),
            Some(_) => Err(format!("'{raw}' names no target after the `@`")),
            None => Ok(Need::Unit(raw.parse()?)),
        }
    }
}

impl Serialize for Need {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Need {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// What happens to what a unit made when the unit leaves the repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UnitRemoval {
    /// It stays; Buckle forgets it.
    Keep,
    /// What runs is stopped or undone; data stays.
    Remove,
    /// The data goes too.
    Purge,
}

/// `drift`: how a unit that no longer matches the repository is put back.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriftPolicy {
    /// Look at least this often. The pass that looks covers the whole target,
    /// so a target that looks more often anyway does for this unit too.
    #[serde(
        default,
        serialize_with = "humantime_serde::serialize",
        deserialize_with = "drift_every",
        skip_serializing_if = "Option::is_none"
    )]
    pub every: Option<Duration>,
    /// Whether a repair waits for an operator.
    #[serde(default = "DriftPolicy::default_approval")]
    pub approval: ApprovalPolicy,
}

/// A pass plans the whole target: one that never rests keeps it from its work.
fn drift_every<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Duration>, D::Error> {
    let every: Option<Duration> = humantime_serde::deserialize(d)?;
    match every {
        Some(every) if every < DriftPolicy::OFTEN => {
            Err(serde::de::Error::custom("`drift.every` is at least `1m`"))
        }
        every => Ok(every),
    }
}

impl DriftPolicy {
    const OFTEN: Duration = Duration::from_secs(60);

    /// How often a target that runs `units` is looked at, where `own` is how
    /// often it is without them.
    pub fn soonest<'a>(
        own: Duration,
        units: impl IntoIterator<Item = Option<&'a DriftPolicy>>,
    ) -> Duration {
        let asked = units
            .into_iter()
            .flatten()
            .filter_map(|policy| policy.every);
        asked.fold(own, Duration::min)
    }

    fn default_approval() -> ApprovalPolicy {
        ApprovalPolicy::Required
    }

    /// The approval a repair of a unit takes, whose `drift` is `policy`.
    pub fn approval_of(policy: Option<&Self>) -> ApprovalPolicy {
        policy.map_or_else(Self::default_approval, |p| p.approval)
    }
}

/// `unit.yaml`, with the `spec` of the driver `S` belongs to.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, bound = "S: Deserialize<'de> + Default")]
struct Unit<S> {
    /// One line on what the unit is, shown with it.
    #[serde(default)]
    description: String,
    /// Scalars, read as `unit.labels.*` in selectors and templates.
    #[serde(default)]
    labels: IndexMap<String, serde_yaml::Value>,
    /// Which of the driver's targets it applies to. Absent: all of them.
    #[serde(default)]
    when: Option<Filter>,
    /// What must be in place first.
    #[serde(default)]
    needs: Vec<Need>,
    /// Variables of its templates; the fleet's `vars` override them.
    #[serde(default)]
    vars: IndexMap<String, serde_yaml::Value>,
    /// When a plan waits for an operator; the stricter of this and the
    /// phase's holds.
    #[serde(default)]
    approval: Option<ApprovalPolicy>,
    /// How many of its placements a rollout changes at once, across phases.
    #[serde(default)]
    parallel: Option<Parallelism>,
    /// Failed placements a rollout tolerates before it starts no more.
    #[serde(default)]
    max_failures: Option<FailureBudget>,
    /// How long a rollout watches a placement it changed.
    #[serde(default, with = "humantime_serde")]
    bake: Option<Duration>,
    #[serde(default)]
    drift: Option<DriftPolicy>,
    /// Checks beside the driver's own.
    #[serde(default)]
    health: Vec<HealthDecl>,
    /// What happens to what it made when it leaves the repository.
    #[serde(default)]
    removal: Option<UnitRemoval>,
    #[serde(default)]
    spec: S,
}

impl<S> Unit<S> {
    /// The same unit with another `spec`.
    fn with<T>(self, spec: T) -> Unit<T> {
        Unit {
            description: self.description,
            labels: self.labels,
            when: self.when,
            needs: self.needs,
            vars: self.vars,
            approval: self.approval,
            parallel: self.parallel,
            max_failures: self.max_failures,
            bake: self.bake,
            drift: self.drift,
            health: self.health,
            removal: self.removal,
            spec,
        }
    }
}

/// `spec` of a unit whose driver is not built in: read by its plugin alone.
#[derive(Debug, Deserialize)]
#[serde(transparent)]
struct Spec(serde_yaml::Value);

impl Default for Spec {
    fn default() -> Self {
        Self(serde_yaml::Value::Mapping(Default::default()))
    }
}

/// `spec` of a `host` unit.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostSpec {
    #[serde(default)]
    tasks: Vec<TaskDecl>,
    /// Tasks run once, at the end of the unit, when notified.
    #[serde(default)]
    handlers: IndexMap<String, TaskDecl>,
    /// Tasks an operator runs on demand, the likeliest first.
    #[serde(default)]
    actions: IndexMap<String, ActionDecl>,
    /// What a change to the unit disrupts beyond itself.
    #[serde(default)]
    disrupts: Option<Disrupts>,
    #[serde(default)]
    facts: ModuleFacts,
}

/// `spec` of a `nomad` or `kubernetes` unit.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClusterUnitSpec {
    /// The objects it consists of, in the order they apply.
    #[serde(default)]
    resources: Vec<ResourceEntry>,
    /// Files every job gets as string variables, by variable name.
    #[serde(default)]
    files: Items,
    /// The namespace its objects live in; created if missing.
    #[serde(default)]
    namespace: Option<String>,
    #[serde(default)]
    timeouts: WorkloadTimeouts,
    /// Resources whose change restarts the jobs.
    #[serde(default)]
    restart_on: Vec<String>,
    /// Actions beside Restart, Stop and Roll back.
    #[serde(default)]
    actions: IndexMap<String, ActionDecl>,
}

/// `spec` of a `terraform` unit.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TerraformSpec {
    /// Environment of the OpenTofu process, over the target's.
    #[serde(default)]
    env: IndexMap<String, String>,
    /// The token the server signs for each run.
    #[serde(default)]
    identity: Option<StackIdentity>,
    #[serde(default)]
    timeouts: StackTimeouts,
}

/// What becomes of a key that 2.x wrote in a unit's own file (`module.yaml`,
/// say) and a `unit.yaml` does not take where it stands.
pub(crate) fn moved_key(key: &str) -> Option<&'static str> {
    Some(match key {
        "name" => "remove it, since the folder names the unit",
        "tags" => {
            "write each as a label, `tags: [edge]` as `labels: { edge: true }`, read as `unit.labels.edge`"
        }
        "runner" => "remove it; the unit runs on the `terraform` target its `when` selects",
        "watch" => "`watch: { drift: … }` is now `drift: { every: … }`",
        "tasks" | "handlers" | "actions" | "facts" | "disrupts" | "resources" | "namespace"
        | "files" | "timeouts" | "restart_on" | "env" | "identity" => "goes under `spec`",
        "job" | "volumes" | "variables" | "policies" | "namespaces" | "node_pools"
        | "manifests" | "secrets" => "list these under `spec.resources`, in the order they apply",
        _ => return None,
    })
}

fn parse<S: for<'de> Deserialize<'de> + Default>(
    unit: &UnitId,
    yaml: &str,
) -> crate::Result<Unit<S>> {
    let read: Result<serde_yaml::Value, _> = serde_yaml::from_str(yaml);
    if let Some(twice) = read.as_ref().err().and_then(repeated) {
        return Err(refuse(unit, &twice));
    }
    let empty = read.as_ref().is_ok_and(|v| v.is_null());
    let read = read.unwrap_or_default();
    if let Some(policy) = read.get("removal").and_then(|r| r.get("policy")) {
        let new = match policy.as_str() {
            Some("leave") => "keep",
            _ => "remove",
        };
        return Err(refuse(
            unit,
            &format!("`removal: {{ policy: … }}` is now `removal: {new}`"),
        ));
    }
    if read
        .get("spec")
        .is_some_and(|s| !s.is_mapping() && !s.is_null())
    {
        return Err(refuse(
            unit,
            "`spec` holds the driver's own keys, as in `spec: { tasks: […] }`",
        ));
    }
    serde_yaml::from_str(if empty { "{}" } else { yaml }).map_err(|e| {
        let text = brief(&e.to_string());
        let moved = text.split_once("unknown field `").and_then(|(_, rest)| {
            let key = rest.split('`').next()?;
            Some(format!("`{key}`: {}", moved_key(key)?))
        });
        match moved {
            Some(moved) => refuse(unit, &format!("{text}; {moved}")),
            None => refuse(unit, &text),
        }
    })
}

/// Says so when `error` is about a key that is written twice, of which YAML
/// readers would take the last without a word.
pub(crate) fn repeated(error: &serde_yaml::Error) -> Option<String> {
    let text = error.to_string();
    text.contains("duplicate entry with key")
        .then(|| text.replace("duplicate entry with key", "writes twice the key"))
}

/// `text` without the advice an error inside it (a selector's) brings along.
pub(crate) fn brief(text: &str) -> String {
    let Some((why, advice)) = text.split_once(" (User error)\n") else {
        return text.to_owned();
    };
    let place = advice.rfind(" at line ").map_or("", |i| &advice[i..]);
    format!("{}{place}", why.trim_end_matches('.'))
}

fn refuse(unit: &UnitId, why: &str) -> crate::Error {
    crate::error::user(
        format!("{} is not valid: {why}.", unit.file()),
        &["Fix the file and run `buckle validate` again."],
    )
}

impl ModuleConfig {
    /// Reads `host/ID/unit.yaml`.
    pub fn parse(id: &str, yaml: &str) -> crate::Result<Self> {
        let path = UnitId::new(Driver::Host, id);
        let unit: Unit<HostSpec> = parse(&path, yaml)?;
        let policy = match unit.removal {
            None => None,
            Some(UnitRemoval::Remove) => Some(RemovalPolicy::Cleanup),
            Some(UnitRemoval::Keep) => Some(RemovalPolicy::Leave),
            Some(UnitRemoval::Purge) => {
                return Err(refuse(
                    &path,
                    "`removal: purge` is for units that hold data of their own; a host unit takes `remove` or `keep`",
                ));
            }
        };
        let mut config = ModuleConfig {
            name: id.to_owned(),
            description: unit.description,
            labels: unit.labels,
            when: unit.when,
            needs: unit.needs,
            vars: unit.vars,
            approval: unit.approval,
            parallel: unit.parallel,
            max_failures: unit.max_failures,
            bake: unit.bake,
            drift: unit.drift,
            health: unit.health,
            removal: RemovalConfig { policy },
            tasks: unit.spec.tasks,
            handlers: unit.spec.handlers,
            actions: unit.spec.actions,
            disrupts: unit.spec.disrupts,
            facts: unit.spec.facts,
        };
        let tasks = config.tasks.iter_mut().chain(config.handlers.values_mut());
        let actions = config.actions.values_mut().map(|a| &mut a.task);
        for notify in tasks.chain(actions).flat_map(|t| &mut t.notify) {
            *notify = handler(notify).map_err(|why| refuse(&path, &why))?;
        }
        Ok(config)
    }

    pub fn path(&self) -> UnitId {
        UnitId::new(Driver::Host, &self.name)
    }
}

/// A `notify` entry as the host driver keeps it: `restart`, or
/// `docker:restart` for the handler written `host/docker:restart`.
fn handler(raw: &str) -> Result<String, String> {
    match raw.split_once(':') {
        None => Ok(raw.to_owned()),
        Some((unit, name)) => match unit.strip_prefix("host/") {
            Some(id) => Ok(format!("{id}:{name}")),
            None if unit.contains('/') => Err(format!(
                "`notify` names '{raw}', and only host units have handlers"
            )),
            None => Err(format!(
                "`notify` names the handler '{raw}' of another unit; write that unit's path, as in `host/{unit}:{name}`"
            )),
        },
    }
}

impl WorkloadConfig {
    /// Reads the `unit.yaml` of a unit that is not `host` or `terraform`.
    pub fn parse(kind: ClusterKind, id: &str, yaml: &str) -> crate::Result<Self> {
        let path = UnitId::new(kind.into(), id);
        if let ClusterKind::Outside(_) = kind {
            let mut unit: Unit<Spec> = parse(&path, yaml)?;
            if unit.removal == Some(UnitRemoval::Purge) {
                return Err(refuse(
                    &path,
                    "`removal: purge` is for the nomad, kubernetes and terraform drivers; what a plugin removes is up to the plugin, so a unit of its driver takes `remove` or `keep`",
                ));
            }
            if !unit.health.is_empty() {
                return Err(refuse(
                    &path,
                    "`health` is for the drivers that come with Buckle; a unit of a plugin's driver is as healthy as the plugin says",
                ));
            }
            let spec = std::mem::take(&mut unit.spec);
            let ours = unit.with(ClusterUnitSpec::default());
            return Ok(WorkloadConfig {
                spec: Some(crate::engine::yaml_to_json(&spec.0)),
                ..Self::of(kind, id, ours)
            });
        }
        let unit: Unit<ClusterUnitSpec> = parse(&path, yaml)?;
        if let Some(entry) = unit
            .spec
            .resources
            .iter()
            .find(|r| r.kind.scheduler().is_some_and(|k| k != kind))
        {
            return Err(refuse(
                &path,
                &format!(
                    "`spec.resources` lists the {}, which the {kind} driver does not apply",
                    entry.describe()
                ),
            ));
        }
        Ok(Self::of(kind, id, unit))
    }

    fn of(kind: ClusterKind, id: &str, unit: Unit<ClusterUnitSpec>) -> Self {
        WorkloadConfig {
            kind,
            name: id.to_owned(),
            description: unit.description,
            labels: unit.labels,
            when: unit.when,
            needs: unit.needs,
            vars: unit.vars,
            approval: unit.approval,
            parallel: unit.parallel,
            max_failures: unit.max_failures,
            bake: unit.bake,
            drift: unit.drift,
            health: unit.health,
            removal: match unit.removal {
                None | Some(UnitRemoval::Remove) => WorkloadRemoval::Stop,
                Some(UnitRemoval::Purge) => WorkloadRemoval::Purge,
                Some(UnitRemoval::Keep) => WorkloadRemoval::Keep,
            },
            files: unit.spec.files,
            resources: unit.spec.resources,
            namespace: unit.spec.namespace,
            timeouts: unit.spec.timeouts,
            restart_on: unit.spec.restart_on,
            actions: unit.spec.actions,
            spec: None,
        }
    }

    pub fn path(&self) -> UnitId {
        UnitId::new(self.kind.into(), &self.name)
    }
}

impl StackConfig {
    /// Reads `terraform/ID/unit.yaml`.
    pub fn parse(id: &str, yaml: &str) -> crate::Result<Self> {
        let path = UnitId::new(Driver::Terraform, id);
        let unit: Unit<TerraformSpec> = parse(&path, yaml)?;
        if unit.parallel.is_some() || unit.max_failures.is_some() {
            return Err(refuse(
                &path,
                "`parallel` and `max_failures` are for units that run on several targets, and a terraform unit runs on one",
            ));
        }
        Ok(StackConfig {
            name: id.to_owned(),
            description: unit.description,
            labels: unit.labels,
            when: unit.when,
            // Chosen among the fleet's targets once those are known.
            runner: String::new(),
            needs: unit.needs,
            vars: unit.vars,
            approval: match unit.approval {
                None | Some(ApprovalPolicy::IfDestructive) => StackApproval::IfDestructive,
                Some(ApprovalPolicy::Required) => StackApproval::Required,
                Some(ApprovalPolicy::Auto) => {
                    return Err(refuse(
                        &path,
                        "`approval: auto` is not for terraform units, since Terraform cannot undo a delete; use `if_destructive` or `required`",
                    ));
                }
            },
            bake: unit.bake,
            watch: StackWatch {
                drift: unit
                    .drift
                    .and_then(|d| d.every)
                    .unwrap_or(StackWatch::default().drift),
            },
            drift: unit.drift,
            health: unit.health,
            removal: match unit.removal {
                None | Some(UnitRemoval::Keep) => StackRemoval::Keep,
                Some(UnitRemoval::Purge) => StackRemoval::Destroy,
                Some(UnitRemoval::Remove) => {
                    return Err(refuse(
                        &path,
                        "`removal: remove` would leave it unclear what becomes of the resources; use `keep`, or `purge` to destroy them",
                    ));
                }
            },
            env: unit.spec.env,
            identity: unit.spec.identity,
            timeouts: unit.spec.timeouts,
        })
    }

    pub fn path(&self) -> UnitId {
        UnitId::new(Driver::Terraform, &self.name)
    }
}

macro_rules! scope {
    ($($config:ty),+) => {$(
        impl $config {
            /// The unit as `unit.*` reads it.
            pub fn scope(&self) -> UnitScope {
                UnitScope {
                    path: self.path(),
                    labels: selector_labels(&self.labels),
                }
            }
        }
    )+};
}
scope!(ModuleConfig, WorkloadConfig, StackConfig);

/// A unit's or target's labels as selector values (`unit.labels.*`).
pub fn selector_labels(labels: &IndexMap<String, serde_yaml::Value>) -> crate::selectors::Labels {
    labels
        .iter()
        .filter_map(|(k, v)| Some((k.clone(), serde_json::to_value(v).ok()?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case("nomad/grafana", Need::unit(Driver::Nomad, "grafana"))]
    #[case("host/docker", Need::unit(Driver::Host, "docker"))]
    #[case("docker/web", Need::unit("docker".parse().unwrap(), "web"))]
    #[case("group: k3s-servers", Need::Group("k3s-servers".into()))]
    #[case(
        "nomad/vault@home",
        Need::Placement { unit: UnitId::new(Driver::Nomad, "vault"), target: "home".into() }
    )]
    fn needs_name_units_by_path(#[case] raw: &str, #[case] expected: Need) {
        let need: Need = raw.parse().unwrap();
        assert_eq!(need, expected);
        assert_eq!(need.to_string().parse(), Ok(expected));
    }

    #[rstest]
    #[case::bare("docker", "host/docker")]
    #[case::module("module:docker", "host/docker")]
    #[case::workload("workload:vault:home", "nomad/vault@home")]
    #[case::stack("stack:dns", "terraform/dns")]
    #[case::driver("Docker/web", "cannot name a driver")]
    #[case::deep("nomad/a/b", "not a unit")]
    #[case::no_target("nomad/a@", "no target")]
    #[case::no_group("group:", "no group")]
    fn other_needs_are_refused_with_what_to_write(#[case] raw: &str, #[case] hint: &str) {
        let why = raw.parse::<Need>().unwrap_err();
        assert!(why.contains(hint), "{why}");
    }

    /// Buckle's own keys mean the same in a unit of any driver.
    #[test]
    fn every_driver_takes_buckles_keys() {
        let yaml = "description: d\nlabels: { tier: infra }\nwhen: 'true'\nneeds: [host/a]\nvars: { v: 1 }\napproval: required\nbake: 1m\ndrift: { every: 6h, approval: auto }\nhealth: [{ http: { url: 'http://x' } }]\nremoval: keep\n";
        let host = ModuleConfig::parse("u", yaml).unwrap();
        let nomad = WorkloadConfig::parse(ClusterKind::Nomad, "u", yaml).unwrap();
        let terraform = StackConfig::parse("u", yaml).unwrap();
        assert_eq!(host.path().to_string(), "host/u");
        assert_eq!(nomad.path().to_string(), "nomad/u");
        assert_eq!(terraform.path().to_string(), "terraform/u");
        for (labels, needs, drift) in [
            (host.labels, host.needs, host.drift),
            (nomad.labels, nomad.needs, nomad.drift),
            (terraform.labels, terraform.needs, terraform.drift),
        ] {
            assert_eq!(labels["tier"], "infra");
            assert_eq!(needs, [Need::unit(Driver::Host, "a")]);
            assert_eq!(drift.unwrap().approval, ApprovalPolicy::Auto);
        }
        assert_eq!(host.removal.policy, Some(RemovalPolicy::Leave));
        assert_eq!(nomad.removal, WorkloadRemoval::Keep);
        assert_eq!(terraform.removal, StackRemoval::Keep);
    }

    /// No plugin is told to purge, so none may be asked to.
    #[rstest]
    #[case("remove", Some(WorkloadRemoval::Stop))]
    #[case("keep", Some(WorkloadRemoval::Keep))]
    #[case("purge", None)]
    fn a_plugins_unit_is_removed_or_kept(
        #[case] removal: &str,
        #[case] expected: Option<WorkloadRemoval>,
    ) {
        let kind = ClusterKind::Outside(Outside::named("docker").unwrap());
        let unit = WorkloadConfig::parse(kind, "web", &format!("removal: {removal}\n"));
        assert_eq!(unit.ok().map(|unit| unit.removal), expected);
    }

    #[test]
    fn a_handler_of_another_unit_is_named_by_path() {
        let unit = |notify: &str| {
            let yaml = format!(
                "spec:\n  tasks:\n    - command.run: {{ run: [x] }}\n      notify: ['{notify}']\n"
            );
            ModuleConfig::parse("u", &yaml).map(|m| m.tasks[0].notify.clone())
        };
        assert_eq!(unit("restart").unwrap(), ["restart"]);
        assert_eq!(unit("host/docker:restart").unwrap(), ["docker:restart"]);
        let err = unit("docker:restart").unwrap_err();
        assert!(err.message().contains("host/docker:restart"), "{err}");
    }
}
