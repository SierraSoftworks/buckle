//! Nomad clusters, through [`buckle_nomad`]: jobs, variables, volumes,
//! policies and the objects they live in.

use super::*;
use crate::driver::{Act, Acted, Checks};
use buckle_core::engine::task_actions::{Instances, TaskAction};
use buckle_nomad::primitives::{
    Attach, EntityKind, EntitySpec, JobSpec, Orphan, PolicySpec, Primitive, VariableSpec,
    VolumeSpec,
};
use buckle_nomad::{Context, Kind, ObjectKey, Workload, WorkloadPlan};

/// The scheduler's local API when a cluster names none and `NOMAD_ADDR` is
/// unset.
pub const DEFAULT_NOMAD_ADDR: &str = "http://127.0.0.1:4646";

/// How long a blocking query waits for a change (under the client's request
/// timeout, with room for Nomad's jitter).
const BLOCKING_WAIT: Duration = Duration::from_secs(50);

/// The Nomad API a target is reached at: its `api`, else `NOMAD_ADDR` (the
/// other way round for a `workload` identity), else
/// the local agent.
pub fn nomad_address(spec: &TargetSpec) -> String {
    let env = std::env::var("NOMAD_ADDR").ok().filter(|a| !a.is_empty());
    let api = spec.api.clone().filter(|a| !a.is_empty());
    // Inside the cluster the scheduler's address (its Task API socket) is
    // the one that takes the workload's token; `api` is how hosts reach it.
    let ordered = if spec.identity == ClusterIdentity::Workload {
        env.or(api)
    } else {
        api.or(env)
    };
    ordered.unwrap_or_else(|| DEFAULT_NOMAD_ADDR.to_owned())
}

pub(crate) struct NomadDriver {
    pub(super) clusters: Arc<Connections>,
}

/// A workload's plan, with the context its apply uses.
struct NomadUnit(Context, WorkloadPlan);

#[async_trait]
impl PlannedUnit for NomadUnit {
    fn steps(&self) -> Vec<StepView> {
        let steps = self.1.steps.iter();
        steps
            .map(|s| StepView {
                key: s.key.key(),
                kind: s.key.kind.task_kind(),
                change: s.is_change(),
            })
            .collect()
    }

    fn blocked(&self) -> Option<String> {
        let (key, reason) = self.1.blocked()?;
        Some(format!("{key} cannot be applied: {reason}"))
    }

    async fn apply(&self, i: usize, progress: Progress) -> buckle_core::Result<Applied> {
        let cx = self.0.clone().with_progress(progress);
        self.1.steps[i].apply(&cx).await
    }
}

struct NomadRemoval(Orphan, buckle_nomad::Removal, Context);

#[async_trait]
impl PlannedRemoval for NomadRemoval {
    async fn remove(&self) -> buckle_core::Result<Applied> {
        self.0.remove(&self.2, self.1).await
    }
}

impl Connections {
    /// A Nomad client for `a`'s cluster carrying a credential for `purpose`.
    pub(super) async fn nomad(
        &self,
        a: &Assignment,
        purpose: Purpose,
        rollout: Option<&str>,
    ) -> buckle_core::Result<Nomad> {
        self.nomad_as(a.access(), purpose, rollout).await
    }

    /// A Nomad client for a cluster carrying a credential for `purpose`.
    pub(super) async fn nomad_as(
        &self,
        a: Access<'_>,
        purpose: Purpose,
        rollout: Option<&str>,
    ) -> buckle_core::Result<Nomad> {
        let nomad = self
            .connect
            .nomad(a.target, a.spec)?
            .home(a.spec.bounds.home());
        match &a.spec.identity {
            ClusterIdentity::BuckleJwt => {
                let request = IdentityRequest {
                    target: a.target.to_owned(),
                    purpose,
                    revision: a.revision.cloned(),
                    rollout: rollout.map(str::to_owned),
                };
                let address = nomad_address(a.spec);
                let login = Login::Nomad {
                    api: url::Url::parse(&address)
                        .or_else(|_| url::Url::parse(DEFAULT_NOMAD_ADDR))
                        .map_err(|e| {
                            buckle_core::error::wrap_system(e, "The Nomad address is invalid.", &[])
                        })?,
                    auth_method: Login::DEFAULT_NOMAD_AUTH_METHOD.to_owned(),
                };
                let anonymous = nomad.clone();
                let target = a.target.to_owned();
                let credential = self
                    .credentials
                    .get_with(&request, &login, |identity| async move {
                        nomad_login(&anonymous, &target, &identity).await
                    })
                    .await?;
                let (_, token) = credential.header();
                Ok(nomad.token(token.into()))
            }
            ClusterIdentity::Local | ClusterIdentity::Workload => {
                Ok(match std::env::var("NOMAD_TOKEN") {
                    Ok(token) if !token.is_empty() => nomad.token(token.into()),
                    // The task API socket (an executor inside the cluster)
                    // authenticates on its own.
                    _ => nomad,
                })
            }
            ClusterIdentity::Secret(name) => match a.secrets.and_then(|s| s.get(name)) {
                Some(secret) => Ok(nomad.token(ApiSink.credential(secret))),
                None => Err(buckle_core::error::user(
                    format!(
                        "The credential secret '{name}' for {} did not reach this executor.",
                        a.target
                    ),
                    &[
                        "Check that buckle.yaml declares it under `secrets` and the server can resolve it.",
                    ],
                )),
            },
        }
    }
}

