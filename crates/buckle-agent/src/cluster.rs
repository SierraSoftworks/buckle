//! The agent's second pipeline: cluster targets it executes for (design:
//! cluster workloads, D6 and D7).
//!
//! * The server picks this host as a cluster's executor and sends a targeted
//!   Assign ([`Assignment`]) ahead of every plan, apply, rollback and health
//!   request for it, so nothing about the cluster is kept between them.
//! * The cluster's [`Driver`] ([`Clusters::of`]) compiles the revision's
//!   selected workloads into [`buckle_nomad`] or [`buckle_kube`] primitives,
//!   plans them into an ordinary [`Plan`] (one module per workload), applies
//!   them concurrently as `needs` allow and runs their implicit health checks.
//!   A workload that cannot be planned is indeterminate (its objects are never
//!   orphans); a cluster that does not answer fails the plan. Ownership lives
//!   in the cluster (stamps and the index variable); objects of workloads that
//!   went away are planned as removals.
//! * Credentials come from Buckle-issued identities ([`crate::identity`]),
//!   the host's own credential (`local`: `NOMAD_TOKEN` or a kubeconfig;
//!   `workload`: the task's token or the pod's ServiceAccount) or a
//!   `secret://` secret.

mod kubernetes;
pub(crate) mod node;
mod nomad;

pub use nomad::{DEFAULT_NOMAD_ADDR, nomad_address};

use crate::driver::{Checks, Cx, Driver, Planned};
use crate::identity::{Credential, Credentials, IdentityRequest, Login, Purpose};
use crate::transport::Transport;
use async_trait::async_trait;
use buckle_core::engine::{
    ApplyEvent, ApplyOutcome, LoadedWorkload, ModuleOutcome, ModuleStatus, RemovalOutcome,
    Revision, StepOutcome, StepState,
};
use buckle_core::error::ErrorReport;
use buckle_core::health::{HealthReport, HealthResult, HealthStatus};
use buckle_core::model::{
    Bounds, ClusterIdentity, ClusterKind, DriftPolicy, RemovalPolicy, ResourceEntry, ResourceKind,
    WorkloadRemoval,
};
use buckle_core::plan::{
    Indeterminate, ModulePlan, Plan, Removal, ResourceKey, RevisionId, Step, TaskRef,
};
use buckle_core::secrets::sinks::ApiSink;
use buckle_core::secrets::{InstallKey, Rendered, SecretStore};
use buckle_core::selectors::{HostContext, HostIdentity};
use buckle_core::task::{Applied, NodeReply};
use buckle_core::template::Templater;
use buckle_nomad::Nomad;
use chrono::Utc;
use futures::stream::{FuturesUnordered, StreamExt};
use indexmap::IndexMap;
use kubernetes::KubernetesDriver;
use node::NodeTask;
use nomad::NomadDriver;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// A cluster target as its latest targeted Assign described it.
#[derive(Clone)]
pub struct TargetSpec {
    pub kind: ClusterKind,
    /// The cluster's API; `None`: the executor's local default.
    pub api: Option<String>,
    pub identity: ClusterIdentity,
    /// Effective labels, for `target.labels.*`.
    pub labels: IndexMap<String, String>,
    /// Keys plan fingerprints (the same for every executor of the target).
    pub fingerprints: Arc<InstallKey>,
    /// The part of the cluster the target may touch: a scoped target's
    /// namespaces, or the ones a cluster has handed to its scoped targets.
    pub bounds: Bounds,
    /// The workloads an operator suspended here: nothing is planned for
    /// them or removed of theirs, and their checks report paused.
    pub paused: BTreeSet<String>,
}

