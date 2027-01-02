//! What a driver that does not come with Buckle is spared: the repository's
//! layout and its templates on the way out, and the JSON in which the built-in
//! drivers tell of plans and runs on the way in.

use super::service::{FleetService, internal};
use crate::source::schemas::Schemas;
use crate::workload::{serves, specs, takes};
use buckle_api::OfferedDriver;
use buckle_core::engine::{
    ApplyEvent, ApplyOutcome, LoadedWorkload, ModuleOutcome, ModuleStatus, Revision, StepOutcome,
    StepState, step_id,
};
use buckle_core::error::ErrorReport;
use buckle_core::model::{Driver, UnitId, WorkloadRemoval};
use buckle_core::plan::{Diff, ModulePlan, Plan, Planned, ResourceKey, RevisionId, Step, TaskRef};
use buckle_core::secrets::{Redacted, SecretStore};
use buckle_core::selectors::HostContext;
use buckle_core::{Digest, error};
use buckle_proto::v3::{self, change::Kind, from_plugin::Message};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use tonic::{Request, Status};

/// The unit that a message about a driver of somebody else's names, or `None`
/// for a built-in one.
fn outside(scope: Option<&v3::Scope>) -> Option<(&v3::Scope, Option<UnitId>)> {
    let scope = scope?;
    let driver = Driver::known(&scope.driver)?;
    matches!(driver, Driver::Outside(_)).then(|| {
        let unit = scope.units.first().and_then(|unit| UnitId::known(unit));
        (scope, unit)
    })
}

/// A step's id as what it is done to: `kind[name]`, or a name alone.
fn resource(unit: &str, id: &str) -> ResourceKey {
    let parts = id.strip_suffix(']').and_then(|id| id.split_once('['));
    let (kind, key) = parts
        .filter(|(kind, _)| !kind.is_empty())
        .unwrap_or(("step", id));
    ResourceKey::new(unit, kind, key)
}

fn diff(change: &v3::Change) -> Diff {
    let summary = change.summary.clone();
    let text = || (!change.diff.is_empty()).then(|| Redacted::plain(change.diff.clone()));
    match change.kind() {
        Kind::Create => {
            let lines: Option<Vec<_>> = change.diff.lines().map(|l| l.strip_prefix('+')).collect();
            let preview = lines.map_or_else(|| change.diff.clone(), |lines| lines.join("\n"));
            Diff::Create {
                summary,
                preview: (!preview.is_empty()).then(|| Redacted::plain(preview)),
            }
        }
        Kind::Update => Diff::Update {
            summary,
            unified: text(),
        },
        Kind::Replace => Diff::Replace {
            summary,
            unified: text(),
        },
        Kind::Delete => Diff::Delete { summary },
        Kind::Run | Kind::Unspecified => Diff::Opaque { summary },
    }
}

/// The plan that a driver says in `steps`.
fn plan(revision: &str, target: &str, unit: &UnitId, steps: &[v3::Change]) -> Result<Plan, String> {
    let mut seen = BTreeSet::new();
    let name = unit.id.as_str();
    let mut planned = Vec::with_capacity(steps.len());
    for change in steps {
        let resource = resource(name, &change.id);
        let id = step_id(&resource);
        if change.id.is_empty() || !seen.insert(id.clone()) {
            return Err(format!(
                "The driver's plan is not valid: each step needs an id of its own, and {} has '{}' twice or none.",
                unit, change.id
            ));
        }
        if change.kind() == Kind::Run && !change.diff.is_empty() {
            return Err(format!(
                "The driver's plan is not valid: nobody is shown the diff of '{}', since it runs something. All that it does has to be in its summary.",
                change.id
            ));
        }
        planned.push(Step {
            task: TaskRef {
                module: name.to_owned(),
                id,
                kind: resource.kind.clone(),
                name: None,
            },
            resource,
            planned: Planned::change(diff(change)),
            locks: Vec::new(),
            notifies: Vec::new(),
            always_runs: false,
            removal: Default::default(),
            facts: None,
            display: None,
        });
    }
    let module = ModulePlan {
        module: name.to_owned(),
        needs: Vec::new(),
        steps: planned,
        handlers: Vec::new(),
        provides_facts: Vec::new(),
    };
    let revision = RevisionId(revision.to_owned());
    Ok(Plan::new(
        revision,
        target,
        vec![module],
        Vec::new(),
        Vec::new(),
    ))
}

fn is_deletion(step: &Step) -> bool {
    matches!(
        &step.planned,
        Planned::Change {
            diff: Diff::Delete { .. }
        }
    )
}