#[async_trait]
impl Driver for NomadDriver {
    type Job = Job;
    type Planned = ClusterPlan;

    fn name(&self) -> &'static str {
        "nomad"
    }

    /// Plans with a `deploy` credential: Nomad's job plan needs `submit-job`
    /// (it has no plan-only capability), which leaves `read` read-only.
    async fn plan(&self, job: &Job, cx: &Cx) -> buckle_core::Result<ClusterPlan> {
        let Job {
            assignment: a,
            unit,
        } = job;
        let (scope, rollout) = (unit.as_deref(), cx.rollout.as_deref());
        let nomad = self.clusters.nomad(a, Purpose::Deploy, rollout).await?;
        let ctx = a.context();
        let (workloads, held) = a.spec.hold_paused(scoped(a.workloads(&ctx), scope));
        // ACL policies need a management token, which only workloads that
        // list one ask for; the cluster binds `acl` to it.
        let acl = if workloads
            .iter()
            .any(|w| w.config.of_kind(ResourceKind::Policy).next().is_some())
        {
            Some(self.clusters.nomad(a, Purpose::Acl, rollout).await?)
        } else {
            None
        };
        let implicit = implicit_namespaces(&nomad, &workloads).await?;

        let mut units = Vec::new();
        let mut modules = Vec::new();
        let mut warnings = Vec::new();
        let mut indeterminate = Vec::new();
        let mut declared: Vec<ObjectKey> = implicit.present.clone();
        // A suspended workload keeps what it owns, selected or not.
        let mut undecided: BTreeSet<String> = a.spec.paused.clone();
        let mut earlier: Vec<ObjectKey> = Vec::new();
        let mut namespaces_created: BTreeSet<String> = BTreeSet::new();
        let selected: BTreeSet<String> = workloads.iter().map(|w| w.config.name.clone()).collect();
        // Earlier workloads that create cluster-wide objects others land in.
        let mut landing: BTreeSet<String> = BTreeSet::new();

        for w in workloads {
            let name = w.config.name.clone();
            let mut after: BTreeSet<String> = w
                .config
                .needs
                .iter()
                .filter_map(|n| n.on(w.config.kind.into()))
                .filter(|dep| selected.contains(*dep))
                .map(str::to_owned)
                .collect();
            after.extend(landing.iter().cloned());
            let emitted = std::sync::Arc::new(buckle_core::template::Emitted::default());
            // The workload's renders are traced, so the fleet view marks
            // only the cluster values its templates emitted.
            let compiled =
                compile(&a.revision, w, &ctx.clone().with_emitted(emitted.clone())).await;
            let planned = match compiled {
                Ok(mut workload) => {
                    if let Some(ns) = w.config.namespace.as_deref()
                        && implicit.missing.contains(ns)
                        && namespaces_created.insert(ns.to_owned())
                    {
                        workload
                            .primitives
                            .insert(0, Primitive::Entity(implicit_namespace(ns)));
                    }
                    let cx = Context::new(
                        nomad.clone(),
                        &a.target,
                        &name,
                        &a.revision.id.0,
                        a.spec.fingerprints.clone(),
                    )
                    .with_acl(acl.clone())
                    .with_bounds(a.spec.bounds.clone());
                    workload
                        .plan_after(&cx, &earlier)
                        .await
                        .map(|plan| (cx, plan))
                }
                Err(e) => Err(e),
            };
            match planned {
                Ok((cx, plan)) => {
                    let created = plan.created();
                    if created.iter().any(|k| {
                        matches!(k.kind, Kind::Namespace | Kind::NodePool | Kind::Resource)
                    }) {
                        landing.insert(name.clone());
                    }
                    earlier.extend(created);
                    declared.extend(plan.keys());
                    for step in &plan.steps {
                        warnings.extend(
                            step.warnings
                                .iter()
                                .map(|m| format!("{name}: {}: {m}", step.key)),
                        );
                    }
                    modules.push(module_plan(
                        &name,
                        needs_of(w),
                        emitted.paths(),
                        plan.steps
                            .iter()
                            .map(|s| (s.key.key(), s.key.kind.task_kind(), s.planned.clone())),
                    ));
                    units.push(Unit {
                        name,
                        plan: Box::new(NomadUnit(cx, plan)),
                        after,
                    });
                }
                Err(e) => {
                    tracing::warn!(target = %a.target, workload = %name, error = %e.description(), "a workload could not be planned");
                    indeterminate.push(Indeterminate::plan_error(
                        &name,
                        e.description(),
                        Some(ErrorReport::of(&e)),
                    ));
                    undecided.insert(name);
                }
            }
        }

        let cx = Context::new(
            nomad.clone(),
            &a.target,
            "",
            &a.revision.id.0,
            a.spec.fingerprints.clone(),
        )
        .with_acl(acl)
        .with_bounds(a.spec.bounds.clone());
        let mut removals: Vec<Box<dyn PlannedRemoval>> = Vec::new();
        let mut planned_removals = Vec::new();
        for orphan in buckle_nomad::primitives::orphans(&cx, &declared).await? {
            // A workload whose plan failed declares nothing we know of, and
            // a placement removes only what its own workload owned.
            if undecided.contains(&orphan.module) || scope.is_some_and(|s| s != orphan.module) {
                continue;
            }
            let removal = a
                .revision
                .workload(&orphan.module)
                .map(|w| nomad_removal(w.config.removal))
                .unwrap_or_default();
            let summary = orphan
                .describe(removal)
                .unwrap_or_else(|| format!("keep {} in the cluster", orphan.key));
            planned_removals.push(Removal {
                resource: resource_key(
                    &orphan.module,
                    orphan.key.kind.task_kind(),
                    &orphan.key.key(),
                ),
                policy: if orphan.describe(removal).is_some() {
                    RemovalPolicy::Cleanup
                } else {
                    RemovalPolicy::Leave
                },
                summary,
                caution: orphan.caution(removal),
                introduced_in: None,
            });
            let mut ocx = cx.clone();
            ocx.module = orphan.module.clone();
            removals.push(Box::new(NomadRemoval(orphan, removal, ocx)));
        }

        Ok(finish(
            a,
            modules,
            planned_removals,
            indeterminate,
            warnings,
            units,
            removals,
        )
        .holding(held))
    }

    async fn apply(
        &self,
        _job: &Job,
        planned: &ClusterPlan,
        cx: &Cx,
    ) -> buckle_core::Result<ApplyOutcome> {
        Ok(planned.apply(&cx.events).await)
    }

    /// Each job runs at its current version with its deployment healthy,
    /// and its Nomad service checks pass. A workload's extra `health` checks
    /// are reported as not run.
    async fn check(&self, job: &Job, checks: &Checks<'_>) -> buckle_core::Result<HealthReport> {
        let a = &job.assignment;
        let nomad = self.clusters.nomad(a, Purpose::Read, None).await?;
        let ctx = a.context();
        let cx = Context::new(
            nomad.clone(),
            &a.target,
            "",
            &a.revision.id.0,
            a.spec.fingerprints.clone(),
        );
        let mut jobs: HashMap<String, Vec<ObjectKey>> = HashMap::new();
        for owned in buckle_nomad::primitives::orphans(&cx, &[]).await? {
            if owned.key.kind == Kind::Job {
                jobs.entry(owned.module).or_default().push(owned.key);
            }
        }
        let mut results = Vec::new();
        for w in a.workloads(&ctx) {
            let module = &w.config.name;
            if !job.concerns(module, checks) {
                continue;
            }
            let result =
                |check: &str, kind: &str, required: bool, status: HealthStatus| HealthResult {
                    module: module.clone(),
                    check: check.to_owned(),
                    kind: kind.to_owned(),
                    required,
                    status,
                    at: Utc::now(),
                    duration_ms: 0,
                };
            if a.spec.paused.contains(module) {
                results.push(result("job", "nomad.job", true, HealthStatus::Paused));
                continue;
            }
            let owned = jobs.remove(module).unwrap_or_default();
            if w.config.jobs().next().is_some() && owned.is_empty() {
                results.push(result(
                    "job",
                    "nomad.job",
                    true,
                    HealthStatus::fail(format!("the job of {module} is not registered")),
                ));
            }
            for key in owned {
                let started = tokio::time::Instant::now();
                for check in buckle_nomad::health::job(&nomad, &key.namespace, &key.name).await? {
                    let mut r = result(check.name, "nomad.job", true, check.status);
                    r.duration_ms = started.elapsed().as_millis() as u64;
                    results.push(r);
                }
            }
            for decl in &w.config.health {
                results.push(result(
                    decl.display_name(),
                    &decl.check.kind,
                    decl.required,
                    HealthStatus::unknown("extra checks on workloads are not run by executors yet"),
                ));
            }
        }
        Ok(HealthReport {
            scope: checks.scope,
            results,
        })
    }

    /// An implicit action (`restart`, `stop`, `revert`) on each job the
    /// workload owns, one of its jobs' task `action` blocks in one or every
    /// running allocation, or one of its `actions:` (`dispatch`). One step
    /// per job (per allocation for a task action); the first failure stops
    /// the rest.
    async fn act(&self, job: &Job, act: &Act<'_>, cx: &Cx) -> buckle_core::Result<Acted> {
        let a = &job.assignment;
        let Act {
            unit: workload,
            action,
            instances,
        } = *act;
        let events = &cx.events;
        let started = tokio::time::Instant::now();
        let started_at = Utc::now();
        let emit = |e: ApplyEvent| {
            let events = events.clone();
            async move {
                let _ = events.send(e).await;
            }
        };
        let nomad = self.clusters.nomad(a, Purpose::Deploy, None).await?;
        let steps = action_steps(&nomad, a, workload, action, instances).await?;
        emit(ApplyEvent::ModuleStarted {
            module: workload.to_owned(),
        })
        .await;
        let mut outcomes = Vec::new();
        let mut failure: Option<buckle_core::Error> = None;
        let mut changes = 0;
        let redactor = buckle_core::secrets::redact::Redactor::new(&a.secrets);
        for step in &steps {
            let resource = resource_key(workload, step.kind(), &step.resource());
            let id = buckle_core::engine::step_id(&resource);
            let kind = step.kind().to_owned();
            let mut outcome = StepOutcome {
                id: id.clone(),
                kind: kind.clone(),
                name: None,
                summary: step.summary.clone(),
                state: StepState::NotRun,
                result: None,
                output: None,
                started_at: None,
                finished_at: None,
                duration_ms: None,
                error_detail: None,
            };
            if failure.is_some() {
                outcomes.push(outcome);
                continue;
            }
            emit(ApplyEvent::StepStarted {
                module: workload.to_owned(),
                task_id: step.key.key(),
                id: id.clone(),
                kind: kind.clone(),
            })
            .await;
            outcome.started_at = Some(Utc::now());
            let clock = tokio::time::Instant::now();
            // Each line of a task action's output shows on the step while
            // it runs; a full channel drops a line, never the run.
            let mut on_line = |line: &str| {
                let _ = events.try_send(ApplyEvent::StepProgress {
                    module: workload.to_owned(),
                    task_id: step.key.key(),
                    id: id.clone(),
                    kind: kind.clone(),
                    message: redactor.redact(line).into_inner(),
                });
            };
            let (ran, output) = step.run(&nomad, &mut on_line).await;
            outcome.output = output.map(|o| redactor.redact(&o).into_inner());
            outcome.finished_at = Some(Utc::now());
            outcome.duration_ms = Some(clock.elapsed().as_millis() as u64);
            match ran {
                Ok(summary) => {
                    changes += 1;
                    emit(ApplyEvent::StepFinished {
                        module: workload.to_owned(),
                        task_id: step.key.key(),
                        id,
                        kind,
                        changed: true,
                        summary: summary.clone(),
                    })
                    .await;
                    outcome.state = StepState::Changed;
                    outcome.result = Some(summary);
                }
                Err(e) => {
                    let report = ErrorReport::of(&e);
                    emit(ApplyEvent::StepFailed {
                        module: workload.to_owned(),
                        task_id: step.key.key(),
                        id,
                        kind,
                        error: report.one_line(),
                        error_detail: Some(report.clone()),
                    })
                    .await;
                    outcome.state = StepState::Failed;
                    outcome.error_detail = Some(report);
                    failure = Some(e);
                }
            }
            outcomes.push(outcome);
        }
        let status = match (&failure, changes) {
            (Some(_), _) => ModuleStatus::Failed,
            (None, 0) => ModuleStatus::Unchanged,
            (None, _) => ModuleStatus::Applied,
        };
        emit(ApplyEvent::ModuleFinished {
            module: workload.to_owned(),
            status,
        })
        .await;
        let mut result = ModuleOutcome {
            changes,
            duration_ms: started.elapsed().as_millis() as u64,
            steps: outcomes,
            started_at: Some(started_at),
            finished_at: Some(Utc::now()),
            ..ModuleOutcome::new(workload, status)
        };
        if let Some(e) = &failure {
            result = result.with_error(ErrorReport::of(e));
        }
        Ok(Acted::from(ApplyOutcome {
            plan_digest: buckle_core::Digest::of(
                format!("{}/{workload}/{action}", a.target).as_bytes(),
            ),
            succeeded: failure.is_none(),
            changes,
            removals: 0,
            duration_ms: started.elapsed().as_millis() as u64,
            module_results: vec![result],
            failed_module: failure.is_some().then(|| workload.to_owned()),
            rolled_back_modules: Vec::new(),
            not_started: Vec::new(),
            health: None,
            error: failure
                .as_ref()
                .map(|e| format!("workload '{workload}': {}", e.description())),
            error_detail: None,
            removals_run: Vec::new(),
            started_at: Some(started_at),
            finished_at: Some(Utc::now()),
            reboot: None,
        }))
    }
}

