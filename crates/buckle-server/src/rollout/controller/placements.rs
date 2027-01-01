//! Which placements a rollout has work for: those whose unit is given
//! something else than it last applied there. The rest are left alone, with
//! no plan and no run, and whatever drifted on them stays for a repair.
//!
//! What a unit is given is one digest ([`UnitInputs`], and for a Terraform
//! unit [`LoadedStack::input_digest`]). It is worked out when a plan
//! arrives, and kept once that plan is applied and healthy; an apply that
//! changes a unit drops it first. A unit whose apply failed, was skipped or
//! never ended is thus planned again by the next rollout.
//!
//! [`LoadedStack::input_digest`]: buckle_core::engine::LoadedStack::input_digest

use super::*;
use crate::store::{HostRecord, PlacementRecord};
use buckle_api::{State, Status};
use buckle_core::engine::UnitInputs;
use buckle_core::model::{Driver, UnitId};
use buckle_core::plan::{Planned, ResourceKey};
use buckle_core::secrets::SecretStore;
use buckle_core::selectors::HostContext;

/// What each unit last applied, by target and by the unit's path.
#[derive(Debug, Default)]
pub(super) struct Applied {
    targets: HashMap<String, BTreeMap<String, PlacementRecord>>,
    /// The entries changed since the last checkpoint.
    dirty: BTreeSet<(String, String)>,
}

impl Applied {
    pub fn new(stored: Vec<PlacementRecord>) -> Self {
        let mut targets: HashMap<String, BTreeMap<String, PlacementRecord>> = HashMap::new();
        for record in stored {
            targets
                .entry(record.target.clone())
                .or_default()
                .insert(record.unit.clone(), record);
        }
        Self {
            targets,
            dirty: BTreeSet::new(),
        }
    }

    pub fn get(&self, target: &str, unit: &str) -> Option<&PlacementRecord> {
        self.targets.get(target)?.get(unit)
    }

    /// Whether `unit` last applied exactly what `inputs` digests.
    fn is(&self, target: &str, unit: &str, inputs: &str) -> bool {
        self.get(target, unit).is_some_and(|r| r.inputs == inputs)
    }

    /// The units on `target`, by path.
    pub fn units(&self, target: &str) -> impl Iterator<Item = &str> {
        let units = self.targets.get(target).into_iter().flatten();
        units.map(|(unit, _)| unit.as_str())
    }

    fn put(&mut self, record: PlacementRecord) {
        self.dirty
            .insert((record.target.clone(), record.unit.clone()));
        self.targets
            .entry(record.target.clone())
            .or_default()
            .insert(record.unit.clone(), record);
    }

    /// `unit` goes back from revision `undone` to `previous`.
    fn revert(&mut self, target: &str, unit: &str, undone: &str, previous: &str) {
        let units = self.targets.get_mut(target);
        if let Some(record) = units.and_then(|units| units.get_mut(unit))
            && record.revision == undone
        {
            record.revision = previous.to_owned();
            self.dirty.insert((target.to_owned(), unit.to_owned()));
        }
    }

    /// What `unit` has of what it was given is not known from now on.
    pub fn unsettle(&mut self, target: &str, unit: &str) {
        let units = self.targets.get_mut(target);
        if let Some(record) = units.and_then(|units| units.get_mut(unit))
            && !record.inputs.is_empty()
        {
            record.inputs.clear();
            self.dirty.insert((target.to_owned(), unit.to_owned()));
        }
    }

    pub fn remove(&mut self, target: &str, unit: &str) -> Option<PlacementRecord> {
        let record = self.targets.get_mut(target)?.remove(unit)?;
        self.dirty.insert((target.to_owned(), unit.to_owned()));
        Some(record)
    }

    pub fn forget(&mut self, target: &str) {
        for (unit, _) in self.targets.remove(target).into_iter().flatten() {
            self.dirty.insert((target.to_owned(), unit));
        }
    }

    /// What the next checkpoint writes: each changed entry, `None` for one
    /// that is gone.
    pub fn changes(&self) -> Vec<((String, String), Option<PlacementRecord>)> {
        self.dirty
            .iter()
            .map(|key| (key.clone(), self.get(&key.0, &key.1).cloned()))
            .collect()
    }