fn report(e: &v3::Error) -> ErrorReport {
    ErrorReport {
        kind: match e.kind.as_str() {
            "user" => error::ErrorKind::User,
            _ => error::ErrorKind::System,
        },
        message: e.message.clone(),
        causes: e.causes.clone(),
        advice: e.advice.clone(),
    }
}

/// What a driver calls the state of a step.
fn state(said: &str) -> StepState {
    match said {
        "changed" => StepState::Changed,
        "unchanged" => StepState::Unchanged,
        "failed" => StepState::Failed,
        "skipped" => StepState::Skipped,
        _ => StepState::Running,
    }
}

/// The step as the agent would tell of it.
fn event(unit: &UnitId, message: &str, step: &mut v3::Step) -> ApplyEvent {
    let resource = resource(&unit.id, &step.id);
    let (module, kind) = (unit.id.clone(), resource.kind.clone());
    let id = step_id(&resource);
    step.id = id.clone();
    let task_id = id.clone();
    let summary = message.to_owned();
    match state(&step.state) {
        StepState::Failed => {
            let detail = step.error.as_ref().map(report);
            ApplyEvent::StepFailed {
                module,
                task_id,
                id,
                kind,
                error: detail.as_ref().map_or(summary, ErrorReport::one_line),
                error_detail: detail,
            }
        }
        StepState::Skipped => ApplyEvent::StepSkipped {
            module,
            task_id,
            id,
            kind,
            reason: summary,
        },
        done @ (StepState::Changed | StepState::Unchanged) => ApplyEvent::StepFinished {
            module,
            task_id,
            id,
            kind,
            changed: done == StepState::Changed,
            summary,
        },
        _ if summary.is_empty() => ApplyEvent::StepStarted {
            module,
            task_id,
            id,
            kind,
        },
        _ => ApplyEvent::StepProgress {
            module,
            task_id,
            id,
            kind,
            message: summary,
        },
    }
}

/// What the run came to, step by step: of `plan`, where that is known.
fn outcome(unit: &UnitId, plan: Option<&Plan>, done: &v3::Finished) -> ApplyOutcome {
    let said: HashMap<String, &v3::Step> = done
        .steps
        .iter()
        .map(|step| (step_id(&resource(&unit.id, &step.id)), step))
        .collect();
    let left = match done.succeeded {
        true => StepState::Changed,
        false => StepState::NotRun,
    };
    let planned = plan.into_iter().flat_map(|plan| &plan.modules);
    let planned: Vec<&Step> = planned.flat_map(|module| &module.steps).collect();
    let (mut changes, mut removals) = (0, 0);
    let steps: Vec<StepOutcome> = planned
        .iter()
        .map(|step| {
            let mut outcome = StepOutcome::planned(step, left);
            if let Some(said) = said.get(&outcome.id) {
                outcome.state = state(&said.state);
                outcome.error_detail = said.error.as_ref().map(report);
            }
            if outcome.state == StepState::Changed {
                match is_deletion(step) {
                    true => removals += 1,
                    false => changes += 1,
                }
            }
            outcome
        })
        .collect();
    let error = (!done.succeeded).then(|| match &done.error_detail {
        Some(detail) => report(detail),
        None => ErrorReport {
            kind: error::ErrorKind::System,
            message: match done.error.as_str() {
                "" => "The driver did not say why it failed.".to_owned(),
                said => said.to_owned(),
            },
            causes: Vec::new(),
            advice: Vec::new(),
        },
    });
    let status = match (done.succeeded, changes + removals) {
        (false, _) => ModuleStatus::Failed,
        (true, 0) => ModuleStatus::Unchanged,
        (true, _) => ModuleStatus::Applied,
    };
    let duration = done.duration.as_ref();
    let duration_ms = duration.map_or(0, |d| {
        d.seconds.max(0) as u64 * 1000 + d.nanos.max(0) as u64 / 1_000_000
    });
    let mut module = ModuleOutcome {
        changes: changes + removals,
        duration_ms,
        steps,
        ..ModuleOutcome::new(unit.id.clone(), status)
    };
    if let Some(error) = &error {
        module = module.with_error(error.clone());
    }
    ApplyOutcome {
        plan_digest: Digest::from_hex(done.plan_digest.clone()),
        succeeded: done.succeeded,
        changes,
        removals,
        duration_ms,
        failed_module: (!done.succeeded).then(|| unit.id.clone()),
        module_results: vec![module],
        rolled_back_modules: Vec::new(),
        not_started: Vec::new(),
        health: None,
        error: error.as_ref().map(ErrorReport::one_line),
        error_detail: error,
        removals_run: Vec::new(),
        started_at: None,
        finished_at: None,
        reboot: None,
        cut: done.cut,
    }
}