/// What lists the nodes of a cluster.
const NODES: &str = "/v1/nodes";

#[async_trait]
impl ClusterDriver for NomadDriver {
    /// Nomad takes work once it has a leader and a node to place it on.
    async fn standing(&self, access: Access<'_>) -> buckle_core::Result<Standing> {
        let nomad = self.clusters.connect.nomad(access.target, access.spec)?;
        let leader: Option<String> = nomad.get("/v1/status/leader").await?;
        let nodes = async {
            let nomad = self.clusters.nomad_as(access, Purpose::Read, None).await?;
            buckle_nomad::nodes::list(&nomad).await
        };
        let machines = nodes.await.inspect_err(|err| {
            tracing::debug!(target = %access.target, error = %err.description(), "could not list the cluster's nodes");
        });
        let machines = machines.ok().map(|nodes| {
            let machine = |(name, available)| Machine { name, available };
            nodes.into_iter().map(machine).collect::<Vec<_>>()
        });
        let none = |all: &Vec<Machine>| !all.iter().any(|m| m.available);
        let waiting = if leader.is_none_or(|l| l.is_empty()) {
            Some("Nomad has no leader")
        } else if machines.as_ref().is_some_and(none) {
            Some("No Nomad node can take work")
        } else {
            None
        };
        Ok(Standing {
            waiting: waiting.map(str::to_owned),
            machines,
        })
    }

