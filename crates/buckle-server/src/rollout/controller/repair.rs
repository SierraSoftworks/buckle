//! Repairs: a rollout of the stable revision over the units someone asked to
//! put back, whether or not their commit changed them.
//!
//! A repair differs from a commit's rollout in this:
//!
//! 1. it has a row for the units it was asked for, and for no others: it
//!    removes nothing, and what reads from a repaired stack is left alone;
//! 2. whether a plan waits for an operator is for the `drift.approval` of
//!    the units it changes alone;
//! 3. it promotes nothing, has no stragglers, and nothing to roll back to;
//! 4. one that waits gives way to the next commit ([`Controller::yield_repairs`]).
//!
//! A host's agent repairs what its units approve by itself, also while it is
//! offline. For a cluster's and a stack's units this server starts the
//! repair, at most once an hour for each.

use super::*;
use crate::store::HostRecord;
use buckle_api::RepairScope;
use buckle_core::model::{DriftPolicy, Driver, UnitId};
use buckle_core::stacks::of_target;

/// How long a unit repaired unasked is left alone if it drifts again:
/// something else may be changing it.
const AGAIN: chrono::TimeDelta = chrono::TimeDelta::hours(1);

/// What drift checks found that may be repaired unasked.
#[derive(Debug, Default)]
pub(super) struct Drifted {
    /// By target, the units that drifted and whether putting each back
    /// deletes something. Taken out once looked at: a unit that stays
    /// drifted is in the next report.
    targets: BTreeMap<String, BTreeMap<String, bool>>,
    /// When each unit was last repaired unasked.
    repaired: HashMap<(String, String), DateTime<Utc>>,
}

impl Drifted {
    /// A check of `target` (of its `unit` alone, when it names one) found
    /// `units`.
    pub fn found(&mut self, target: String, unit: Option<&str>, units: BTreeMap<String, bool>) {
        let known = self.targets.entry(target).or_default();
        known.retain(|name, _| unit.is_some_and(|u| u != name));
        known.extend(units);
    }
}

impl Controller {
    /// Whether unit `path` of `record` is as the stable `revision` has it,
    /// drift aside.
    fn on_stable(
        &self,
        given: &placements::Given,
        revision: &Revision,
        record: &HostRecord,
        facts: &Arc<serde_json::Value>,
        path: &str,
    ) -> bool {
        record.revision() == Some(revision.id.0.as_str()) || {
            let ctx = given.context(record, facts, revision);
            record.kind != TargetKind::Host
                && !self.has_work(given, &record.id, path, &ctx, &BTreeSet::new())
        }
    }

    /// Whether a repair of `scope` has work on host or cluster `record`, on
    /// its `unit` where it is a cluster's.
    pub(super) fn repairs(
        &self,
        given: &placements::Given,
        revision: &Revision,
        scope: &RepairScope,
        (record, facts): (&HostRecord, &Arc<serde_json::Value>),
        unit: Option<&str>,
    ) -> bool {
        let path = unit
            .and_then(|unit| revision.workload(unit))
            .map_or_else(String::new, |w| w.config.path().to_string());
        let covered = match unit {
            Some(_) => scope.covers(&record.id, &path),
            None => {
                scope.covers_target(&record.id)
                    && self
                        .repaired_units(scope, &record.id)
                        .is_none_or(|units| !units.is_empty())
            }
        };
        covered && self.on_stable(given, revision, record, facts, &path)
    }

    /// The names of the units that a repair of `scope` is of on host
    /// `target`; `None` for all it has.
    pub(super) fn repaired_units(&self, scope: &RepairScope, target: &str) -> Option<Vec<String>> {
        if scope.units.is_empty() {
            return None;
        }
        if scope.target.is_some() {
            return Some(scope.units.clone());
        }
        let there = self.applied.units(target);
        let there = there.filter(|path| scope.covers(target, path));
        let names = there.filter_map(|path| Some(path.strip_prefix("host/")?.to_owned()));
        Some(names.collect())
    }