/// Every text of `message` that a driver writes.
fn texts(message: &mut Message) -> Vec<&mut String> {
    fn of_error(e: &mut v3::Error) -> impl Iterator<Item = &mut String> {
        let more = e.causes.iter_mut().chain(&mut e.advice);
        std::iter::once(&mut e.message).chain(more)
    }
    fn of_step(s: &mut v3::Step) -> impl Iterator<Item = &mut String> {
        s.error.iter_mut().flat_map(of_error).chain([&mut s.id])
    }
    fn of_reading(r: &mut v3::Reading) -> [&mut String; 2] {
        [&mut r.check, &mut r.reason]
    }
    fn of_what(what: &mut v3::finished::What) -> Vec<&mut String> {
        use v3::finished::What;
        match what {
            What::Applied(_) => Vec::new(),
            What::Acted(a) => vec![&mut a.summary],
            What::Reverted(r) => {
                let evidence = r.evidence.iter_mut().flat_map(of_reading);
                evidence.chain([&mut r.reason]).collect()
            }
        }
    }
    match message {
        Message::Planned(p) => {
            let steps = p.steps.iter_mut();
            let steps = steps.flat_map(|s| [&mut s.id, &mut s.summary, &mut s.diff]);
            let errors = p.unit_errors.iter_mut().map(|e| &mut e.error);
            steps.chain(errors).chain([&mut p.error]).collect()
        }
        Message::Status(s) => {
            let step = s.step.iter_mut().flat_map(of_step);
            step.chain([&mut s.message]).collect()
        }
        Message::Finished(f) => {
            let steps = f.steps.iter_mut().flat_map(of_step);
            let detail = f.error_detail.iter_mut().flat_map(of_error);
            let checks = f.units.iter_mut().flat_map(|u| &mut u.failed_checks);
            let what = f.what.iter_mut().flat_map(of_what);
            let more = steps.chain(detail).chain(checks).chain(what);
            more.chain([&mut f.error]).collect()
        }
        Message::Observed(o) => {
            let readings = o.health.iter_mut().flat_map(|h| &mut h.readings);
            readings.flat_map(of_reading).collect()
        }
        Message::Register(_) | Message::Ask(_) => Vec::new(),
    }
}

/// Takes out what only Buckle's own drivers write, which nobody reads for
/// secrets.
fn without_detail(message: &mut Message) {
    match message {
        Message::Planned(p) => p.detail.clear(),
        Message::Status(s) => s.step.iter_mut().for_each(|s| s.detail.clear()),
        Message::Finished(f) => f.detail.clear(),
        Message::Observed(o) => o.facts.clear(),
        Message::Register(_) | Message::Ask(_) => {}
    }
}

/// The revision that `message` is of, if it says.
fn revision_of(message: &Message) -> &str {
    match message {
        Message::Planned(p) => &p.revision,
        Message::Status(s) => s.step.as_ref().map_or("", |step| &step.revision),
        Message::Finished(f) => &f.revision,
        Message::Observed(o) => &o.revision,
        Message::Register(_) | Message::Ask(_) => "",
    }
}

fn scope_of(message: &mut Message) -> Option<&mut v3::Scope> {
    match message {
        Message::Planned(p) => p.scope.as_mut(),
        Message::Status(s) => s.scope.as_mut(),
        Message::Finished(f) => f.scope.as_mut(),
        Message::Observed(o) => o.scope.as_mut(),
        Message::Register(_) | Message::Ask(_) => None,
    }
}

fn said(message: Message) -> v3::FromPlugin {
    v3::FromPlugin {
        message: Some(message),
    }
}

/// `finished` as its driver is sent it: a unit, or the target alone.
pub(crate) fn encoded(finished: buckle_core::engine::Finished, unit: bool) -> v3::RenderedUnit {
    let files = finished.files.into_iter();
    v3::RenderedUnit {
        target: finished.target.to_string(),
        spec: match unit {
            true => finished.spec.to_string(),
            false => String::new(),
        },
        files: files.map(|(path, data)| v3::File { path, data }).collect(),
    }
}

/// A unit on its target, with what both may use.
struct Given {
    revision: Arc<Revision>,
    ctx: HostContext,
    secrets: Arc<SecretStore>,
    /// The names of those that have no value now.
    missing: Vec<String>,
    unit: Option<String>,
    /// The revision asked for does not put the unit there.
    gone: bool,
}