    /// Long polls the nodes, and the jobs, allocations and deployments of
    /// every namespace. A dropped poll is covered by the lane's health timer.
    async fn watch(
        &self,
        a: &Assignment,
        events: mpsc::Sender<WatchEvent>,
        cancel: CancellationToken,
    ) {
        let mut polls = tokio::task::JoinSet::new();
        for path in [
            "/v1/jobs?namespace=*",
            "/v1/allocations?namespace=*",
            "/v1/deployments?namespace=*",
            NODES,
        ] {
            let clusters = self.clusters.clone();
            let a = a.clone();
            let events = events.clone();
            let cancel = cancel.clone();
            polls.spawn(async move {
                let mut index = 0u64;
                let mut failed = false;
                loop {
                    if cancel.is_cancelled() {
                        return;
                    }
                    let read = async {
                        let nomad = clusters.nomad(&a, Purpose::Read, None).await?;
                        nomad
                            .get_blocking::<serde_json::Value>(path, index, BLOCKING_WAIT)
                            .await
                    };
                    let read = tokio::select! {
                        r = read => r,
                        _ = cancel.cancelled() => return,
                    };
                    match read {
                        Ok(answer) => {
                            if failed {
                                failed = false;
                                let _ = events.send(WatchEvent::Reachable).await;
                            }
                            let Some(answer) = answer else {
                                // Nothing served at this path (a 404 answers at
                                // once, not after `wait`): the health timer
                                // covers it; look again later.
                                tokio::select! {
                                    _ = tokio::time::sleep(BLOCKING_WAIT) => continue,
                                    _ = cancel.cancelled() => return,
                                }
                            };
                            if answer.index > index || index == 0 {
                                index = answer.index.max(1);
                                if events.send(WatchEvent::Changed).await.is_err() {
                                    return;
                                }
                            }
                        }
                        // Its credential may well be refused these.
                        Err(_) if path == NODES => tokio::select! {
                            _ = tokio::time::sleep(BLOCKING_WAIT) => {}
                            _ = cancel.cancelled() => return,
                        },
                        Err(err) => {
                            failed = true;
                            if events
                                .send(WatchEvent::Unreachable(err.description()))
                                .await
                                .is_err()
                            {
                                return;
                            }
                            tokio::select! {
                                _ = tokio::time::sleep(RETRY) => {}
                                _ = cancel.cancelled() => return,
                            }
                        }
                    }
                }
            });
        }
        tokio::select! {
            _ = cancel.cancelled() => polls.abort_all(),
            _ = async { while polls.join_next().await.is_some() {} } => {}
        }
    }