impl TargetSpec {
    /// `workloads` without the suspended ones, and those as a plan holds
    /// them.
    fn hold_paused<'a>(
        &self,
        workloads: Vec<&'a LoadedWorkload>,
    ) -> (Vec<&'a LoadedWorkload>, Vec<buckle_core::plan::Held>) {
        let (held, kept): (Vec<_>, Vec<_>) = workloads
            .into_iter()
            .partition(|w| self.paused.contains(&w.config.name));
        let held = held
            .into_iter()
            .map(|w| buckle_core::plan::Held {
                module: w.config.name.clone(),
                reason: PAUSED.to_owned(),
            })
            .collect();
        (kept, held)
    }
}

/// What a workload held because it is suspended says in the plan.
const PAUSED: &str = "it is paused";

impl std::fmt::Debug for TargetSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TargetSpec")
            .field("kind", &self.kind)
            .field("api", &self.api)
            .field("identity", &self.identity)
            .field("labels", &self.labels)
            .field("bounds", &self.bounds)
            .field("paused", &self.paused)
            .finish_non_exhaustive()
    }
}

/// What a client for a cluster target is built from: an [`Assignment`], or
/// (for a node operation, which no revision is assigned for) the target as
/// the server described it.
#[derive(Clone, Copy)]
pub(crate) struct Access<'a> {
    pub target: &'a str,
    pub spec: &'a TargetSpec,
    /// The revision whose fleet declares the target; `None`: the stable one.
    pub revision: Option<&'a RevisionId>,
    /// The secrets a `secret://` identity is read from.
    pub secrets: Option<&'a SecretStore>,
}

/// One revision of one cluster target, ready to plan, apply or check.
#[derive(Debug, Clone)]
pub struct Assignment {
    pub target: String,
    pub spec: Arc<TargetSpec>,
    pub revision: Arc<Revision>,
    /// The secrets the target's selected workloads (and identity) reference.
    pub secrets: Arc<SecretStore>,
}

impl Assignment {
    /// How often to look for drift: every `own`, or sooner if a unit asks.
    pub fn drift_every(&self, own: Duration) -> Duration {
        let context = self.context();
        let units = buckle_core::engine::selected_workloads(&self.revision, &context);
        DriftPolicy::soonest(own, units.iter().map(|w| w.config.drift.as_ref()))
    }

    fn access(&self) -> Access<'_> {
        Access {
            target: &self.target,
            spec: &self.spec,
            revision: Some(&self.revision.id),
            secrets: Some(&self.secrets),
        }
    }

    /// The cluster's selector context: `target.id`, `target.driver`,
    /// `target.labels.*`, its groups, and the assigned secrets.
    pub fn context(&self) -> HostContext {
        buckle_core::engine::cluster_context(
            &self.revision,
            HostIdentity {
                id: self.target.clone(),
                labels: buckle_core::selectors::typed_labels(&self.spec.labels),
            },
            self.spec.kind,
        )
        .with_secrets(self.secrets.clone())
    }

    /// The selected workloads, in `needs` order (a workload after the
    /// selected workloads it needs; otherwise as the revision lists them).
    pub fn workloads(&self, ctx: &HostContext) -> Vec<&LoadedWorkload> {
        order(buckle_core::engine::selected_workloads(&self.revision, ctx))
    }
}

/// Builds the API client for a cluster target. Tests substitute an
/// in-memory Nomad.
pub trait Connect: Send + Sync + 'static {
    fn nomad(&self, target: &str, spec: &TargetSpec) -> buckle_core::Result<Nomad>;

    /// A Kubernetes client carrying the host's own credential where the
    /// identity uses one (`local`, `workload`), else only the address and CA.
    fn kubernetes(
        &self,
        _target: &str,
        spec: &TargetSpec,
    ) -> buckle_core::Result<buckle_kube::Kube> {
        buckle_kube::Kube::connect(kubernetes::endpoint(spec)?)
    }
}

/// Connects over the network (or a Unix socket) to the cluster's `api`.
#[derive(Debug, Default)]
pub struct Network;

impl Connect for Network {
    fn nomad(&self, _target: &str, spec: &TargetSpec) -> buckle_core::Result<Nomad> {
        Nomad::connect(&nomad_address(spec), None)
    }
}