impl Given {
    fn unit(&self) -> Option<&LoadedWorkload> {
        self.revision.workload(self.unit.as_deref()?)
    }
}

impl FleetService {
    /// What `host` is given of `unit` on `target` at `revision`. A unit or a
    /// target that is gone from there is as it was applied last.
    async fn given(
        &self,
        host: &str,
        target: &str,
        unit: Option<&UnitId>,
        revision: &str,
    ) -> Result<Given, Status> {
        let missing = || Status::not_found(format!("There is no target '{target}'."));
        let (h, t, u) = (host.to_owned(), target.to_owned(), unit.cloned());
        let (plugin, record, placed) = self
            .store
            .read(move |db| {
                let placed = match &u {
                    Some(unit) => db.placements().named(&t, &unit.id)?,
                    None => Vec::new(),
                };
                let (plugin, record) = (db.hosts().get(&h)?, db.hosts().target(&t)?);
                Ok((plugin, record, placed))
            })
            .await
            .map_err(internal)?;
        let plugin = plugin.ok_or_else(|| Status::unauthenticated("unknown plugin"))?;
        let record = record.ok_or_else(missing)?;
        let mut loaded = self
            .revisions
            .load(revision)
            .await
            .map_err(|_| Status::not_found("no such revision"))?;
        let ctx = |r: &Revision| {
            crate::fleet::record_context(&record, &Arc::new(serde_json::Value::Null), &r.fleet)
        };
        let here = |r: &Revision, unit: &UnitId| {
            let on = buckle_core::engine::selected_workloads(r, &ctx(r));
            on.iter().any(|w| w.config.path() == *unit)
        };
        let gone = unit.is_some_and(|unit| !here(&loaded, unit));
        let before = match (gone, unit) {
            (true, Some(unit)) => {
                let path = unit.to_string();
                let placed = placed.iter().find(|p| p.unit == path);
                let placed = placed.ok_or_else(|| {
                    Status::not_found(format!("{unit} is not on the target {target}."))
                })?;
                Some(placed.revision.clone())
            }
            _ if loaded.fleet.fleet.clusters.contains_key(target) => None,
            _ => record.applied_revision.clone(),
        };
        if let Some(before) = before {
            loaded = self.revisions.load(&before).await.map_err(|e| {
                let short = before.get(..12).unwrap_or(&before);
                Status::failed_precondition(format!(
                    "What was applied last, of the revision {short}, cannot be read any more: {}",
                    e.description()
                ))
            })?;
        }
        let ctx = ctx(&loaded);
        let trusted = crate::fleet::trust_context(&plugin, &loaded.fleet);
        let secrets = self.secrets.on_cluster(&loaded, &ctx, &trusted, None);
        let (secrets, missing) = secrets.await;
        let secrets = Arc::new(secrets);
        Ok(Given {
            missing,
            ctx: ctx.with_secrets(secrets.clone()),
            revision: loaded,
            secrets,
            unit: unit.map(|unit| unit.id.clone()),
            gone,
        })
    }

    /// `revision`, or where none is named the one to compare `unit` on `target`
    /// with: the stable one, unless the unit was last applied as another has it.
    async fn applied_with(
        &self,
        target: &str,
        unit: Option<&UnitId>,
        revision: &str,
    ) -> Result<String, Status> {
        if !revision.is_empty() {
            return Ok(revision.to_owned());
        }
        // A target that the stable revision does not have yet is as the rollout
        // in progress has it.
        let in_force = crate::views::revisions_in_force(&self.store, &self.revisions).await;
        let has = |r: &&Arc<Revision>| r.fleet.fleet.clusters.contains_key(target);
        let stable = match in_force.iter().find(has) {
            Some(revision) => Ok(revision.id.0.clone()),
            None => self.or_stable(String::new()).await,
        };
        let Some(unit) = unit else {
            return stable;
        };
        let (t, id, path) = (target.to_owned(), unit.id.clone(), unit.to_string());
        let placed = self.store.read(move |db| db.placements().named(&t, &id));
        let placed = placed.await.map_err(internal)?;
        let placed = placed.into_iter().find(|p| p.unit == path);
        let placed = placed.ok_or_else(|| {
            Status::not_found(format!("{path} has not been applied to {target} yet."))
        })?;
        match stable {
            Ok(stable) if self.same_unit(&unit.id, &placed.revision, &stable).await => Ok(stable),
            _ => Ok(placed.revision),
        }
    }