    pub fn saved(&mut self) {
        self.dirty.clear();
    }
}

/// What a revision gives its units, before any target is looked at.
#[derive(Clone)]
pub(super) struct Given {
    units: Arc<HashMap<String, UnitInputs>>,
    known: Arc<SecretStore>,
}

impl Given {
    /// What `target`'s units are rendered with.
    pub fn context(
        &self,
        target: &HostRecord,
        facts: &Arc<serde_json::Value>,
        revision: &Revision,
    ) -> HostContext {
        crate::fleet::record_context(target, facts, &revision.fleet)
            .with_secrets(self.known.clone())
    }
}

/// What a rollout has to do on a host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HostWork {
    /// Nothing it is given changed.
    Nothing,
    /// These units were given something new, or left the host; the others
    /// are left alone.
    Units(Vec<String>),
    Everything,
}

impl HostWork {
    /// The units to plan, where that is not all of them.
    pub fn units(self) -> Option<Vec<String>> {
        match self {
            HostWork::Units(units) => Some(units),
            HostWork::Nothing | HostWork::Everything => None,
        }
    }
}

impl Controller {
    /// What `revision` gives its host and cluster units, with the secrets
    /// and outputs they read.
    pub(super) async fn given(&mut self, revision: &Revision) -> Given {
        let units = match &self.unit_inputs {
            Some((id, units)) if *id == revision.id.0 => units.clone(),
            _ => {
                let hosts = revision
                    .modules
                    .iter()
                    .map(|m| (m.config.path(), m.inputs(revision)));
                let clusters = revision
                    .workloads
                    .iter()
                    .map(|w| (w.config.path(), w.inputs(revision)));
                let units: HashMap<String, UnitInputs> = hosts
                    .chain(clusters)
                    .map(|(path, inputs)| (path.to_string(), inputs))
                    .collect();
                let units = Arc::new(units);
                self.unit_inputs = Some((revision.id.0.clone(), units.clone()));
                units
            }
        };
        let mut secrets = ServerSecrets::condition_names(revision);
        let mut outputs = BTreeSet::new();
        for unit in units.values() {
            secrets.extend(unit.secrets().iter().cloned());
            outputs.extend(unit.outputs().iter().cloned());
        }
        let known = self.secrets.store(revision, &secrets, &outputs).await;
        Given {
            units,
            known: Arc::new(known),
        }
    }

    /// The path of `unit`, a host's or a cluster's as `target` has it.
    pub(super) fn unit_path(&self, kind: TargetKind, target: &str, unit: &str) -> String {
        let driver = match kind {
            TargetKind::Host => Driver::Host,
            TargetKind::Cluster | TargetKind::Workload => self.cluster_driver(target),
            TargetKind::Stack => Driver::Terraform,
        };
        UnitId::new(driver, unit).to_string()
    }

    /// Whether a unit of a host or a cluster has something new on `target`:
    /// it is given something else than it last applied, or reads from a
    /// stack that applies first (`going`).
    pub(super) fn has_work(
        &self,
        given: &Given,
        target: &str,
        path: &str,
        ctx: &HostContext,
        going: &BTreeSet<String>,
    ) -> bool {
        given.units.get(path).is_none_or(|unit| {
            unit.outputs().iter().any(|o| going.contains(&*o.stack))
                || !self
                    .applied
                    .is(target, path, unit.on(ctx, &given.known).as_str())
        })
    }

    /// What `revision` has to do on `host`, and how many of its units there
    /// it leaves alone.
    pub(super) fn host_work(
        &self,
        given: &Given,
        revision: &Revision,
        host: &HostRecord,
        facts: &Arc<serde_json::Value>,
        going: &BTreeSet<String>,
    ) -> (HostWork, u32) {
        if self.applied.units(&host.id).next().is_none() {
            return (HostWork::Everything, 0);
        }
        let ctx = given.context(host, facts, revision);
        let mut left: BTreeSet<&str> = self.applied.units(&host.id).collect();
        let (mut changed, mut settled) = (Vec::new(), 0);
        for module in &revision.modules {
            let path = module.config.path().to_string();
            let recorded = left.remove(path.as_str());
            // A condition only the agent can decide counts as met: it says
            // so in its plan.
            let selected = module.config.when.as_ref().is_none_or(|when| {
                ctx.in_unit(module.config.scope())
                    .try_matches(when)
                    .unwrap_or(true)
                    || buckle_core::engine::reads_unknown_facts(when.raw(), &ctx.facts)
            });
            let work = match selected {
                true => self.has_work(given, &host.id, &path, &ctx, going),
                false => recorded,
            };
            match work {
                true => changed.push(module.config.name.clone()),
                false => settled += u32::from(selected),
            }
        }
        let gone = left
            .into_iter()
            .filter_map(|path| path.strip_prefix("host/"))
            .map(str::to_owned);
        changed.extend(gone);
        let work = match (changed.is_empty(), settled) {
            (true, _) => HostWork::Nothing,
            (false, 0) => HostWork::Everything,
            (false, _) => HostWork::Units(changed),
        };
        (work, settled)
    }