/// One revision on a cluster target: all its workloads, or one of them. A
/// plan for one also removes what that workload owns beyond it, all of it
/// when the revision no longer selects the workload; other workloads'
/// objects are left alone.
#[derive(Debug, Clone)]
pub struct Job {
    pub assignment: Assignment,
    pub unit: Option<String>,
}

impl Job {
    /// Whether `checks` of this job take in `workload`'s.
    fn concerns(&self, workload: &String, checks: &Checks<'_>) -> bool {
        self.unit.as_ref().is_none_or(|unit| unit == workload)
            && checks.units.is_none_or(|units| units.contains(workload))
    }
}

/// What a lane needs of a cluster beyond the work every driver does.
#[async_trait]
pub(crate) trait ClusterDriver: Driver<Job = Job, Planned = ClusterPlan> {
    /// How the cluster that `access` reaches stands, or why it does not
    /// answer. What its credential may not read is left open.
    async fn standing(&self, access: Access<'_>) -> buckle_core::Result<Standing>;

    /// Tells `events` whenever something in the cluster changes, until
    /// `cancel`. What it misses, the lane's timers read.
    async fn watch(
        &self,
        a: &Assignment,
        events: mpsc::Sender<WatchEvent>,
        cancel: CancellationToken,
    );

    /// Carries out `task` on a node of the cluster `access` reaches.
    async fn node(&self, access: Access<'_>, task: NodeTask<'_>) -> buckle_core::Result<NodeReply>;
}

/// What a cluster that answers says of itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Standing {
    /// Why it cannot take work yet; `None` when it can.
    pub waiting: Option<String>,
    /// What it runs on, by name; `None` when that could not be read.
    pub machines: Option<Vec<Machine>>,
    /// Why that could not be read.
    pub unread: Option<String>,
}

impl Standing {
    /// By the nodes that the cluster lists, if it did.
    fn of(nodes: buckle_core::Result<Vec<(String, bool)>>) -> Self {
        let machine = |(name, available)| Machine { name, available };
        match nodes {
            Ok(nodes) => Self {
                machines: Some(nodes.into_iter().map(machine).collect()),
                ..Default::default()
            },
            Err(err) => Self {
                unread: Some(format!("cannot list its nodes: {}", err.description())),
                ..Default::default()
            },
        }
    }
}

/// A machine of a cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Machine {
    pub name: String,
    /// Whether the cluster can place work on it now.
    pub available: bool,
}

/// What a cluster's watch tells its lane.
#[derive(Debug)]
pub(crate) enum WatchEvent {
    /// The cluster changed (an index moved, an object event arrived).
    Changed,
    /// The cluster did not answer (or refused the credential).
    Unreachable(String),
    /// It answers again.
    Reachable,
}

/// How long a watch waits before it retries a cluster that did not answer.
const RETRY: Duration = Duration::from_secs(15);

/// The drivers of the clusters this agent may speak for.
pub(crate) struct Clusters {
    nomad: Arc<dyn ClusterDriver>,
    kubernetes: Arc<dyn ClusterDriver>,
}

impl Clusters {
    pub(crate) fn new(transport: Arc<dyn Transport>, connect: Arc<dyn Connect>) -> Self {
        let clusters = Arc::new(Connections {
            credentials: Credentials::new(transport, reqwest::Client::new()),
            connect,
        });
        Self {
            nomad: Arc::new(NomadDriver {
                clusters: clusters.clone(),
            }),
            kubernetes: Arc::new(KubernetesDriver { clusters }),
        }
    }

    pub(crate) fn of(&self, kind: ClusterKind) -> &Arc<dyn ClusterDriver> {
        match kind {
            ClusterKind::Nomad => &self.nomad,
            ClusterKind::Kubernetes => &self.kubernetes,
        }
    }