    /// The driver of `target` as `revision` has it, or where that does not
    /// declare it as it is now, unless it is a host or for Terraform. A report
    /// goes by its own revision: one on what the target was before its driver
    /// changed is not of another driver.
    async fn driver_of(&self, target: &str, revision: &str) -> Option<Driver> {
        if !revision.is_empty()
            && let Ok(revision) = self.revisions.load(revision).await
            && let Some(declared) = revision.fleet.fleet.clusters.get(target)
        {
            return Some(declared.kind.into());
        }
        let target = target.to_owned();
        let record = self.store.read(move |db| db.hosts().target(&target)).await;
        let kind = record.ok()??.cluster?.spec.kind;
        Some(crate::targets::core_kind(&kind).into())
    }

    /// What `host` was given for `unit` and its target: the secrets to look for
    /// in what it says.
    async fn used_by(
        &self,
        host: &str,
        target: &str,
        unit: Option<&UnitId>,
        revision: &str,
    ) -> Result<Given, Status> {
        let last = self.applied_with(target, unit, revision).await;
        let unknown = match last {
            Ok(revision) => return self.given(host, target, unit, &revision).await,
            Err(unknown) => unknown,
        };
        // Before the first rollout is done, or where the plugin did not say of
        // which revision (a plan that failed): one in force that puts the unit
        // there, else the first.
        let all = crate::views::revisions_in_force(&self.store, &self.revisions).await;
        let mut first = None;
        for revision in &all {
            let given = self.given(host, target, unit, &revision.id.0).await;
            if given.as_ref().is_ok_and(|given| !given.gone) {
                return given;
            }
            first.get_or_insert(given);
        }
        first.unwrap_or(Err(unknown))
    }

    /// Keeps what the plugin `host` says of the `spec`s of the drivers that it
    /// brings, where a target takes it. Says why one can't be used.
    pub(super) async fn keep_schemas(
        &self,
        host: &str,
        drivers: &[v3::Driver],
        offered: Vec<OfferedDriver>,
    ) -> Result<(), String> {
        let ours = |d: &&v3::Driver| matches!(d.name.parse(), Ok(Driver::Outside(_)));
        let mut said = Vec::new();
        for driver in drivers.iter().filter(ours) {
            let schemas = Schemas {
                unit: driver.unit_schema.clone(),
                target: driver.target_schema.clone(),
                state: driver.traits.is_some_and(|traits| traits.state),
            };
            let checked = schemas.check();
            checked.map_err(|why| format!("The driver {} can't be used. {why}", driver.name))?;
            said.push((driver.name.clone(), schemas));
        }
        if said.is_empty() {
            return Ok(());
        }
        let failed = |e: buckle_core::Error| e.description().to_string();
        let h = host.to_owned();
        let plugin = self.store.read(move |db| db.hosts().get(&h)).await;
        let Some(mut plugin) = plugin.map_err(failed)? else {
            return Ok(());
        };
        // As it says now, not in the session before.
        plugin.drivers = Some(offered);
        let in_force = crate::views::revisions_in_force(&self.store, &self.revisions).await;
        said.retain(|(driver, _)| {
            in_force.iter().any(|r| {
                let targets = r.fleet.fleet.clusters.iter();
                let mut targets = targets.filter(|(_, t)| t.kind.as_str() == driver);
                targets.any(|(_, t)| takes(t.served_by.as_ref(), t.kind.into(), &plugin, &r.fleet))
            })
        });
        let kept = self.store.transaction(move |db| {
            said.into_iter()
                .try_fold(false, |changed, (driver, schemas)| {
                    Ok(schemas.keep(db, &driver)? || changed)
                })
        });
        if kept.await.map_err(failed)? {
            self.schemas_changed.notify_one();
        }
        Ok(())
    }