    async fn node(&self, access: Access<'_>, task: NodeTask<'_>) -> buckle_core::Result<NodeReply> {
        node::nomad(&self.clusters, access, task).await
    }
}

/// One job (or, for a task action, one allocation) a workload action
/// runs on.
struct ActionStep {
    key: ObjectKey,
    summary: String,
    run: ActionRun,
}

enum ActionRun {
    Job(buckle_nomad::actions::Action),
    Dispatch {
        meta: BTreeMap<String, String>,
        payload: Option<String>,
    },
    /// A task's `action` block, in one allocation.
    Task {
        task: String,
        action: String,
        alloc: String,
    },
}

impl ActionStep {
    fn kind(&self) -> &'static str {
        match &self.run {
            ActionRun::Task { .. } => buckle_core::engine::task_actions::KIND,
            _ => self.key.kind.task_kind(),
        }
    }

    /// The step's key within the workload: the job's, and for a task action
    /// the task, action and allocation too.
    fn resource(&self) -> String {
        match &self.run {
            ActionRun::Task {
                task,
                action,
                alloc,
            } => format!(
                "{}/{task}/{action}@{}",
                self.key.key(),
                buckle_nomad::actions::short(alloc)
            ),
            _ => self.key.key(),
        }
    }

    /// Runs the step: its summary or error, and what it printed.
    async fn run(
        &self,
        nomad: &Nomad,
        on_line: &mut (dyn FnMut(&str) + Send),
    ) -> (buckle_core::Result<String>, Option<String>) {
        let (ns, id) = (&self.key.namespace, &self.key.name);
        match &self.run {
            ActionRun::Job(action) => (
                buckle_nomad::actions::run(nomad, ns, id, action).await,
                None,
            ),
            ActionRun::Dispatch { meta, payload } => (
                buckle_nomad::actions::dispatch(nomad, ns, id, meta, payload.as_deref()).await,
                None,
            ),
            ActionRun::Task {
                task,
                action,
                alloc,
            } => {
                let short = buckle_nomad::actions::short(alloc);
                match buckle_nomad::actions::run_task(
                    nomad,
                    ns,
                    id,
                    task,
                    action,
                    alloc,
                    buckle_core::engine::OUTPUT_LIMIT,
                    on_line,
                )
                .await
                {
                    Err(e) => (Err(e), None),
                    Ok(run) if run.exit_code == 0 => (
                        Ok(format!("ran {action} in allocation {short}")),
                        Some(run.output),
                    ),
                    Ok(run) => (
                        Err(buckle_core::error::user(
                            format!(
                                "{action} exited {} in allocation {short} of job {id}.",
                                run.exit_code
                            ),
                            &["Its output is on the step."],
                        )),
                        Some(run.output),
                    ),
                }
            }
        }
    }
}