    /// Carries out `task` on a node of the cluster `access` reaches.
    pub(crate) async fn node(
        &self,
        access: Access<'_>,
        task: NodeTask<'_>,
    ) -> buckle_core::Result<NodeReply> {
        node::check(&access)?;
        self.of(access.spec.kind).node(access, task).await
    }
}

/// How clusters are reached: a client per call, and the credentials they
/// carry, kept until they near expiry.
struct Connections {
    credentials: Credentials,
    connect: Arc<dyn Connect>,
}

/// How many workloads of one target apply at once. A job's step lasts
/// until its deployment finishes, so the cap bounds open deployments (and
/// their polling), not CPU.
const PARALLEL_WORKLOADS: usize = 8;

/// One workload's part of a plan.
struct Unit {
    name: String,
    plan: Box<dyn PlannedUnit>,
    /// The workloads that must apply first: the selected ones it `needs`
    /// (planned or not) and earlier ones creating a namespace, node pool or
    /// resource, which it may land in.
    after: BTreeSet<String>,
}

/// A cluster plan: what the server sees ([`ClusterPlan::plan`]) and what
/// the apply sends.
pub struct ClusterPlan {
    pub plan: Plan,
    units: Vec<Unit>,
    removals: Vec<Box<dyn PlannedRemoval>>,
}

/// A workload's plan on its scheduler, with what its apply uses.
#[async_trait]
trait PlannedUnit: Send + Sync {
    fn steps(&self) -> Vec<StepView>;
    /// Why the plan cannot be applied as it is.
    fn blocked(&self) -> Option<String>;
    /// Applies step `i`, reporting how far it is (a rollout's healthy
    /// allocations or replicas) through `progress`.
    async fn apply(&self, i: usize, progress: Progress) -> buckle_core::Result<Applied>;
}

/// An object of a workload that went away.
#[async_trait]
trait PlannedRemoval: Send + Sync {
    async fn remove(&self) -> buckle_core::Result<Applied>;
}

/// Tells how far a step is.
type Progress = Arc<dyn Fn(&str) + Send + Sync>;

/// What the plan shows of one step: its resource key, kind and whether it
/// changes anything.
struct StepView {
    key: String,
    kind: &'static str,
    change: bool,
}

impl Planned for ClusterPlan {
    fn plan(&self) -> &Plan {
        &self.plan
    }

    fn into_plan(self) -> Plan {
        self.plan
    }
}

impl std::fmt::Debug for ClusterPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClusterPlan")
            .field("plan", &self.plan.digest)
            .finish_non_exhaustive()
    }
}