    /// Refuses a plugin that the `served_by` of `target` does not take in a
    /// revision that is in force, and one that asks for `revision` where that
    /// does not take it either. What the target is on now is read by the
    /// plugin that is to take it over, even where the commit before had
    /// another `served_by`: a commit that corrects it would never roll out
    /// otherwise.
    pub(super) async fn must_serve(
        &self,
        host: &str,
        target: &str,
        revision: &str,
    ) -> Result<(), Status> {
        let h = host.to_owned();
        let found = self
            .store
            .read(move |db| Ok((db.hosts().get(&h)?, db.hosts().clusters()?)));
        let (plugin, clusters) = found.await.map_err(internal)?;
        let plugin = plugin.ok_or_else(|| Status::unauthenticated("unknown plugin"))?;
        let clusters = specs(&clusters);
        let takes =
            |r: &Revision| serves(&plugin, target, &r.fleet, |id| clusters.get(id).cloned());
        let asked = self.revisions.load(revision).await;
        let asked = asked.map_err(|_| Status::not_found("no such revision"))?;
        let in_force = crate::views::revisions_in_force(&self.store, &self.revisions).await;
        let refused = || {
            Status::permission_denied(format!(
                "The `served_by` of the target {target} does not select {host}."
            ))
        };
        if !in_force.iter().any(|r| takes(r)) {
            return Err(refused());
        }
        if takes(&asked) {
            return Ok(());
        }
        match self.applied_with(target, None, "").await {
            Ok(now) if now == revision => Ok(()),
            _ => Err(refused()),
        }
    }

    /// The target's `spec`, and a unit's with its files, with nothing left to
    /// render.
    pub(super) async fn render(
        &self,
        request: Request<v3::Ref>,
    ) -> Result<v3::RenderedUnit, Status> {
        let host = self.caller(&request).await?;
        // Whatever it serves, one that waits for approval or was paused is
        // given nothing, secrets least of all.
        let h = host.clone();
        let plugin = self.store.read(move |db| db.hosts().get(&h)).await;
        let plugin = plugin.map_err(internal)?;
        let plugin = plugin.ok_or_else(|| Status::unauthenticated("unknown plugin"))?;
        if plugin.status != buckle_api::HostStatus::Active {
            return Err(Status::permission_denied(format!(
                "{host} is not active, so it is given nothing to apply."
            )));
        }
        let asked = request.into_inner();
        let unit = match asked.unit.as_str() {
            "" => None,
            unit => Some(
                UnitId::known(unit)
                    .ok_or_else(|| Status::not_found(format!("There is no unit '{unit}'.")))?,
            ),
        };
        let of = (&asked.target, unit.as_ref(), &asked.revision);
        let revision = self.applied_with(of.0, of.1, of.2).await?;
        // What is on a target now may be of a commit from before this plugin.
        let served = match asked.revision.as_str() {
            "" => self.applied_with(&asked.target, None, "").await?,
            named => named.to_owned(),
        };
        let in_force = crate::views::revisions_in_force(&self.store, &self.revisions).await;
        if in_force.iter().all(|r| r.id.0 != served) {
            self.entitled_to(&host, &served).await?;
        }
        self.must_serve(&host, &asked.target, &served).await?;
        // A commit that rolls out may have given the unit to another plugin,
        // along with secrets that this one is not to have.
        if revision != served && in_force.iter().any(|r| r.id.0 == revision) {
            self.must_serve(&host, &asked.target, &revision).await?;
        }
        let given = self
            .given(&host, &asked.target, unit.as_ref(), &revision)
            .await?;
        let finished = given.revision.finished(&given.ctx, given.unit()).await;
        let finished = finished.map_err(|e| {
            let text = ErrorReport::of(&e).explained();
            let redactor = self.secrets.redactor(&given.secrets, &given.missing);
            Status::failed_precondition(redactor.redact(&text).get().clone())
        })?;
        Ok(encoded(finished, unit.is_some()))
    }

    /// The answer to `request` where it is to remove a unit whose `removal` is
    /// `keep`: nothing is done, and no plugin has to know of it.
    pub(super) async fn kept(&self, request: Request<v3::ToPlugin>) -> Option<v3::FromPlugin> {
        use v3::to_plugin::Message as To;
        let message = request.get_ref().message.as_ref()?;
        let (To::Plan(v3::Plan { scope, work }) | To::Apply(v3::Apply { scope, work, .. })) =
            message
        else {
            return None;
        };
        let work = work.as_ref().filter(|work| work.remove)?;
        let (place, unit) = outside(scope.as_ref())?;
        let (target, unit) = (place.target.clone(), unit?);
        let host = self.caller(&request).await.ok()?;
        // It is as it was applied last, or else a mistake to remove it.
        let given = self
            .given(&host, &target, Some(&unit), &work.revision)
            .await;
        let error = match &given {
            Ok(given) => match given.unit().filter(|_| given.gone) {
                Some(unit) if unit.config.removal == WorkloadRemoval::Keep => String::new(),
                Some(_) => return None,
                None => format!("{unit} is still to be on {target}, so it is not removed."),
            },
            Err(why) => format!(
                "Whether {unit} is to be kept could not be told, so it is not removed. {}",
                why.message()
            ),
        };
        // It comes back as if the plugin had said it, and is shown as it is.
        self.secrets.vouch(&error);
        Some(said(match message {
            To::Apply(apply) => Message::Finished(v3::Finished {
                scope: scope.clone(),
                run: apply.run.clone(),
                revision: work.revision.clone(),
                plan_digest: apply.digest.clone(),
                succeeded: error.is_empty(),
                error,
                ..Default::default()
            }),
            _ => Message::Planned(v3::Planned {
                scope: scope.clone(),
                revision: work.revision.clone(),
                error,
                ..Default::default()
            }),
        }))
    }