    /// Starts a repair (see [`Command::Repair`]): refused while another
    /// rollout is under way, and for a unit or a target it could do nothing
    /// for.
    pub(super) async fn repair(
        &mut self,
        actor: &str,
        mut scope: RepairScope,
        note: &str,
    ) -> Result<String, CommandError> {
        self.nothing_under_way(&["Repair it once that has finished, or abort it."])?;
        let stable = self.stable.clone().ok_or_else(|| {
            CommandError::conflict(
                "There is no stable revision yet, so there is nothing to put back.",
                &["Roll out a revision first."],
            )
        })?;
        let rev = self
            .revisions
            .load(&stable)
            .await
            .map_err(CommandError::internal)?;
        self.check_scope(&rev, &mut scope).await?;

        let now = self.now();
        let id = self.new_rollout_id().await?;
        let ri = self.open_rollout(
            RolloutRecord {
                id: id.clone(),
                revision: stable,
                state: RolloutState::Detected,
                policy: rev.fleet.rollout.clone(),
                started_at: now,
                finished_at: None,
                triggered_by: actor.to_owned(),
                runtime: RolloutRuntime {
                    note: note.to_owned(),
                    revision_message: format!("Repair {scope}"),
                    repair: Some(scope.clone()),
                    ..Default::default()
                },
            },
            rev,
        );
        let message = match note {
            "" => format!("repair of {scope} created by {actor}"),
            note => format!("repair of {scope} created by {actor}: {note}"),
        };
        self.command_audit(
            actor,
            "rollout.detected",
            ri,
            message,
            serde_json::json!({"repair": scope, "note": note}),
        );
        self.freeze(ri, None)
            .await
            .map_err(CommandError::internal)?;
        Ok(id)
    }