/// Applies one workload's steps in order, stopping at the first failure.
async fn apply_unit(
    planned: &ClusterPlan,
    unit: &Unit,
    events: &mpsc::Sender<ApplyEvent>,
) -> (ModuleOutcome, Option<buckle_core::Error>) {
    let emit = |e: ApplyEvent| async move {
        let _ = events.send(e).await;
    };
    let module = unit.name.clone();
    let core = planned.plan.modules.iter().find(|m| m.module == module);
    let mut steps: Vec<StepOutcome> = core
        .map(|m| {
            m.steps
                .iter()
                .map(|s| {
                    let state = if s.planned.is_change() {
                        StepState::Pending
                    } else {
                        StepState::Unchanged
                    };
                    StepOutcome::planned(s, state)
                })
                .collect()
        })
        .unwrap_or_default();
    emit(ApplyEvent::ModuleStarted {
        module: module.clone(),
    })
    .await;
    let module_started = Utc::now();
    let module_clock = tokio::time::Instant::now();
    let mut module_changes = 0;
    let mut module_error: Option<buckle_core::Error> = None;

    if let Some(reason) = unit.plan.blocked() {
        module_error = Some(buckle_core::error::user(
            reason,
            &["Resolve the conflict and plan again."],
        ));
    }
    for (i, step) in unit.plan.steps().into_iter().enumerate() {
        if module_error.is_some() || !step.change {
            continue;
        }
        let resource = resource_key(&module, step.kind, &step.key);
        let id = buckle_core::engine::step_id(&resource);
        let kind = step.kind.to_owned();
        emit(ApplyEvent::StepStarted {
            module: module.clone(),
            task_id: step.key.clone(),
            id: id.clone(),
            kind: kind.clone(),
        })
        .await;
        let step_started = Utc::now();
        let clock = tokio::time::Instant::now();
        // A step's progress (a deployment's healthy allocations) goes out
        // as it happens; one the channel has no room for is dropped, as the
        // next replaces it anyway.
        let progress: buckle_nomad::primitives::Progress = {
            let (events, module, task_id, id, kind) = (
                events.clone(),
                module.clone(),
                step.key.clone(),
                id.clone(),
                kind.clone(),
            );
            std::sync::Arc::new(move |message: &str| {
                let _ = events.try_send(ApplyEvent::StepProgress {
                    module: module.clone(),
                    task_id: task_id.clone(),
                    id: id.clone(),
                    kind: kind.clone(),
                    message: message.to_owned(),
                });
            })
        };
        let applied = unit.plan.apply(i, progress).await;
        let outcome = steps.get_mut(i);
        match applied {
            Ok(applied) => {
                if applied.changed {
                    module_changes += 1;
                }
                emit(ApplyEvent::StepFinished {
                    module: module.clone(),
                    task_id: step.key.clone(),
                    id,
                    kind,
                    changed: applied.changed,
                    summary: applied.summary.clone(),
                })
                .await;
                if let Some(o) = outcome {
                    o.state = if applied.changed {
                        StepState::Changed
                    } else {
                        StepState::Unchanged
                    };
                    o.result = Some(applied.summary);
                    o.started_at = Some(step_started);
                    o.finished_at = Some(Utc::now());
                    o.duration_ms = Some(clock.elapsed().as_millis() as u64);
                }
            }
            Err(e) => {
                let report = ErrorReport::of(&e);
                emit(ApplyEvent::StepFailed {
                    module: module.clone(),
                    task_id: step.key.clone(),
                    id,
                    kind,
                    error: report.one_line(),
                    error_detail: Some(report.clone()),
                })
                .await;
                if let Some(o) = outcome {
                    o.state = StepState::Failed;
                    o.started_at = Some(step_started);
                    o.finished_at = Some(Utc::now());
                    o.duration_ms = Some(clock.elapsed().as_millis() as u64);
                    o.error_detail = Some(report);
                }
                module_error = Some(e);
            }
        }
    }
    let status = match &module_error {
        Some(_) => {
            for o in steps.iter_mut().filter(|o| o.state == StepState::Pending) {
                o.state = StepState::NotRun;
            }
            ModuleStatus::Failed
        }
        None if module_changes > 0 => ModuleStatus::Applied,
        None => ModuleStatus::Unchanged,
    };
    emit(ApplyEvent::ModuleFinished {
        module: module.clone(),
        status,
    })
    .await;
    let mut result = ModuleOutcome {
        changes: module_changes,
        duration_ms: module_clock.elapsed().as_millis() as u64,
        steps,
        started_at: Some(module_started),
        finished_at: Some(Utc::now()),
        ..ModuleOutcome::new(&module, status)
    };
    if let Some(e) = &module_error {
        result = result.with_error(ErrorReport::of(e));
    }
    (result, module_error)
}