    /// Whether placement `p` of `cluster` (`ctx`) has work to do.
    pub(super) fn placement_work(
        &self,
        given: &Given,
        revision: &Revision,
        ctx: &HostContext,
        cluster: &HostRecord,
        p: &Placement,
        going: &BTreeSet<String>,
    ) -> bool {
        p.removal
            || revision.workload(&p.workload).is_none_or(|w| {
                let path = w.config.path().to_string();
                self.has_work(given, &cluster.id, &path, ctx, going)
            })
    }

    /// [`Self::host_work`] for a host looked at by itself.
    pub(super) async fn work_on(
        &mut self,
        ri: usize,
        host: &HostRecord,
        facts: &Arc<serde_json::Value>,
    ) -> HostWork {
        let revision = self.live[ri].revision.clone();
        let given = self.given(&revision).await;
        self.host_work(&given, &revision, host, facts, &BTreeSet::new())
            .0
    }

    /// What `plan`, the one that arrived for row `hi`, would change that the
    /// target's last drift check found changed already.
    pub(super) async fn plan_drifted(
        &self,
        ri: usize,
        hi: usize,
        plan: &PlanResult,
    ) -> BTreeSet<ResourceKey> {
        let row = &self.live[ri].hosts[hi];
        // All that a repair plans has drifted.
        if row.runtime.repair || plan.changes == 0 {
            return BTreeSet::new();
        }
        let target = row.host.clone();
        let found = self
            .store
            .call(move |db| db.drift().for_host(&target))
            .await;
        let mut drifted: BTreeSet<ResourceKey> = found
            .unwrap_or_default()
            .into_iter()
            .map(|item| ResourceKey::new(item.module, item.kind, item.key))
            .collect();
        if drifted.is_empty() {
            return drifted;
        }
        let Ok(doc) = serde_json::from_slice::<buckle_core::plan::Plan>(&plan.plan_json) else {
            return BTreeSet::new();
        };
        let changed: BTreeSet<&ResourceKey> = doc
            .steps()
            .filter(|s| matches!(s.planned, Planned::Change { .. }))
            .map(|s| &s.resource)
            .collect();
        drifted.retain(|resource| changed.contains(resource));
        drifted
    }