    /// `message` with what its driver says in plain fields in the JSON that the
    /// rest of the server reads, and without the secrets that it was given.
    pub(super) async fn in_full(&self, request: Request<v3::FromPlugin>) -> v3::FromPlugin {
        let asking =
            Request::from_parts(request.metadata().clone(), request.extensions().clone(), ());
        let Some(mut message) = request.into_inner().message else {
            return v3::FromPlugin::default();
        };
        let revision = revision_of(&message).to_owned();
        let mut dropped = false;
        if let Some(scope) = scope_of(&mut message).filter(|scope| !scope.target.is_empty())
            && let Some(driver) = self.driver_of(&scope.target, &revision).await
        {
            if scope.driver.is_empty() {
                scope.driver = driver.as_str().to_owned();
                let whole = |unit: &mut String| {
                    if !unit.contains('/') {
                        *unit = format!("{driver}/{unit}");
                    }
                };
                scope.units.iter_mut().for_each(whole);
            } else if scope.driver != driver.as_str() {
                tracing::warn!(target = %scope.target, said = %scope.driver, %driver, "a report of another driver than the target's was dropped");
                dropped = true;
            }
        }
        if dropped {
            // Or it comes back for good.
            if let Message::Finished(f) = &message
                && f.report != 0
                && let Ok(host) = self.caller(&asking).await
            {
                self.ack(&host, vec![f.report]);
            }
            return v3::FromPlugin::default();
        }
        let scope = match &message {
            Message::Planned(p) => &p.scope,
            Message::Status(s) => &s.scope,
            Message::Finished(f) => &f.scope,
            Message::Observed(o) => &o.scope,
            Message::Register(_) | Message::Ask(_) => return said(message),
        };
        let Some((scope, unit)) = outside(scope.as_ref()) else {
            return said(message);
        };
        let target = scope.target.clone();
        without_detail(&mut message);
        // Nothing of an unknown plugin's is taken anyway.
        let Ok(host) = self.caller(&asking).await else {
            return said(message);
        };
        if texts(&mut message).iter().any(|text| !text.is_empty()) {
            // What cannot be checked is not shown.
            let given = self.used_by(&host, &target, unit.as_ref(), &revision).await;
            // Nothing of it should be there any more, whatever a check finds.
            let gone = match &given {
                Ok(given) => given.gone,
                Err(status) => status.code() == tonic::Code::NotFound,
            };
            if let (true, Message::Observed(o)) = (gone, &mut message) {
                o.health.iter_mut().for_each(|h| h.readings.clear());
            }
            let redactor = |given: Result<Given, Status>| match given {
                Err(status) => Err(status.message().to_owned()),
                Ok(given) => match given.missing.iter().find(|n| !self.secrets.has_seen(n)) {
                    Some(name) => Err(self.unread(name)),
                    None => Ok(self.secrets.redactor(&given.secrets, &given.missing)),
                },
            };
            // What is replaced may hold secrets that only the earlier spec used.
            let last = self.applied_with(&target, unit.as_ref(), "").await;
            let last = last
                .ok()
                .filter(|last| !revision.is_empty() && *last != revision);
            let before = match last {
                Some(last) => {
                    let before = self.given(&host, &target, unit.as_ref(), &last).await;
                    redactor(before).map(Some)
                }
                None => Ok(None),
            };
            let redactor = redactor(given).and_then(|now| Ok((now, before?)));
            let texts = texts(&mut message).into_iter().filter(|t| !t.is_empty());
            for text in texts.filter(|t| !self.secrets.vouched(t)) {
                *text = match &redactor {
                    Ok((now, before)) => {
                        let text = now.redact(text).get().clone();
                        match before {
                            Some(before) => before.redact(&text).get().clone(),
                            None => text,
                        }
                    }
                    Err(why) => format!(
                        "(withheld, since whether it holds a secret could not be told: {why})"
                    ),
                };
            }
        }
        let Some(unit) = unit else {
            return said(message);
        };
        match &mut message {
            Message::Planned(p) => {
                if p.drift && !p.error.is_empty() {
                    tracing::warn!(buckle.host = %host, %target, %unit, error = %p.error, "a plugin could not compare a unit with what it is to be");
                }
                // Drift is from what the unit was applied with.
                if p.drift && p.revision.is_empty() {
                    let last = self.applied_with(&target, Some(&unit), "").await;
                    p.revision = last.unwrap_or_default();
                }
                self.plan_in_full(&host, &target, &unit, p).await;
            }
            Message::Status(s) => {
                if let Some(step) = &mut s.step {
                    let event = event(&unit, &s.message, step);
                    step.detail = serde_json::to_vec(&event).unwrap_or_default();
                }
            }
            Message::Finished(f) => {
                let plan = self.applying(&target, &f.plan_digest).await;
                let outcome = outcome(&unit, plan.as_ref(), f);
                f.changes = outcome.changes as u32;
                f.removals = outcome.removals as u32;
                if let (false, Some(error)) = (f.succeeded, &outcome.error) {
                    f.error = error.clone();
                }
                f.detail = serde_json::to_vec(&outcome).unwrap_or_default();
                if !f.succeeded && f.units.is_empty() {
                    f.units.push(v3::UnitResult {
                        unit: unit.to_string(),
                        failed: true,
                        ..Default::default()
                    });
                }
            }
            _ => {}
        }
        said(message)
    }