/// The workloads in `needs` order: each after the selected workloads it
/// needs, otherwise in the revision's order. Edges out of the cluster are the
/// rollout's to order; a cycle (rejected by validation) keeps the
/// revision's order for the rest.
fn order(selected: Vec<&LoadedWorkload>) -> Vec<&LoadedWorkload> {
    let names: BTreeSet<&str> = selected.iter().map(|w| w.config.name.as_str()).collect();
    let mut done: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::new();
    let mut rest = selected;
    while !rest.is_empty() {
        let before = rest.len();
        let mut later = Vec::new();
        for w in rest {
            // What is on other targets is the rollout's to order.
            let ready = w
                .config
                .needs
                .iter()
                .filter_map(|n| n.on(w.config.kind.into()))
                .all(|dep| !names.contains(dep) || done.contains(dep));
            if ready {
                done.insert(w.config.name.clone());
                out.push(w);
            } else {
                later.push(w);
            }
        }
        if later.len() == before {
            out.extend(later);
            break;
        }
        rest = later;
    }
    out
}

/// A templater over `w`'s templates and the workload's context with its
/// vars rendered.
fn workload_templating(
    revision: &Revision,
    w: &LoadedWorkload,
    ctx: &HostContext,
) -> buckle_core::Result<(Templater, HostContext, buckle_core::selectors::Vars)> {
    let cfg = &w.config;
    let ctx = ctx.in_unit(cfg.scope());
    let mut templater = Templater::new();
    for (path, source) in &w.templates {
        templater.add_template(path.to_string_lossy().into_owned(), source.clone())?;
    }
    let raw = buckle_core::engine::layer_vars_over(
        revision,
        &cfg.vars,
        &buckle_core::selectors::Vars::new(),
        &ctx,
    )?;
    let vars = buckle_core::engine::render_vars(raw, &cfg.name, &templater, &ctx)?;
    let ctx = ctx.with_vars(vars.clone());
    Ok((templater, ctx, vars))
}

/// A `config` entry's items as the executor writes them, on either scheduler:
/// the inline `items`, then each of `files` read through `read` (which
/// renders `.j2` files), rendered plain, so that a secret value is refused
/// rather than stored in clear.
pub(crate) async fn config_items<F>(
    workload: &str,
    entry: &ResourceEntry,
    read: impl Fn(String) -> F,
    templater: &Templater,
    ctx: &HostContext,
) -> buckle_core::Result<IndexMap<String, String>>
where
    F: std::future::Future<Output = buckle_core::Result<String>>,
{
    let name = entry.name.clone().unwrap_or_default();
    let item_ctx = ctx.in_task("config", &name, &[]);
    let mut out = IndexMap::new();
    for (key, value) in &entry.items {
        let rendered = templater.render_plain(value, &item_ctx).map_err(|e| {
            buckle_core::error::wrap_user(
                e,
                format!(
                    "The item {key} of config {name} (workload {workload}) could not be rendered."
                ),
                &["A config is stored in clear; put secret values in a `secret` entry."],
            )
        })?;
        out.insert(key.clone(), rendered);
    }
    for (key, file) in &entry.files {
        out.insert(key.clone(), read(file.clone()).await?);
    }
    Ok(out)
}

/// The plan's resource key of a cluster object: `paste/nomad.job[default/paste]`.
fn resource_key(module: &str, kind: &str, key: &str) -> ResourceKey {
    ResourceKey::new(module, kind, key)
}

impl ClusterPlan {
    /// The plan with the suspended workloads it leaves alone.
    fn holding(mut self, held: Vec<buckle_core::plan::Held>) -> Self {
        self.plan = self.plan.with_held(held);
        self
    }