    /// What the units in `plan`, the one that arrived for row `hi`, are
    /// given: nothing where the plan holds the unit as it is (suspended, or
    /// its `when` can't be decided yet). One that is not for this target
    /// after all is not among them.
    pub(super) async fn plan_inputs(
        &mut self,
        ri: usize,
        hi: usize,
        plan: &PlanResult,
    ) -> BTreeMap<String, String> {
        let row = &self.live[ri].hosts[hi];
        let (kind, target) = (row.runtime.kind, row.host.clone());
        if row.runtime.removal {
            return BTreeMap::new();
        }
        let revision = match self.revisions.load(&row.runtime.revision).await {
            Ok(revision) => revision,
            Err(_) => return BTreeMap::new(),
        };
        if kind == TargetKind::Stack {
            let Some(stack) =
                buckle_core::stacks::of_target(&target).and_then(|name| revision.stack(name))
            else {
                return BTreeMap::new();
            };
            let given = self.secrets.outputs.pick(&stack.reads());
            let digest = stack.input_digest(&revision, &given);
            return [(stack.config.path().to_string(), digest.to_string())].into();
        }
        let Ok(doc) = serde_json::from_slice::<buckle_core::plan::Plan>(&plan.plan_json) else {
            return BTreeMap::new();
        };
        let found = self
            .store
            .call(move |db| {
                let host = db.hosts().target(&target)?;
                let facts = match &host {
                    Some(host) => db.hosts().facts_or_null(&host.id)?,
                    None => Default::default(),
                };
                Ok(host.map(|h| (h, facts)))
            })
            .await;
        let Ok(Some((host, facts))) = found else {
            return BTreeMap::new();
        };
        let given = self.given(&revision).await;
        let ctx = given.context(&host, &facts, &revision);
        // A plan of some units lists the others too, with nothing to do.
        let some = self.live[ri].hosts[hi].runtime.units.as_ref();
        let covers = |name: &String| some.is_none_or(|units| units.contains(name));
        let held = doc.held.iter().map(|h| &h.module);
        let uncertain = doc.indeterminate.iter().map(|i| &i.module);
        let mut inputs: BTreeMap<String, String> = held
            .chain(uncertain)
            .filter(|name| covers(name))
            .map(|name| (self.unit_path(kind, &host.id, name), String::new()))
            .collect();
        let planned = doc.modules.iter().map(|m| &m.module);
        let deferred = doc.deferred.iter().map(|d| &d.module);
        inputs.extend(
            planned
                .chain(deferred)
                .filter(|name| covers(name))
                .filter_map(|name| {
                    let path = self.unit_path(kind, &host.id, name);
                    let digest = given.units.get(&path)?.on(&ctx, &given.known);
                    Some((path, digest.to_string()))
                }),
        );
        inputs
    }

    /// Forgets what a host applied when its agent, just connected, does not
    /// know of it: it was reinstalled, or its disk restored from a backup.
    /// An apply under way explains another revision.
    pub(super) fn check_applied(&mut self, c: &Connected) {
        let lost = match (&c.applied_revision, &c.known_revision) {
            (None, _) => true,
            (Some(has), Some(known)) => {
                has != known
                    && !self.live.iter().any(|live| {
                        live.find(&c.host)
                            .is_some_and(|hi| live.hosts[hi].state.in_flight())
                    })
            }
            (Some(_), None) => false,
        };
        let units: Vec<String> = self.applied.units(&c.host).map(str::to_owned).collect();
        let settled = units.iter().any(|unit| !self.applied.is(&c.host, unit, ""));
        if lost && settled {
            tracing::info!(buckle.host = %c.host, applied = ?c.applied_revision, known = ?c.known_revision, "the host is not on what it last applied; its next rollout plans all of it");
            for unit in units {
                self.applied.unsettle(&c.host, &unit);
            }
        }
    }

    /// Row `hi`'s Apply goes out: the units it changes may be anywhere from
    /// now on, so what they last applied no longer describes them. One that
    /// never applied here is a placement from now on, however it goes.
    pub(super) fn placements_applying(&mut self, ri: usize, hi: usize) {
        let row = &self.live[ri].hosts[hi];
        let (kind, target) = (row.runtime.kind, row.host.clone());
        let changed: Vec<String> = match (&row.runtime.planned, kind) {
            (_, TargetKind::Stack) => buckle_core::stacks::of_target(&target)
                .map_or_else(Vec::new, |name| vec![self.unit_path(kind, &target, name)]),
            (Some(planned), _) if !row.runtime.force_plan => planned
                .iter()
                .map(|unit| self.unit_path(kind, &target, unit))
                .collect(),
            (_, TargetKind::Workload) => vec![self.unit_path(kind, &target, &row.workload)],
            _ => self.applied.units(&target).map(str::to_owned).collect(),
        };
        let action = self.live[ri].record.runtime.action.is_some();
        for unit in changed {
            if self.applied.get(&target, &unit).is_some() {
                self.applied.unsettle(&target, &unit);
            } else if !action && unit.parse().is_ok_and(|u| self.live[ri].revision.has(&u)) {
                let row = &self.live[ri].hosts[hi];
                self.applied.put(PlacementRecord {
                    target: target.clone(),
                    unit,
                    inputs: String::new(),
                    revision: row.runtime.revision.clone(),
                    rollout: Some(self.live[ri].record.id.clone()),
                    at: None,
                });
            }
        }
    }