/// What `action` of `workload` runs on: each of the workload's jobs in the
/// cluster for an implicit action, the named job for a `dispatch`.
async fn action_steps(
    nomad: &Nomad,
    a: &Assignment,
    workload: &str,
    action: &str,
    instances: Option<Instances>,
) -> buckle_core::Result<Vec<ActionStep>> {
    use buckle_nomad::actions::Action;
    let ctx = a.context();
    let Some(w) = a
        .workloads(&ctx)
        .into_iter()
        .find(|w| w.config.name == workload)
    else {
        return Err(buckle_core::error::user(
            format!(
                "The workload {workload} is not selected on {} at revision {}.",
                a.target,
                a.revision.id.short()
            ),
            &["Run actions of the workloads the cluster's page lists."],
        ));
    };
    // Suspend stops the workload's jobs, as its Stop action does; with
    // none registered there is nothing to stop.
    let suspend = action == buckle_core::model::SUSPEND_ACTION;
    if let Some(implicit) = w
        .config
        .implicit_actions()
        .iter()
        .find(|i| i.name == if suspend { "stop" } else { action })
    {
        let job = match implicit.name {
            "restart" => Action::Restart,
            "stop" => Action::Stop,
            _ => Action::Revert,
        };
        let cx = Context::new(
            nomad.clone(),
            &a.target,
            "",
            &a.revision.id.0,
            a.spec.fingerprints.clone(),
        );
        let steps: Vec<ActionStep> = buckle_nomad::primitives::orphans(&cx, &[])
            .await?
            .into_iter()
            .filter(|o| o.module == workload && o.key.kind == Kind::Job)
            .map(|o| ActionStep {
                summary: format!("{} job {}", implicit.label.to_lowercase(), o.key.key()),
                key: o.key,
                run: ActionRun::Job(job.clone()),
            })
            .collect();
        if steps.is_empty() && !suspend {
            return Err(buckle_core::error::user(
                format!(
                    "The workload {workload} has no job registered on {}.",
                    a.target
                ),
                &["Apply the workload first."],
            ));
        }
        return Ok(steps);
    }
    if suspend {
        return Ok(Vec::new());
    }
    if let Some(t) = w.task_actions.iter().find(|t| t.name == action) {
        return task_action_steps(nomad, a, workload, t, instances).await;
    }
    let Some(decl) = w.config.actions.get(action) else {
        return Err(buckle_core::error::user(
            format!("The workload {workload} declares no action '{action}'."),
            &["Run one of the actions the cluster's page lists for it."],
        ));
    };
    let spec: buckle_core::model::DispatchSpec = serde_yaml::from_value(decl.task.spec.clone())
        .map_err(|e| {
            buckle_core::error::wrap_user(
                e,
                format!("The action {action} of workload {workload} is invalid."),
                &["Run `buckle validate`."],
            )
        })?;
    let (templater, ctx, _) = workload_templating(&a.revision, w, &ctx)?;
    let render = |text: &str| {
        templater.render_plain(text, &ctx).map_err(|e| {
            buckle_core::error::wrap_user(
                e,
                format!("The action {action} of workload {workload} could not be rendered."),
                &["Secrets reach a Nomad job through `variables`, never its dispatch."],
            )
        })
    };
    let ns = match &spec.namespace {
        Some(ns) => render(ns)?,
        None => w
            .config
            .namespace
            .clone()
            .unwrap_or_else(|| "default".into()),
    };
    let job = render(&spec.job)?;
    let meta = spec
        .meta
        .iter()
        .map(|(k, v)| Ok((k.clone(), render(v)?)))
        .collect::<buckle_core::Result<BTreeMap<_, _>>>()?;
    let payload = spec.payload.as_deref().map(render).transpose()?;
    Ok(vec![ActionStep {
        summary: format!("dispatch job {ns}/{job}"),
        key: ObjectKey::new(Kind::Job, ns, job),
        run: ActionRun::Dispatch { meta, payload },
    }])
}

/// What task action `t` of `workload` runs on: one running allocation of
/// its group, or (`Instances::All`) each of them, of the job the workload
/// owns, once its registered version offers the action.
async fn task_action_steps(
    nomad: &Nomad,
    a: &Assignment,
    workload: &str,
    t: &TaskAction,
    instances: Option<Instances>,
) -> buckle_core::Result<Vec<ActionStep>> {
    let cx = Context::new(
        nomad.clone(),
        &a.target,
        "",
        &a.revision.id.0,
        a.spec.fingerprints.clone(),
    );
    let Some(key) = buckle_nomad::primitives::orphans(&cx, &[])
        .await?
        .into_iter()
        .find(|o| o.module == workload && o.key.kind == Kind::Job && o.key.name == t.job)
        .map(|o| o.key)
    else {
        return Err(buckle_core::error::user(
            format!(
                "The workload {workload} has no job {} registered on {}.",
                t.job, a.target
            ),
            &["Apply the workload first."],
        ));
    };
    if !buckle_nomad::actions::defines(nomad, &key.namespace, &key.name, &t.task, &t.action).await?
    {
        return Err(buckle_core::error::user(
            format!(
                "Job {} on {} has no action {} on task {} in its registered version.",
                key.key(),
                a.target,
                t.action,
                t.task
            ),
            &["Roll out the workload's revision that adds it, then run it again."],
        ));
    }
    let mut allocs =
        buckle_nomad::actions::running_allocations(nomad, &key.namespace, &key.name, &t.group)
            .await?;
    if allocs.is_empty() {
        return Err(buckle_core::error::user(
            format!(
                "Group {} of job {} runs no allocation on {} to run {} in.",
                t.group,
                key.key(),
                a.target,
                t.action
            ),
            &["Check the job in Nomad; the action runs in a running allocation."],
        ));
    }
    let instances = if t.choice {
        instances.unwrap_or(t.instances)
    } else {
        t.instances
    };
    if instances == Instances::Any {
        allocs.truncate(1);
    }
    Ok(allocs
        .into_iter()
        .map(|alloc| ActionStep {
            summary: format!(
                "run {} in allocation {} of job {}",
                t.action,
                buckle_nomad::actions::short(&alloc),
                key.key()
            ),
            key: key.clone(),
            run: ActionRun::Task {
                task: t.task.clone(),
                action: t.action.clone(),
                alloc,
            },
        })
        .collect())
}