    /// Applies the workloads as their `needs` allow, several at once
    /// ([`PARALLEL_WORKLOADS`]); after the first failure nothing more starts
    /// (running ones finish). Then the removals.
    async fn apply(&self, events: &mpsc::Sender<ApplyEvent>) -> ApplyOutcome {
        let started = tokio::time::Instant::now();
        let started_at = Utc::now();
        let emit = |e: ApplyEvent| {
            let events = events.clone();
            async move {
                let _ = events.send(e).await;
            }
        };
        let mut outcomes: Vec<Option<ModuleOutcome>> = vec![None; self.units.len()];
        let mut failure: Option<(String, buckle_core::Error)> = None;
        let mut changes = 0;
        let mut applied: BTreeSet<&str> = BTreeSet::new();
        let mut running = FuturesUnordered::new();
        let mut waiting: Vec<usize> = (0..self.units.len()).collect();

        loop {
            if failure.is_none() {
                waiting.retain(|&i| {
                    let unit = &self.units[i];
                    let ready = running.len() < PARALLEL_WORKLOADS
                        && unit.after.iter().all(|d| applied.contains(d.as_str()));
                    if ready {
                        running.push(async move { (i, apply_unit(self, unit, events).await) });
                    }
                    !ready
                });
            }
            let Some((i, (outcome, error))) = running.next().await else {
                break;
            };
            changes += outcome.changes;
            match error {
                Some(e) => {
                    failure.get_or_insert((outcome.module.clone(), e));
                }
                None => {
                    applied.insert(self.units[i].name.as_str());
                }
            }
            outcomes[i] = Some(outcome);
        }
        // Not started: after a failure, or needing a workload that failed or
        // could not be planned.
        let mut results: Vec<ModuleOutcome> = outcomes
            .into_iter()
            .zip(&self.units)
            .map(|(o, u)| {
                o.unwrap_or_else(|| ModuleOutcome::new(&u.name, ModuleStatus::NotStarted))
            })
            .collect();

        // Workloads that could not be planned were not applied.
        for i in &self.plan.indeterminate {
            results.push(
                ModuleOutcome::new(&i.module, ModuleStatus::Indeterminate).with_error(
                    i.error_detail.clone().unwrap_or_else(|| {
                        ErrorReport::of(&buckle_core::error::user(i.reason.clone(), &[]))
                    }),
                ),
            );
        }

        let mut removals_run = Vec::new();
        let mut removal_error: Option<buckle_core::Error> = None;
        for (step, planned_removal) in self.removals.iter().zip(&self.plan.removals) {
            let resource = planned_removal.resource.to_string();
            let mut outcome = RemovalOutcome {
                resource: resource.clone(),
                kind: planned_removal.resource.kind.clone(),
                summary: planned_removal.summary.clone(),
                state: StepState::NotRun,
                caution: planned_removal.caution,
                error_detail: None,
            };
            if failure.is_none() && removal_error.is_none() {
                match step.remove().await {
                    Ok(applied) => {
                        outcome.state = if applied.changed {
                            StepState::Changed
                        } else {
                            StepState::Unchanged
                        };
                        outcome.summary = applied.summary.clone();
                        emit(ApplyEvent::RemovalRun {
                            resource,
                            summary: applied.summary,
                        })
                        .await;
                    }
                    Err(e) => {
                        outcome.state = StepState::Failed;
                        outcome.error_detail = Some(ErrorReport::of(&e));
                        removal_error = Some(e);
                    }
                }
            }
            removals_run.push(outcome);
        }

        let error = failure.as_ref().map(|(_, e)| e).or(removal_error.as_ref());
        let not_started: Vec<String> = results
            .iter()
            .filter(|r| r.status == ModuleStatus::NotStarted)
            .map(|r| r.module.clone())
            .collect();
        let succeeded = error.is_none() && self.plan.indeterminate.is_empty();
        ApplyOutcome {
            plan_digest: self.plan.digest.clone(),
            succeeded,
            changes,
            removals: removals_run
                .iter()
                .filter(|r| r.state == StepState::Changed)
                .count(),
            duration_ms: started.elapsed().as_millis() as u64,
            module_results: results,
            failed_module: failure.as_ref().map(|(m, _)| m.clone()),
            rolled_back_modules: Vec::new(),
            not_started,
            health: None,
            error: error.map(buckle_core::Error::description).or_else(|| {
                (!self.plan.indeterminate.is_empty()).then(|| {
                    self.plan
                        .indeterminate
                        .iter()
                        .map(|i| format!("{}: {}", i.module, i.reason))
                        .collect::<Vec<_>>()
                        .join("; ")
                })
            }),
            error_detail: error.map(ErrorReport::of),
            removals_run,
            started_at: Some(started_at),
            finished_at: Some(Utc::now()),
            reboot: None,
            cut: false,
        }
    }
}