    /// Row `hi` as its units' placements have it: each one it covers, and
    /// what it says of it while that is more than what is known of the unit
    /// itself.
    pub(super) fn words_of(&self, ri: usize, hi: usize) -> Vec<((String, String), Option<Status>)> {
        let live = &self.live[ri];
        let row = &live.hosts[hi];
        let (kind, target) = (row.runtime.kind, row.host.clone());
        let mut units: BTreeSet<String> = match (kind, &row.runtime.units) {
            (TargetKind::Workload, _) => [row.workload.clone()].into(),
            (TargetKind::Stack, _) => buckle_core::stacks::of_target(&target)
                .map(str::to_owned)
                .into_iter()
                .collect(),
            (_, Some(units)) => units.iter().cloned().collect(),
            _ => self
                .applied
                .units(&target)
                .filter_map(|path| Some(path.split_once('/')?.1.to_owned()))
                .collect(),
        };
        // It has nothing to say of those its plan leaves as they are.
        let planned = match kind {
            TargetKind::Host | TargetKind::Cluster if !row.runtime.force_plan => {
                row.runtime.planned.as_ref()
            }
            _ => None,
        };
        units.extend(planned.into_iter().flatten().cloned());
        let of = planned.map_or(units.len(), BTreeSet::len);
        let action = live.record.runtime.action.is_some();
        let over = live.record.is_terminal() && !live.record.runtime.stragglers_open;
        let standing = {
            let mut row = row.clone();
            // They are of the whole row.
            if of > 1 {
                row.runtime.plan_changes = None;
                row.runtime.plan_removals = None;
            }
            view::host(&live.record, &row, &live.approvals).standing
        };
        let says = match row.state {
            HostPhase::Healthy | HostPhase::Skipped => false,
            _ if over => standing.state == State::Failed && !action,
            _ => true,
        };
        units
            .into_iter()
            .map(|unit| {
                // One unit's failure is not that of those beside it.
                let other = standing.state == State::Failed
                    && row
                        .runtime
                        .failed_module
                        .as_ref()
                        .is_some_and(|m| *m != unit);
                let left = planned.is_some_and(|planned| !planned.contains(&unit));
                let path = self.unit_path(kind, &target, &unit);
                // Nothing is to come of one that was never there and that
                // this does not bring.
                let there = self.applied.get(&target, &path).is_some()
                    || !action
                        && !row.runtime.removal
                        && path.parse().is_ok_and(|p| live.revision.has(&p));
                let word = (says && !other && !left && there).then(|| standing.clone());
                ((target.clone(), path), word)
            })
            .collect()
    }

    /// What the rows changed since the last checkpoint say of their
    /// placements, where it is not what was `said` before, or the placement
    /// is written (`applied`) as well.
    pub(super) fn words(
        &self,
        applied: &[((String, String), Option<PlacementRecord>)],
    ) -> Vec<((String, String), Option<Status>)> {
        // Where the rollout itself moved on, each of its rows may say
        // something else.
        let mut moved: HashSet<(&str, &str)> = HashSet::new();
        let fresh = self.live.iter().any(|live| live.fresh);
        for live in &self.live {
            let all = fresh || live.told != Some(live.stands());
            let rows = live.hosts.iter().enumerate();
            moved.extend(
                rows.filter(|(hi, _)| all || live.dirty_hosts.contains(hi))
                    .map(|(_, row)| (row.host.as_str(), row.workload.as_str())),
            );
        }
        if moved.is_empty() {
            return Vec::new();
        }
        // Of a unit in several rollouts, the newest under way has the say.
        type Said = ((bool, usize), Option<Status>);
        let mut words: BTreeMap<(String, String), Said> = BTreeMap::new();
        for (ri, live) in self.live.iter().enumerate() {
            let weight = (!live.record.is_terminal(), ri);
            for (hi, row) in live.hosts.iter().enumerate() {
                if !moved.contains(&(row.host.as_str(), row.workload.as_str())) {
                    continue;
                }
                for (key, word) in self.words_of(ri, hi) {
                    if words.get(&key).is_none_or(|(w, _)| *w <= weight) {
                        words.insert(key, (weight, word));
                    }
                }
            }
        }
        let written: BTreeSet<&(String, String)> = applied.iter().map(|(key, _)| key).collect();
        words
            .into_iter()
            .map(|(key, (_, word))| (key, word))
            .filter(|(key, word)| {
                fresh || written.contains(key) || self.said.get(key) != Some(word)
            })
            .collect()
    }