    /// Why nothing that a plugin says of the secret `name` can be shown.
    fn unread(&self, name: &str) -> String {
        let why = self.secrets.why_unread(name);
        let why = why.unwrap_or_else(|| "It has no value now.".to_owned());
        format!("the server has never read the secret '{name}'. {why}")
    }

    async fn plan_in_full(&self, host: &str, target: &str, unit: &UnitId, p: &mut v3::Planned) {
        p.detail.clear();
        if !p.error.is_empty() {
            return;
        }
        let mut plan = match plan(&p.revision, target, unit, &p.steps) {
            Ok(_) if p.digest.is_empty() && !p.steps.is_empty() => {
                p.error = format!(
                    "The plan of {unit} has no digest, so nothing could say later that it is still the same."
                );
                return;
            }
            Ok(plan) => plan,
            Err(error) => {
                p.error = error;
                return;
            }
        };
        let steps = &plan.modules[0].steps;
        let removals = steps.iter().filter(|s| is_deletion(s)).count();
        p.changes = (steps.len() - removals) as u32;
        p.removals = removals as u32;
        p.destructive = steps
            .iter()
            .any(|s| matches!(&s.planned, Planned::Change { diff } if diff.is_destructive()));
        // Nothing drifted: that is what no digest says.
        if p.drift && steps.is_empty() {
            p.digest.clear();
            return;
        }
        let plugin = host.to_owned();
        let plugin = self.store.read(move |db| db.hosts().get(&plugin)).await;
        let plugin = plugin.ok().flatten();
        let traits = plugin.map(|p| p.traits(unit.driver)).unwrap_or_default();
        if traits.state && !p.drift {
            // Said before anything is applied, since an apply whose state can't
            // be kept leaves things that nobody knows of.
            let keeps = match self.revisions.load(&p.revision).await {
                Ok(revision) => self.seal(&revision).await.map(drop),
                Err(_) => Err(Status::not_found("no such revision")),
            };
            if let Err(status) = keeps {
                p.error = format!("The state of {unit} can't be kept: {}", status.message());
                return;
            }
        }
        if p.digest.is_empty() {
            p.digest = plan.digest.to_string();
        }
        plan.digest = Digest::from_hex(p.digest.clone());
        if traits.exact_approval {
            p.approval_digest = p.digest.clone();
        } else if p.approval_digest.is_empty() {
            p.approval_digest = plan.intent_digest().to_string();
        }
        p.detail = serde_json::to_vec(&plan).unwrap_or_default();
    }

    /// The plan of `digest` that a rollout is applying to `target`.
    async fn applying(&self, target: &str, digest: &str) -> Option<Plan> {
        let (target, digest) = (target.to_owned(), digest.to_owned());
        let found = self.store.read(move |db| {
            let rollouts = db.rollouts();
            let Some(rollout) = rollouts.applying_with_plan(&target, &digest)? else {
                return Ok(None);
            };
            let plan = rollouts.plan_of(&rollout, &target, &digest)?;
            db.plans().read(plan.as_ref())
        });
        found.await.ok().flatten()
    }
}