/// The plan of a cluster target, from its parts.
fn finish(
    a: &Assignment,
    modules: Vec<ModulePlan>,
    removals: Vec<Removal>,
    indeterminate: Vec<Indeterminate>,
    warnings: Vec<String>,
    units: Vec<Unit>,
    steps: Vec<Box<dyn PlannedRemoval>>,
) -> ClusterPlan {
    let mut plan = Plan::new(
        a.revision.id.clone(),
        &a.target,
        modules,
        removals,
        Vec::new(),
    )
    .with_indeterminate(indeterminate);
    plan.warnings = warnings;
    ClusterPlan {
        plan,
        units,
        removals: steps,
    }
}

/// `workloads` narrowed to the placement `scope` names, when it names one.
pub(crate) fn scoped<'a>(
    workloads: Vec<&'a LoadedWorkload>,
    scope: Option<&str>,
) -> Vec<&'a LoadedWorkload> {
    match scope {
        None => workloads,
        Some(s) => workloads
            .into_iter()
            .filter(|w| w.config.name == s)
            .collect(),
    }
}

/// A workload's steps (resource key, kind, plan) as a module plan; `facts`
/// are the cluster values its templates emitted ([`Step::facts`]).
fn needs_of(w: &LoadedWorkload) -> Vec<String> {
    let needs = w.config.needs.iter();
    needs
        .map(|n| match n.on(w.config.kind.into()) {
            Some(id) => id.to_owned(),
            None => n.to_string(),
        })
        .collect()
}

fn module_plan(
    name: &str,
    needs: Vec<String>,
    facts: Vec<String>,
    steps: impl Iterator<Item = (String, &'static str, buckle_core::plan::Planned)>,
) -> ModulePlan {
    ModulePlan {
        module: name.to_owned(),
        needs,
        steps: steps
            .map(|(key, kind, planned)| Step {
                task: TaskRef {
                    module: name.to_owned(),
                    id: key.clone(),
                    kind: kind.to_owned(),
                    name: None,
                },
                resource: resource_key(name, kind, &key),
                planned,
                locks: Vec::new(),
                notifies: Vec::new(),
                always_runs: false,
                removal: RemovalPolicy::Cleanup,
                facts: Some(facts.clone()),
                display: None,
            })
            .collect(),
        handlers: Vec::new(),
        provides_facts: Vec::new(),
    }
}

/// Keeps the most recent assignments per target, so a rollback or a health
/// request for an earlier revision still finds its secrets.
#[derive(Debug, Default)]
pub struct Assignments {
    by_target: BTreeMap<String, Vec<Assignment>>,
}

impl Assignments {
    /// How many revisions are kept per target.
    pub const KEEP: usize = 4;

    pub fn insert(&mut self, a: Assignment) {
        let list = self.by_target.entry(a.target.clone()).or_default();
        list.retain(|b| b.revision.id != a.revision.id);
        list.push(a);
        if list.len() > Self::KEEP {
            list.remove(0);
        }
    }

    /// The assignment most recently made for `target`, whose secrets a
    /// node operation's `secret://` credential is read from.
    pub fn latest(&self, target: &str) -> Option<&Assignment> {
        self.by_target.get(target)?.last()
    }

    pub fn get(&self, target: &str, revision: &RevisionId) -> Option<&Assignment> {
        self.by_target
            .get(target)?
            .iter()
            .find(|a| &a.revision.id == revision)
    }

    /// The revisions held for any target, so the host's pruning keeps them.
    pub fn revisions(&self) -> impl Iterator<Item = &RevisionId> {
        self.by_target.values().flatten().map(|a| &a.revision.id)
    }
}

#[cfg(test)]
mod tests;