    /// Row `hi` is done, and its units are on what its plans gave them.
    pub(super) fn placements_applied(&mut self, ri: usize, hi: usize) {
        if self.live[ri].record.runtime.action.is_some() {
            return;
        }
        let at = self.now();
        let rollout = self.live[ri].record.id.clone();
        let row = &mut self.live[ri].hosts[hi];
        let inputs = std::mem::take(&mut row.runtime.inputs);
        let (kind, target, revision) = (
            row.runtime.kind,
            row.host.clone(),
            row.runtime.revision.clone(),
        );
        let covered = match kind {
            TargetKind::Workload => Some(vec![row.workload.clone()]),
            TargetKind::Host => row.runtime.units.clone(),
            TargetKind::Cluster | TargetKind::Stack => None,
        };
        // What it covered and has no more: removed, or not for this target.
        let covered: Vec<String> = match covered {
            Some(units) => units
                .iter()
                .map(|unit| self.unit_path(kind, &target, unit))
                .collect(),
            None => self.applied.units(&target).map(str::to_owned).collect(),
        };
        let mut removed = Vec::new();
        for unit in covered.iter().filter(|unit| !inputs.contains_key(*unit)) {
            // Suspended, it keeps all it has until it is resumed.
            match self.suspended(&target, unit) {
                true => self.applied.unsettle(&target, unit),
                false => removed.extend(self.applied.remove(&target, unit)),
            }
        }
        self.live[ri].hosts[hi].runtime.removed = removed;
        for (unit, inputs) in inputs {
            if inputs.is_empty() {
                let placed = self.applied.get(&target, &unit).is_some();
                self.applied.unsettle(&target, &unit);
                if placed || !self.suspended(&target, &unit) {
                    continue;
                }
            }
            let at = (!inputs.is_empty()).then_some(at);
            self.applied.put(PlacementRecord {
                target: target.clone(),
                unit,
                inputs,
                revision: revision.clone(),
                rollout: Some(rollout.clone()),
                at,
            });
        }
    }

    fn suspended(&self, target: &str, path: &str) -> bool {
        let unit = path.split_once('/').map_or(path, |(_, unit)| unit);
        self.paused.contains(&(target.to_owned(), unit.to_owned()))
    }

    /// Row `hi` goes back to the previous stable revision: what it applied
    /// describes its units no more, and what it removed comes back.
    pub(super) fn placements_rolling_back(&mut self, ri: usize, hi: usize) {
        let row = &mut self.live[ri].hosts[hi];
        let removed = std::mem::take(&mut row.runtime.removed);
        let (kind, target) = (row.runtime.kind, row.host.clone());
        let units: Vec<String> = match (kind, row.runtime.units.clone()) {
            (TargetKind::Workload, _) => {
                vec![self.unit_path(kind, &target, &self.live[ri].hosts[hi].workload)]
            }
            (TargetKind::Host, Some(units)) => units
                .iter()
                .map(|unit| self.unit_path(kind, &target, unit))
                .collect(),
            _ => self.applied.units(&target).map(str::to_owned).collect(),
        };
        let live = &self.live[ri].record;
        let (undone, previous) = (live.revision.clone(), live.runtime.previous_stable.clone());
        for unit in units {
            self.applied.unsettle(&target, &unit);
            if let Some(previous) = &previous {
                self.applied.revert(&target, &unit, &undone, previous);
            }
        }
        for record in removed {
            if self.applied.get(&target, &record.unit).is_none() {
                self.applied.put(PlacementRecord {
                    inputs: String::new(),
                    ..record
                });
            }
        }
    }

    /// The units of host row `hi` that its rollout leaves alone: they are on
    /// its revision as they are.
    pub(super) fn carried_units(&self, ri: usize, hi: usize) -> Vec<String> {
        let row = &self.live[ri].hosts[hi];
        let Some(units) = &row.runtime.units else {
            return Vec::new();
        };
        self.applied
            .units(&row.host)
            .filter_map(|path| path.strip_prefix("host/"))
            .filter(|unit| !units.iter().any(|u| u == unit))
            .map(str::to_owned)
            .collect()
    }
}