    /// Refuses a `scope` that names what is not there, or is not on the
    /// stable revision `rev`. Units given by their path are named in it
    /// afterwards.
    async fn check_scope(
        &mut self,
        rev: &Arc<Revision>,
        scope: &mut RepairScope,
    ) -> Result<(), CommandError> {
        let Some(target) = &scope.target else {
            return match scope.units.is_empty() {
                true => Ok(()),
                false => self.check_units(rev, scope).await,
            };
        };
        let targets = self
            .load_targets(Some(rev.clone()))
            .await
            .map_err(CommandError::internal)?;
        let stack = of_target(target);
        let id = target.clone();
        let record = match targets.into_iter().find(|(h, _)| h.id == *target) {
            Some(found) => Some(found),
            None => self
                .store
                .call(move |db| {
                    let found = db.hosts().target(&id)?;
                    Ok(found.map(|h| (h, Default::default())))
                })
                .await
                .map_err(CommandError::internal)?,
        };
        let (record, facts) =
            record.ok_or_else(|| CommandError::not_found(format!("No target '{target}'.")))?;
        if record.status != HostStatus::Active {
            return Err(CommandError::conflict(
                format!("{target} is paused or not approved yet, so nothing is applied to it."),
                &["Resume or approve it first."],
            ));
        }
        if record.kind == TargetKind::Host && !self.connected(target) {
            return Err(CommandError::conflict(
                format!("{target} is offline."),
                &["Repair it once its agent reconnects."],
            ));
        }
        let ctx = crate::fleet::record_context(&record, &facts, &rev.fleet);
        let of_driver = |driver, names: Vec<String>| {
            names
                .into_iter()
                .map(|name| (UnitId::new(driver, &name).to_string(), name))
                .collect::<Vec<_>>()
        };
        let mut there: Vec<(String, String)> = match (record.kind, stack) {
            (_, Some(name)) => of_driver(
                Driver::Terraform,
                rev.stack(name)
                    .map(|s| s.config.name.clone())
                    .into_iter()
                    .collect(),
            ),
            (TargetKind::Host, _) => of_driver(
                Driver::Host,
                crate::views::selected_modules(rev, None, Some((&record, &facts))),
            ),
            _ => buckle_core::engine::selected_workloads(rev, &ctx)
                .iter()
                .map(|w| (w.config.path().to_string(), w.config.name.clone()))
                .collect(),
        };
        if record.kind == TargetKind::Host && stack.is_none() {
            // What a label took away since is still there, and drift.
            let left: Vec<_> = self
                .applied
                .units(target)
                .filter(|path| there.iter().all(|(known, _)| known != path))
                .filter_map(|path| Some((path.to_owned(), path.split_once('/')?.1.to_owned())))
                .collect();
            there.extend(left);
        }
        for unit in &mut scope.units {
            if let Some((_, name)) = there.iter().find(|(path, _)| path == unit) {
                *unit = name.clone();
            }
        }
        let mut seen = BTreeSet::new();
        scope.units.retain(|unit| seen.insert(unit.clone()));
        let scope = &*scope;
        let there: Vec<String> = there.into_iter().map(|(_, name)| name).collect();
        if let Some(unit) = scope.units.iter().find(|u| !there.contains(u)) {
            return Err(CommandError::not_found(format!(
                "The stable revision has no unit '{unit}' on {target}."
            )));
        }
        if let Some(unit) = scope
            .units
            .iter()
            .find(|u| self.paused.contains(&(target.clone(), (*u).clone())))
        {
            return Err(CommandError::conflict(
                format!("{unit} is suspended on {target}."),
                &["Resume it: that also brings it up to date."],
            ));
        }
        let given = self.given(rev).await;
        let named = match scope.units.is_empty() {
            true => &there,
            false => &scope.units,
        };
        let on_stable = named.iter().any(|unit| {
            let path = match (record.kind, stack) {
                (_, Some(name)) => UnitId::new(Driver::Terraform, name).to_string(),
                (TargetKind::Host, _) => String::new(),
                _ => rev
                    .workload(unit)
                    .map_or_else(String::new, |w| w.config.path().to_string()),
            };
            match stack {
                Some(name) => {
                    record.revision() == Some(rev.id.0.as_str())
                        || self.applied_stack(name).is_some()
                }
                None => self.on_stable(&given, rev, &record, &facts, &path),
            }
        });
        if !on_stable {
            return Err(CommandError::conflict(
                format!(
                    "{target} is not on the stable revision {}, so what is there is not drift.",
                    short(&rev.id.0)
                ),
                &["Start a rollout of the stable revision to bring it there."],
            ));
        }
        Ok(())
    }

    /// Refuses the units of a `scope` without a target that are not in `rev`,
    /// and one that no target has as `rev` does.
    async fn check_units(
        &mut self,
        rev: &Arc<Revision>,
        scope: &RepairScope,
    ) -> Result<(), CommandError> {
        for unit in &scope.units {
            let path: UnitId = unit.parse().map_err(|_| {
                CommandError::invalid(
                    format!("'{unit}' is not the path of a unit."),
                    &["Name the target it is on, or the unit by its path, such as host/web."],
                )
            })?;
            if !rev.has(&path) {
                return Err(CommandError::not_found(format!(
                    "The stable revision has no unit '{unit}'."
                )));
            }
        }
        let targets = self
            .load_targets(Some(rev.clone()))
            .await
            .map_err(CommandError::internal)?;
        let given = self.given(rev).await;
        let free = |target: &str, path: &str| {
            let name = path.split_once('/').map_or(path, |(_, name)| name);
            !self.paused.contains(&(target.to_owned(), name.to_owned()))
        };
        let stacks = self.stacks.keys().any(|target| {
            let mut units = self.applied.units(target);
            units.any(|path| scope.covers(target, path))
        });
        let found = stacks
            || targets.iter().any(|(record, facts)| {
                record.status == HostStatus::Active
                    && (record.kind != TargetKind::Host || self.connected(&record.id))
                    && self.applied.units(&record.id).any(|path| {
                        scope.covers(&record.id, path)
                            && free(&record.id, path)
                            && self.on_stable(&given, rev, record, facts, path)
                    })
            });
        match found {
            true => Ok(()),
            false => Err(CommandError::conflict(
                format!("{scope} is on no target that could be repaired now.",),
                &[
                    "A target has to be connected, not paused, and on the stable revision, and the unit not suspended there.",
                ],
            )),
        }
    }