/// Exchanges a Buckle-issued JWT for a Nomad ACL token through the cluster's
/// own client, so a Unix socket API works too.
async fn nomad_login(
    nomad: &Nomad,
    target: &str,
    identity: &crate::identity::IssuedIdentity,
) -> buckle_core::Result<Credential> {
    #[derive(serde::Deserialize)]
    struct Token {
        #[serde(rename = "AccessorID")]
        accessor_id: String,
        #[serde(rename = "SecretID")]
        secret_id: String,
        #[serde(rename = "ExpirationTime", default)]
        expiration_time: Option<chrono::DateTime<Utc>>,
    }
    let token: Token = nomad
        .write(
            "POST",
            "/v1/acl/login",
            &serde_json::json!({
                "AuthMethodName": Login::DEFAULT_NOMAD_AUTH_METHOD,
                "LoginToken": identity.token,
            }),
        )
        .await
        .map_err(|e| {
            buckle_core::error::wrap_user(
                e,
                format!("Could not log in to Nomad for {target}."),
                &[
                    "Check the cluster's trust setup: a `jwt` auth method named `buckle` trusting Buckle's keys, and a binding rule for this purpose.",
                ],
            )
        })?;
    tracing::debug!(accessor = %token.accessor_id, %target, "logged in to Nomad");
    Ok(Credential::Nomad {
        secret_id: token.secret_id,
        accessor_id: token.accessor_id,
        expires_at: token.expiration_time.unwrap_or(identity.expires_at),
    })
}

/// A workload's `namespace` that the cluster lacks is created by the first
/// workload (in apply order) naming it; one that exists is left alone.
struct Implicit {
    missing: BTreeSet<String>,
    /// Namespaces that exist: declared, so a stamped one is never an orphan.
    present: Vec<ObjectKey>,
}

async fn implicit_namespaces(
    nomad: &Nomad,
    workloads: &[&LoadedWorkload],
) -> buckle_core::Result<Implicit> {
    let mut wanted: BTreeSet<String> = BTreeSet::new();
    for w in workloads {
        if let Some(ns) = w.config.namespace.as_deref()
            && !ns.is_empty()
            && ns != "default"
        {
            wanted.insert(ns.to_owned());
        }
    }
    let mut out = Implicit {
        missing: BTreeSet::new(),
        present: Vec::new(),
    };
    for ns in wanted {
        let path = format!("/v1/namespace/{}", buckle_nomad::client::seg(&ns));
        match nomad.get::<serde_json::Value>(&path).await? {
            Some(_) => out.present.push(ObjectKey::new(Kind::Namespace, "", &ns)),
            None => {
                out.missing.insert(ns);
            }
        }
    }
    Ok(out)
}

fn implicit_namespace(ns: &str) -> EntitySpec {
    EntitySpec::new(
        EntityKind::Namespace,
        "unit.yaml spec.namespace",
        format!("name = {}\n", serde_json::Value::String(ns.to_owned())),
    )
}