    /// What a repair's row waits for: an operator, unless every unit that
    /// `plan` changes approves its own repair (`drift.approval`).
    pub(super) fn repair_approval(
        &self,
        ri: usize,
        hi: usize,
        plan: &PlanResult,
    ) -> ApprovalPolicy {
        let live = &self.live[ri];
        let kind = live.hosts[hi].runtime.kind;
        let Ok(plan) = serde_json::from_slice::<buckle_core::plan::Plan>(&plan.plan_json) else {
            return ApprovalPolicy::Required;
        };
        let approved = plan.changed_units().into_iter().all(|(unit, destructive)| {
            drift_policy(&live.revision, kind, unit).approves(destructive)
        });
        match approved {
            true => ApprovalPolicy::Auto,
            false => ApprovalPolicy::Required,
        }
    }

    /// A commit is about to roll out: ends the repairs that wait for
    /// something (an approval, an operator, a target), as they would hold
    /// it up. One that is applying finishes first.
    pub(super) fn yield_repairs(&mut self, newer: &str) {
        for ri in 0..self.live.len() {
            let live = &self.live[ri];
            let waits = live.record.is_active()
                && live.record.runtime.repair.is_some()
                && !live.hosts.iter().any(|h| h.state.in_flight());
            if waits {
                self.live[ri].record.runtime.superseded_by = Some(newer.to_owned());
                self.finish(
                    ri,
                    RolloutState::Aborted,
                    "controller",
                    &format!("superseded by {newer}; what it has not put back stays as it is"),
                );
            }
        }
    }

    /// Starts a repair of what drifted on a cluster or a stack and approves
    /// its own repair, once nothing else is under way. Returns whether one
    /// started.
    pub(super) async fn repair_unasked(&mut self) -> bool {
        while !self.drifted.targets.is_empty()
            && self.nothing_under_way(&[]).is_ok()
            && let Some(stable) = self.stable.clone()
            && let Some((target, units)) = self.drifted.targets.pop_first()
        {
            let Ok(revision) = self.revisions.load(&stable).await else {
                continue;
            };
            let now = self.now();
            self.drifted.repaired.retain(|_, at| now - *at < AGAIN);
            let kind = match of_target(&target) {
                Some(_) => TargetKind::Stack,
                None => TargetKind::Workload,
            };
            let units: Vec<String> = units
                .into_iter()
                .filter(|(unit, destructive)| {
                    let key = (target.clone(), unit.clone());
                    drift_policy(&revision, kind, unit).approves(*destructive)
                        && !self.drifted.repaired.contains_key(&key)
                        && !self.paused.contains(&key)
                })
                .map(|(unit, _)| unit)
                .collect();
            if units.is_empty() {
                continue;
            }
            for unit in &units {
                let key = (target.clone(), unit.clone());
                self.drifted.repaired.insert(key, now);
            }
            let scope = RepairScope {
                target: Some(target),
                units,
            };
            match self.repair("controller", scope.clone(), "").await {
                Ok(_) => return true,
                Err(error) => {
                    tracing::warn!(%scope, %error, "drift that approves its own repair could not be repaired");
                }
            }
        }
        false
    }
}

/// What a repair of `unit` takes, by its own `drift.approval`.
fn drift_policy(revision: &Revision, kind: TargetKind, unit: &str) -> ApprovalPolicy {
    let policy = match kind {
        TargetKind::Host => revision.module(unit).and_then(|u| u.config.drift.as_ref()),
        TargetKind::Cluster | TargetKind::Workload => revision
            .workload(unit)
            .and_then(|u| u.config.drift.as_ref()),
        TargetKind::Stack => revision.stack(unit).and_then(|u| u.config.drift.as_ref()),
    };
    DriftPolicy::approval_of(policy)
}