/// `unit.yaml`'s Nomad keys with its files read, its `.j2` files and
/// vars rendered and its variable items rendered (with secret values, kept
/// sensitive).
async fn compile(
    revision: &Revision,
    w: &LoadedWorkload,
    ctx: &HostContext,
) -> buckle_core::Result<Workload> {
    let cfg = &w.config;
    let (templater, ctx, vars) = workload_templating(revision, w, ctx)?;

    let read = |file: String| {
        let templater = &templater;
        let ctx = &ctx;
        async move {
            let bytes = w.source.read(Path::new(&file)).await?.ok_or_else(|| {
                buckle_core::error::user(
                    format!(
                        "The workload {} names {file}, which is not under its files/.",
                        cfg.name
                    ),
                    &["Run `buckle validate` to list the missing files."],
                )
            })?;
            let text = String::from_utf8(bytes).map_err(|_| {
                buckle_core::error::user(
                    format!("{file} of workload {} is not UTF-8 text.", cfg.name),
                    &["Workload files are text (HCL, YAML, templates)."],
                )
            })?;
            if file.ends_with(".j2") {
                templater.render_plain(&text, ctx).map_err(|e| {
                    buckle_core::error::wrap_user(
                        e,
                        format!("{file} of workload {} could not be rendered.", cfg.name),
                        &["Secrets reach a Nomad job through `variables`, never its spec."],
                    )
                })
            } else {
                Ok(text)
            }
        }
    };

    let namespace = cfg
        .namespace
        .clone()
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "default".to_owned());
    let paths = |entry: &ResourceEntry| {
        buckle_core::fieldpath::FieldPath::parse_all(&entry.ignore).map_err(|e| {
            buckle_core::error::wrap_user(
                e,
                format!(
                    "The {} of workload {} has an `ignore` path that is not valid.",
                    entry.describe(),
                    cfg.name
                ),
                &["Run `buckle validate` to see every problem with the workload."],
            )
        })
    };
    let mut primitives = Vec::with_capacity(cfg.resources.len());
    for entry in &cfg.resources {
        let file = entry.file.clone().unwrap_or_default();
        let primitive = match entry.kind {
            ResourceKind::Job => {
                let mut files = IndexMap::new();
                for (var, name) in cfg.files.iter().chain(entry.files.iter()) {
                    files.insert(var.clone(), read(name.clone()).await?);
                }
                Primitive::Job(JobSpec {
                    hcl: read(file.clone()).await?,
                    file,
                    vars: vars.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                    files,
                    namespace: cfg.namespace.clone(),
                    live_vars: entry.live_vars.clone(),
                    ignore: paths(entry)?,
                    placement_timeout: cfg.timeouts.placement,
                    rollout_timeout: cfg.timeouts.rollout,
                })
            }
            ResourceKind::Volume => Primitive::Volume(VolumeSpec {
                hcl: read(file.clone()).await?,
                file,
            }),
            ResourceKind::Policy => Primitive::Policy(PolicySpec {
                rules: read(file.clone()).await?,
                file,
                name: entry.name.clone(),
                description: cfg.description.clone(),
                attach: entry.attach.as_ref().map(|a| Attach {
                    namespace: a.namespace.clone().or_else(|| cfg.namespace.clone()),
                    job: a.job.clone(),
                    group: a.group.clone(),
                    task: a.task.clone(),
                }),
            }),
            ResourceKind::Namespace | ResourceKind::NodePool | ResourceKind::Quota => {
                let kind = match entry.kind {
                    ResourceKind::Namespace => EntityKind::Namespace,
                    ResourceKind::NodePool => EntityKind::NodePool,
                    _ => EntityKind::Quota,
                };
                Primitive::Entity(EntitySpec {
                    ignore: paths(entry)?,
                    ..EntitySpec::new(kind, file.clone(), read(file).await?)
                })
            }
            ResourceKind::Secret | ResourceKind::Config => {
                let path = entry.name.clone().unwrap_or_default();
                let items: IndexMap<String, Rendered> = if entry.kind == ResourceKind::Config {
                    config_items(&cfg.name, entry, &read, &templater, &ctx)
                        .await?
                        .into_iter()
                        .map(|(k, v)| (k, Rendered::Plain(v)))
                        .collect()
                } else {
                    let mut rendered = IndexMap::new();
                    for (key, value) in &entry.items {
                        let item_ctx = ctx.in_task("nomad.variable", &path, &[]);
                        rendered.insert(
                            key.clone(),
                            templater.render_sensitive(value, &item_ctx).map_err(|e| {
                                buckle_core::error::wrap_user(
                                    e,
                                    format!(
                                        "The item {key} of variable {path} (workload {}) could not be rendered.",
                                        cfg.name
                                    ),
                                    &["Check the template and that the secrets it reads are declared."],
                                )
                            })?,
                        );
                    }
                    rendered
                };
                // A secret and a config at one path are one Nomad variable,
                // written together where the first of them is listed.
                let shared = primitives.iter_mut().find_map(|p| match p {
                    Primitive::Variable(v) if v.namespace == namespace && v.path == path => Some(v),
                    _ => None,
                });
                if let Some(variable) = shared {
                    for (key, value) in items {
                        if variable.items.insert(key.clone(), value).is_some() {
                            return Err(buckle_core::error::user(
                                format!(
                                    "The workload {} sets the item {key} of variable {path} twice, in a secret and a config entry.",
                                    cfg.name
                                ),
                                &[
                                    "Keep each item in one entry; both entries write the same Nomad variable.",
                                ],
                            ));
                        }
                    }
                    continue;
                }
                Primitive::Variable(VariableSpec {
                    namespace: namespace.clone(),
                    path,
                    items,
                })
            }
            ResourceKind::Manifest => {
                return Err(buckle_core::error::user(
                    format!(
                        "The workload {} lists {}, which a Nomad cluster cannot apply.",
                        cfg.name,
                        entry.describe()
                    ),
                    &["Move the unit to `kubernetes/`."],
                ));
            }
        };
        primitives.push(primitive);
    }
    Ok(Workload {
        name: cfg.name.clone(),
        primitives,
        removal: nomad_removal(cfg.removal),
    })
}

fn nomad_removal(removal: WorkloadRemoval) -> buckle_nomad::Removal {
    match removal {
        WorkloadRemoval::Stop => buckle_nomad::Removal::Stop,
        WorkloadRemoval::Purge => buckle_nomad::Removal::Purge,
        WorkloadRemoval::Keep => buckle_nomad::Removal::Keep,
    }
}
