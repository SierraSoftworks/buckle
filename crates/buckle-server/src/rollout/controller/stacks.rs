//! Terraform stacks in a rollout: which ones have something to apply, the
//! host that runs each, what one waits for beyond its `needs`, and what
//! becomes of one that leaves the repository.
//!
//! A stack's row moves like any other target's, with these differences:
//!
//! 1. it has a row only when something it is given changed since it last
//!    applied ([`LoadedStack::input_digest`]), or a stack it reads from has
//!    one; without one it is shown as done in its phase
//!    ([`SettledStack`](super::super::model::SettledStack));
//! 2. its messages travel through a host its runner selects, which holds
//!    its lease the way a steward holds a cluster's. The two take turns: a
//!    host applies nothing of its own while it runs a stack, and the other
//!    way round;
//! 3. an apply under way never moves to another host: the lease and the
//!    server's lock stay until its outcome is known;
//! 4. one that left the repository is destroyed by a row of its own, last,
//!    when it says so (`removal: destroy`), and is otherwise let go of once
//!    the rollout completes: its state is archived, its resources stay.
//!
//! [`LoadedStack::input_digest`]: buckle_core::engine::LoadedStack::input_digest

use super::super::model::{SettledStack, StackRow};
use super::*;
use crate::stacks::{Holder, StateError};
use buckle_core::model::Driver;
use buckle_core::stacks::{OutputRef, of_target};
use std::sync::Arc;

type Targets = [(crate::store::HostRecord, Arc<serde_json::Value>)];

/// The rows a rollout's freeze lays out for its stacks.
pub(super) struct StackRows {
    pub rows: Vec<RolloutHostRecord>,
    /// Stacks no phase selects.
    pub untargeted: Vec<String>,
    /// Stacks with nothing new to apply.
    pub settled: Vec<SettledStack>,
}

impl Controller {
    /// The rows of the stacks rollout `ri` has work for.
    pub(super) async fn stack_rows(
        &self,
        ri: usize,
        phases: &[buckle_core::model::PhasePolicy],
    ) -> StackRows {
        let live = &self.live[ri];
        let revision = &live.revision;
        let mut out = StackRows {
            rows: Vec::new(),
            untargeted: Vec::new(),
            settled: Vec::new(),
        };
        let mut selected = Vec::new();
        for stack in &revision.stacks {
            let ctx = buckle_core::engine::stack_context(revision, &stack.config);
            match crate::fleet::phase_for(&ctx, phases) {
                Some(phase) => selected.push((stack, phase)),
                None => out
                    .untargeted
                    .push(buckle_core::stacks::target(&stack.config.name)),
            }
        }
        // A repair is of what it was asked for, and of nothing else.
        if let Some(scope) = &live.record.runtime.repair {
            selected.retain(|(stack, _)| {
                let name = &stack.config.name;
                scope.covers(
                    &buckle_core::stacks::target(name),
                    &stack.config.path().to_string(),
                ) && self.applied_stack(name).is_some()
            });
            out.untargeted.retain(|target| scope.covers_target(target));
            let rows = selected
                .iter()
                .map(|(s, phase)| self.planned_row(ri, s, *phase, phases));
            out.rows = rows.collect();
            return out;
        }
        let mut going: BTreeSet<&str> = selected
            .iter()
            .filter(|(stack, _)| {
                let given = self.secrets.outputs.pick(&stack.reads());
                self.applied_stack(&stack.config.name)
                    .is_none_or(|applied| {
                        applied.inputs != stack.input_digest(revision, &given).as_str()
                    })
            })
            .map(|(stack, _)| stack.config.name.as_str())
            .collect();
        // What reads from a stack that applies may be given something new.
        loop {
            let more: Vec<&str> = selected
                .iter()
                .filter(|(stack, _)| {
                    !going.contains(stack.config.name.as_str())
                        && stack.reads().iter().any(|r| going.contains(&*r.stack))
                })
                .map(|(stack, _)| stack.config.name.as_str())
                .collect();
            if more.is_empty() {
                break;
            }
            going.extend(more);
        }
        for (stack, phase) in &selected {
            let name = &stack.config.name;
            if !going.contains(name.as_str()) {
                out.settled.push(SettledStack {
                    name: name.clone(),
                    phase_index: Some(*phase),
                });
                continue;
            }
            out.rows.push(self.planned_row(ri, stack, *phase, phases));
        }
        out.rows.extend(self.removal_rows(ri, phases).await);
        out
    }

    /// The row of `stack`, to be planned in `phases[phase]`.
    fn planned_row(
        &self,
        ri: usize,
        stack: &buckle_core::engine::LoadedStack,
        phase: usize,
        phases: &[buckle_core::model::PhasePolicy],
    ) -> RolloutHostRecord {
        let live = &self.live[ri];
        let target = buckle_core::stacks::target(&stack.config.name);
        let first = self
            .stacks
            .get(&target)
            .is_none_or(|known| known.applied.is_none());
        let runtime = HostRuntime {
            revision: live.record.revision.clone(),
            stack: Some(StackRow::new(&stack.config, &live.revision.fleet, first)),
            ..Default::default()
        };
        self.stack_row(ri, target, (phase, &phases[phase].name), runtime)
    }

    /// What becomes of stack `name` once it leaves the repository: what the
    /// revision it last applied says. Its row says what the stable revision
    /// does, which can be older than that while a rollout is under way.
    async fn removal_of(&self, name: &str, known: &KnownStack) -> buckle_api::StackRemoval {
        let Some(applied) = &known.applied else {
            return known.info.removal;
        };
        match self.revisions.load(applied).await {
            Ok(old) => old.stack(name).map_or(known.info.removal, |s| {
                crate::targets::stack_info(s, &old).removal
            }),
            Err(_) => known.info.removal,
        }
    }

    /// A row in the last phase for each stack that left the repository with
    /// `removal: destroy`: it goes by the revision the stack last applied,
    /// after the other removed stacks that needed it.
    async fn removal_rows(
        &self,
        ri: usize,
        phases: &[buckle_core::model::PhasePolicy],
    ) -> Vec<RolloutHostRecord> {
        let revision = &self.live[ri].revision;
        let Some((last, phase)) = phases.iter().enumerate().next_back() else {
            return Vec::new();
        };
        let mut gone = Vec::new();
        for (target, known) in &self.stacks {
            let (Some(name), Some(applied)) = (of_target(target), &known.applied) else {
                continue;
            };
            if revision.stack(name).is_some()
                || self.removal_of(name, known).await != buckle_api::StackRemoval::Destroy
            {
                continue;
            }
            match self.revisions.load(applied).await {
                Ok(old) if old.stack(name).is_some() => gone.push((target, name, applied, old)),
                Ok(_) => {
                    tracing::warn!(stack = %name, revision = %applied, "the revision a removed stack last applied does not have it; it is not destroyed by this rollout")
                }
                Err(error) => {
                    tracing::warn!(stack = %name, revision = %applied, %error, "the revision a removed stack last applied could not be loaded; it is not destroyed by this rollout")
                }
            }
        }
        gone.sort_by_key(|(target, ..)| *target);
        gone.iter()
            .filter_map(|(target, name, applied, old)| {
                let config = &old.stack(name)?.config;
                let after = gone
                    .iter()
                    .filter(|(_, other, _, theirs)| {
                        theirs.stack(other).is_some_and(|s| {
                            s.needs(theirs)
                                .iter()
                                .any(|n| n.on(Driver::Terraform) == Some(name))
                        })
                    })
                    .map(|(other, ..)| (*other).clone())
                    .collect();
                let runtime = HostRuntime {
                    revision: (*applied).clone(),
                    removal: true,
                    after,
                    stack: Some(StackRow::new(config, &old.fleet, false)),
                    ..Default::default()
                };
                Some(self.stack_row(ri, (*target).clone(), (last, &phase.name), runtime))
            })
            .collect()
    }

    fn stack_row(
        &self,
        ri: usize,
        target: String,
        (index, phase): (usize, &str),
        runtime: HostRuntime,
    ) -> RolloutHostRecord {
        let now = self.now();
        RolloutHostRecord {
            rollout: self.live[ri].record.id.clone(),
            host: target,
            workload: String::new(),
            phase: phase.to_owned(),
            wave: None,
            state: HostPhase::PlanPending,
            plan_digest: None,
            plan: None,
            result: None,
            health: None,
            created_at: now,
            updated_at: now,
            runtime: HostRuntime {
                phase_index: Some(index),
                kind: TargetKind::Stack,
                ..runtime
            },
        }
    }

    /// The stage input for stack row `hi`, and what its limits count: its
    /// runner's `parallel`, and itself.
    pub(super) fn stack_input(
        &self,
        ri: usize,
        hi: usize,
        targets: &Targets,
    ) -> (stages::StackInput, Vec<String>) {
        let revision = &self.live[ri].revision;
        let row = &self.live[ri].hosts[hi];
        // A removal has nothing left to need: it waits for everything (see
        // [`Controller::destroy_gate`]).
        let needs = match self.stack_of(ri, hi) {
            Some(stack) if !row.runtime.removal => stack.needs(revision),
            _ => Vec::new(),
        };
        let hosts = row.runtime.stack.as_ref().and_then(|s| {
            let hosts = crate::fleet::stored_trust(&s.hosts, &revision.fleet)?;
            Some((hosts, limits::runner(&s.runner)))
        });
        let (runner_hosts, limit) = match hosts {
            Some((hosts, limit)) => (
                targets
                    .iter()
                    .filter(|(h, _)| h.kind == TargetKind::Host && h.has_machine())
                    .filter(|(h, _)| {
                        crate::fleet::trust_context(h, &revision.fleet).matches(&hosts)
                    })
                    .map(|(h, _)| h.id.clone())
                    .collect(),
                Some(limit),
            ),
            None => (Vec::new(), None),
        };
        let unit = stages::StackInput {
            id: row.host.clone(),
            phase: row.runtime.phase_index.unwrap_or(usize::MAX),
            needs,
            runner_hosts,
        };
        (unit, limit.into_iter().chain([row.host.clone()]).collect())
    }

    /// The stack row `hi` applies, as the rollout's revision has it.
    fn stack_of(&self, ri: usize, hi: usize) -> Option<&buckle_core::engine::LoadedStack> {
        let live = &self.live[ri];
        live.revision.stack(of_target(&live.hosts[hi].host)?)
    }

    /// Whether row `hi` reads an output that no stack has published yet:
    /// its plan would fail on it.
    pub(super) fn awaits_outputs(&self, ri: usize, hi: usize) -> bool {
        let live = &self.live[ri];
        let row = &live.hosts[hi];
        if live.revision.stacks.is_empty() || row.runtime.removal {
            return false;
        }
        let reads: BTreeSet<OutputRef> = match row.runtime.kind {
            TargetKind::Host => {
                let step = row.runtime.current_step().modules;
                row.runtime
                    .runs
                    .iter()
                    .filter_map(|key| key.strip_prefix("module:"))
                    .filter(|m| step.as_ref().is_none_or(|s| s.iter().any(|x| x == m)))
                    .filter_map(|m| live.revision.module(m))
                    .flat_map(|m| m.reads())
                    .collect()
            }
            TargetKind::Cluster | TargetKind::Workload => row
                .runtime
                .runs
                .iter()
                .filter_map(|key| live.revision.workload(key.strip_prefix("workload:")?))
                .flat_map(|w| w.reads())
                .collect(),
            TargetKind::Stack => self.stack_of(ri, hi).map(|s| s.reads()).unwrap_or_default(),
        };
        reads.iter().any(|output| {
            self.secrets
                .outputs
                .stack(&output.stack)
                .is_none_or(|published| !published.outputs().contains(output))
        })
    }

    /// Whether row `hi`'s health before its run says anything: not for a
    /// stack that is not there yet, or is on its way out, nor for a plugin's
    /// unit that was never applied there. A plugin finds such a unit only by
    /// what it was applied with, and where the target had another driver
    /// before, the check would be asked of that one.
    pub(super) fn has_baseline(&self, ri: usize, hi: usize) -> bool {
        let live = &self.live[ri];
        let row = &live.hosts[hi];
        let r = &row.runtime;
        let declared = live.revision.fleet.fleet.clusters.get(&row.host);
        let outside = declared.is_some_and(|t| matches!(t.kind.into(), Driver::Outside(_)));
        if r.kind == TargetKind::Workload && !r.removal && outside {
            let unit = self.unit_path(r.kind, &row.host, &row.workload);
            return self.applied.get(&row.host, &unit).is_some();
        }
        r.stack.as_ref().is_none_or(|s| !s.first && !r.removal)
    }

    /// How long row `h` may stay applying without a result.
    pub(super) fn apply_timeout(&self, h: &RolloutHostRecord) -> chrono::Duration {
        match &h.runtime.stack {
            Some(stack) => chrono::Duration::seconds(stack.apply_seconds as i64),
            None => chrono::Duration::from_std(self.options.apply_timeout).unwrap_or_default(),
        }
    }

    /// What stack `name` last applied.
    pub(super) fn applied_stack(&self, name: &str) -> Option<&crate::store::PlacementRecord> {
        let unit = buckle_core::model::UnitId::new(Driver::Terraform, name);
        self.applied
            .get(&buckle_core::stacks::target(name), &unit.to_string())
            .filter(|applied| !applied.inputs.is_empty())
    }

    /// Row `hi` applied: what was removed is there no more.
    pub(super) fn removal_applied(&mut self, ri: usize, hi: usize) {
        let row = &self.live[ri].hosts[hi];
        if !row.runtime.removal {
            return;
        }
        if row.runtime.kind == TargetKind::Stack {
            self.destroyed.push(row.host.clone());
        } else if self.row_lock(row).is_some() {
            let unit = (row.host.clone(), row.workload.clone());
            self.let_go_dirty.push(unit.clone());
            self.let_go.push(unit);
        }
    }

    /// Archives the states of outside units that were removed, so that one
    /// that comes back does not start from what is there no more.
    pub(super) async fn archive_removed(&mut self) {
        let Some(states) = self.states.clone() else {
            for (target, unit) in std::mem::take(&mut self.let_go) {
                self.kept_let_go(&target, &unit);
            }
            return;
        };
        for (target, unit) in std::mem::take(&mut self.let_go) {
            let path = self.unit_path(TargetKind::Workload, &target, &unit);
            let back = self.live.iter().filter(|l| l.record.is_active()).any(|l| {
                let of = |h: &&RolloutHostRecord| h.host == target && h.workload == unit;
                l.hosts.iter().filter(of).any(|h| !h.runtime.removal)
            });
            let Some(key) = self.lock_key(&target, &unit) else {
                self.kept_let_go(&target, &unit);
                continue;
            };
            if back || self.applied.get(&target, &path).is_some() {
                self.kept_let_go(&target, &unit);
                continue;
            }
            let archived = match states.locked(&key).await {
                Ok(None) => states.archive(&key).await.map(|()| true),
                Ok(Some(_)) => Ok(false),
                Err(error) => Err(error),
            };
            if let Err(error) = &archived {
                tracing::warn!(buckle.target = %target, unit = %path, %error, "the state of a removed unit could not be archived; it is tried again later");
            }
            match archived {
                Ok(true) => self.kept_let_go(&target, &unit),
                _ => self.let_go.push((target, unit)),
            }
        }
    }

    /// `unit` on `target` is no longer to be let go of: its state is archived,
    /// or it came back.
    fn kept_let_go(&mut self, target: &str, unit: &str) {
        self.let_go_dirty.retain(|(t, u)| t != target || u != unit);
        self.pending_clear.push(let_go_key(target, unit));
    }

    /// Whether removed stack `hi` may be destroyed: it goes last, once every
    /// other target of the rollout is off what it used to be given.
    pub(super) fn destroy_gate(&self, ri: usize, hi: usize) -> Gate {
        let live = &self.live[ri];
        let row = &live.hosts[hi];
        let name = of_target(&row.host).unwrap_or(&row.host);
        // The placement that runs this server goes after everything, and so
        // does what needs it: neither can be waited for.
        let last = self
            .own_row(ri)
            .filter(|&own| !self.is_virtual(ri, own))
            .map(|own| self.behind(ri, own))
            .unwrap_or_default();
        let (mut pending, mut away, mut failed) = (Vec::new(), Vec::new(), Vec::new());
        for (i, other) in live.hosts.iter().enumerate() {
            let key = self.row_key(ri, i);
            if i == hi || last.contains(&key) {
                continue;
            }
            if other.runtime.kind == TargetKind::Stack
                && other.runtime.removal
                && !row.runtime.after.contains(&other.host)
            {
                continue;
            }
            match other.state {
                HostPhase::Healthy | HostPhase::Skipped => {}
                HostPhase::Failed if self.failure_tolerated(ri, i) => away.push(key),
                HostPhase::Failed | HostPhase::RollingBack | HostPhase::RolledBack => {
                    failed.push(key)
                }
                HostPhase::Missed => away.push(key),
                HostPhase::PlanPending | HostPhase::Planned
                    if self.offline_for_phase(ri, i) || self.held(ri, i) =>
                {
                    away.push(key)
                }
                _ => pending.push(key),
            }
        }
        if !failed.is_empty() {
            Gate::Blocked(format!(
                "{name} is destroyed last, and {} failed",
                some_of(&failed)
            ))
        } else if !pending.is_empty() {
            Gate::Wait(format!(
                "{name} is destroyed last: waiting for {}",
                some_of(&pending)
            ))
        } else if !away.is_empty() {
            Gate::Hold(format!(
                "{name} is destroyed last, and {} may still use it",
                some_of(&away)
            ))
        } else {
            Gate::Open
        }
    }

    /// What keeps row `hi` back on account of where stacks run: a host and
    /// the stacks it runs take turns, and a stack needs a host to run it.
    pub(super) fn runner_wait(&self, ri: usize, hi: usize) -> Option<Waiting> {
        let row = &self.live[ri].hosts[hi];
        let rows = || self.live.iter().flat_map(|l| &l.hosts);
        match row.runtime.kind {
            TargetKind::Host => {
                let stack = rows().find(|h| {
                    h.runtime.kind == TargetKind::Stack
                        && h.runtime.executor.as_deref() == Some(&*row.host)
                        && matches!(h.state, HostPhase::Baseline | HostPhase::Applying)
                })?;
                Some(Waiting {
                    kind: WaitKind::Limit,
                    reason: format!("{} is running {}", row.host, stack.host),
                })
            }
            TargetKind::Stack => {
                let Some(runner) = &row.runtime.executor else {
                    return Some(Waiting {
                        kind: WaitKind::Needs,
                        reason: self
                            .without_runner(ri, hi)
                            .unwrap_or_else(|| "waiting for a host to run it".to_owned()),
                    });
                };
                let busy = rows().any(|h| {
                    h.runtime.kind == TargetKind::Host
                        && h.host == *runner
                        && matches!(
                            h.state,
                            HostPhase::Baseline
                                | HostPhase::Draining
                                | HostPhase::Applying
                                | HostPhase::Rebooting
                                | HostPhase::RollingBack
                        )
                });
                busy.then(|| Waiting {
                    kind: WaitKind::Limit,
                    reason: format!("{runner}, which runs it, is applying its own changes"),
                })
            }
            TargetKind::Cluster | TargetKind::Workload => None,
        }
    }

    /// Why no host can run the stack of row `hi`; `None` when one can (or
    /// the row is no stack's).
    pub(super) fn without_runner(&self, ri: usize, hi: usize) -> Option<String> {
        self.no_runner.get(&self.live[ri].hosts[hi].host).cloned()
    }

    /// The runner of stack `target` and the hosts it selects: as the newest
    /// rollout still to finish the stack has them, else as `fleet` does,
    /// else as the repository last did.
    fn runner_of(
        &self,
        target: &str,
        fleet: &buckle_core::model::FleetConfig,
    ) -> Option<(String, buckle_core::Filter)> {
        let row = self
            .live
            .iter()
            .rev()
            .filter(|l| l.record.is_active() || l.record.runtime.stragglers_open)
            .flat_map(|l| &l.hosts)
            .find(|h| h.host == target && !h.state.finished())
            .and_then(|h| h.runtime.stack.as_ref());
        if let Some(row) = row {
            let hosts = crate::fleet::stored_trust(&row.hosts, fleet)?;
            return Some((row.runner.clone(), hosts));
        }
        let info = &self.stacks.get(target)?.info;
        let hosts = match fleet.fleet.runners.get(&info.runner) {
            Some(runner) => runner.served_by.clone()?,
            None => crate::fleet::stored_trust(&info.runner_hosts, fleet)?,
        };
        Some((info.runner.clone(), hosts))
    }

    /// The hosts that can run stack `target` now, by name: those its runner
    /// selects that are connected and have OpenTofu.
    pub(super) fn runners(
        &self,
        target: &str,
        fleet: &buckle_core::model::FleetConfig,
        targets: &Targets,
    ) -> Vec<String> {
        let Some((_, hosts)) = self.runner_of(target, fleet) else {
            return Vec::new();
        };
        let mut found: Vec<String> = crate::targets::runner_hosts(Some(&hosts), fleet, targets)
            .filter(|(h, facts)| self.runner_lacks(h, facts).is_none())
            .map(|(h, _)| h.id.clone())
            .collect();
        found.sort();
        found
    }

    /// Why no host can run stack `target` now.
    pub(super) fn why_no_runner(
        &self,
        target: &str,
        fleet: &buckle_core::model::FleetConfig,
        targets: &Targets,
    ) -> String {
        let Some((runner, hosts)) = self.runner_of(target, fleet) else {
            return "no host can run it: its runner is not declared".to_owned();
        };
        crate::targets::without_runner(&runner, &hosts, fleet, targets, |h, facts| {
            self.runner_lacks(h, facts)
        })
        .unwrap_or_else(|| "waiting for a host to run it".to_owned())
    }

    /// What keeps `host` from running a stack.
    fn runner_lacks(
        &self,
        host: &crate::store::HostRecord,
        facts: &serde_json::Value,
    ) -> Option<String> {
        if self.excluded.contains(&host.id) {
            return Some("is not active".to_owned());
        }
        crate::targets::runner_lacks(host, facts, self.connected(&host.id))
    }

    /// Whether an apply of stack `target` is under way.
    pub(super) fn applying_stack(&self, target: &str) -> bool {
        of_target(target).is_some()
            && self
                .live
                .iter()
                .flat_map(|l| &l.hosts)
                .any(|h| h.host == target && h.state == HostPhase::Applying)
    }

    /// Whether a rollout has yet to destroy stack `target` (as `revision`
    /// has it, when given).
    pub(super) fn destroying(&self, target: &str, revision: Option<&str>) -> bool {
        self.live
            .iter()
            .filter(|l| l.record.is_active() || l.record.runtime.stragglers_open)
            .flat_map(|l| &l.hosts)
            .any(|h| {
                h.host == target
                    && h.runtime.kind == TargetKind::Stack
                    && h.runtime.removal
                    && !h.state.finished()
                    && revision.is_none_or(|r| h.runtime.revision == r)
            })
    }

    /// Rollout `ri` was aborted: what its stacks are applying stops where it
    /// can, and those it was to destroy are watched again.
    pub(super) fn interrupt_stacks(&mut self, ri: usize, why: &str) {
        for hi in 0..self.live[ri].hosts.len() {
            let row = &self.live[ri].hosts[hi];
            if row.runtime.kind != TargetKind::Stack {
                continue;
            }
            let target = row.host.clone();
            if row.state == HostPhase::Applying
                && let Some(runner) = row.runtime.executor.clone()
                && self.connected(&runner)
            {
                self.outbox.push(Out::Msg(
                    runner,
                    Box::new(msg(server_message::Msg::Interrupt(pb::Interrupt {
                        target: target.clone(),
                        reason: why.to_owned(),
                    }))),
                ));
            }
            if row.runtime.removal {
                self.lease_resend.insert(target);
            }
        }
    }

    /// Rollout `ri` completed: the stacks it had nothing to apply to count
    /// as on its revision, and those its revision no longer has are let go
    /// of, unless they are still to be destroyed.
    pub(super) async fn settle_stacks(&mut self, ri: usize) {
        let revision = self.live[ri].record.revision.clone();
        for SettledStack { name, .. } in self.live[ri].record.runtime.settled_stacks.clone() {
            let target = buckle_core::stacks::target(&name);
            let Some(known) = self.stacks.get_mut(&target) else {
                continue;
            };
            if known.applied.is_none() || known.applied.as_ref() == Some(&revision) {
                continue;
            }
            known.applied = Some(revision.clone());
            let (id, applied) = (target.clone(), revision.clone());
            if let Err(error) = self
                .store
                .call(move |db| db.hosts().set_applied_revision(&id, &applied))
                .await
            {
                tracing::warn!(stack = %name, %error, "the revision an unchanged stack is on could not be recorded");
            }
            self.lease_resend.insert(target);
        }
        let gone: Vec<String> = self
            .stacks
            .keys()
            .filter(|target| {
                let name = of_target(target).unwrap_or(target);
                // One a newer revision brings back is not gone.
                self.live
                    .iter()
                    .filter(|l| l.record.id == self.live[ri].record.id || l.record.is_active())
                    .all(|l| l.revision.stack(name).is_none())
            })
            .cloned()
            .collect();
        for target in gone {
            let name = of_target(&target).unwrap_or(&target);
            let Some(known) = self.stacks.get(&target) else {
                continue;
            };
            let removal = self.removal_of(name, known).await;
            let kept = removal == buckle_api::StackRemoval::Keep || known.applied.is_none();
            if let Some(known) = self.stacks.get_mut(&target) {
                known.info.removal = removal;
            }
            if kept {
                self.retire_stack(&target).await;
            }
        }
    }

    /// Forgets stack `target`, which left the repository: its state is
    /// archived, its outputs and its target go. `false` when that has to
    /// wait: a run still holds it, or the state cannot be archived now.
    pub(super) async fn retire_stack(&mut self, target: &str) -> bool {
        let (Some(name), Some(known)) = (of_target(target), self.stacks.get(target)) else {
            return true;
        };
        let name = name.to_owned();
        let message = match (known.applied.is_some(), known.info.removal) {
            (false, _) => {
                format!("{name} left the repository before it ever applied; nothing is left of it")
            }
            (true, buckle_api::StackRemoval::Keep) => format!(
                "{name} left the repository: its state is archived, and its resources stay as they are"
            ),
            (true, buckle_api::StackRemoval::Destroy) => {
                format!("{name} left the repository: it is destroyed, and its state archived")
            }
        };
        if let Some(states) = &self.states {
            match states.locked(&name).await {
                Ok(None) => {}
                Ok(Some(lock)) => {
                    tracing::debug!(stack = %name, held_by = %lock.holder.host, "a removed stack is still locked; it is let go of later");
                    return false;
                }
                Err(error) => {
                    tracing::warn!(stack = %name, %error, "the lock of a removed stack could not be read; it is let go of later");
                    return false;
                }
            }
            if let Err(error) = states.archive(&name).await {
                tracing::warn!(stack = %name, %error, "the state of a removed stack could not be archived; it is let go of later");
                return false;
            }
        }
        let id = target.to_owned();
        if let Err(error) = self.store.call(move |db| db.hosts().delete(&id)).await {
            tracing::warn!(stack = %name, %error, "a removed stack's target could not be deleted; it is let go of later");
            return false;
        }
        self.secrets.outputs.remove(&name);
        self.set_steward(target, None, "controller", "the stack was removed");
        self.stewards_dirty.remove(target);
        self.stacks.remove(target);
        self.no_runner.remove(target);
        self.applied.forget(target);
        self.audit(
            "controller",
            "stack.removed",
            target,
            message,
            serde_json::json!({"stack": name}),
            None,
        );
        true
    }

    /// What the lock of `unit` on `target` goes by, where its driver may have
    /// one.
    fn lock_key(&self, target: &str, unit: &str) -> Option<String> {
        if let Some(stack) = of_target(target) {
            return Some(stack.to_owned());
        }
        let driver = self.cluster_driver(target);
        (matches!(driver, Driver::Outside(_)) && !unit.is_empty())
            .then(|| crate::stacks::key(&format!("{driver}/{unit}"), target))
    }

    /// Whether `plugin` has its driver for `target` lock a unit.
    async fn locks(&self, plugin: &str, target: &str) -> buckle_core::Result<bool> {
        if of_target(target).is_some() {
            return Ok(true);
        }
        let (plugin, driver) = (plugin.to_owned(), self.cluster_driver(target));
        let record = self.store.read(move |db| db.hosts().get(&plugin)).await?;
        Ok(record.is_some_and(|plugin| plugin.traits(driver).locks()))
    }

    /// Takes the lock of `unit` on `target` for the run that `apply` starts on
    /// `plugin`, where the target's driver has one.
    pub(super) async fn lock_for(
        &self,
        plugin: &str,
        target: &str,
        unit: &str,
        apply: &pb::Apply,
    ) -> Result<(), StateError> {
        let Some(name) = self.lock_key(target, unit) else {
            return Ok(());
        };
        if !self.locks(plugin, target).await? {
            return Ok(());
        }
        let states = self.states.as_ref().ok_or_else(|| {
            StateError::blocked(
                "The Buckle server has nowhere to keep the state of units.",
                &["Set `stacks.state` in server.yaml: a bucket, or `store: disk`."],
            )
        })?;
        let holder = Holder {
            host: plugin.to_owned(),
            run: apply.run_id.clone(),
        };
        let taken = states.lock(&name, &holder, "apply", &apply.revision, self.now());
        taken.await?;
        self.events.stack_changed(&name);
        Ok(())
    }

    fn row_lock(&self, row: &RolloutHostRecord) -> Option<String> {
        self.lock_key(&row.host, &row.workload)
    }

    /// The Apply of `run` was not sent: something else holds `target`.
    pub(super) fn lock_refused(&mut self, target: &str, run: &str, error: &StateError) {
        let row = self.live.iter().enumerate().find_map(|(ri, live)| {
            let same = |h: &RolloutHostRecord| {
                h.host == target && h.runtime.apply_run.as_deref() == Some(run)
            };
            Some((ri, live.hosts.iter().position(same)?))
        });
        let Some((ri, hi)) = row else { return };
        let report = buckle_core::error::ErrorReport::of(&error.error);
        let why = report.explained();
        let runtime = &mut self.live[ri].hosts[hi].runtime;
        runtime.applied = false;
        runtime.error = Some(why.clone());
        runtime.error_detail = Some(crate::views::error_view(&report));
        self.fail_host(ri, hi, &why);
    }

    /// Whether the Apply of row `hi` did something, on a target whose units
    /// have a state: running it once more could make everything twice.
    pub(super) async fn apply_began(&self, ri: usize, hi: usize) -> bool {
        let h = &self.live[ri].hosts[hi];
        let (Some(states), Some(unit)) = (&self.states, self.row_lock(h)) else {
            return false;
        };
        match states.locked(&unit).await {
            Ok(Some(lock)) if h.runtime.apply_run.as_ref() == Some(&lock.holder.run) => {
                states.began(&unit, &lock).await
            }
            Ok(_) => false,
            Err(_) => true,
        }
    }

    /// Leaves the lock of row `hi`'s run on `host` to an operator.
    pub(super) async fn keep_locked(&self, ri: usize, hi: usize, host: &str) {
        let h = &self.live[ri].hosts[hi];
        let (Some(states), Some(unit), Some(run)) =
            (&self.states, self.row_lock(h), h.runtime.apply_run.clone())
        else {
            return;
        };
        let holder = crate::stacks::Holder {
            host: host.to_owned(),
            run,
        };
        if let Err(error) = states.is_unsure(&unit, &holder).await {
            tracing::error!(buckle.unit = %unit, %error, "the lock of a run that was lost could not be kept");
        }
    }

    /// The plugin of `c` is back: ends the runs it holds locks for and knows
    /// nothing of, unless their Apply is sent to it again.
    pub(super) async fn end_lost_runs(&mut self, c: &Connected) {
        let (Some(states), Some(known), true) = (&self.states, &c.unreported_runs, c.new_session)
        else {
            return;
        };
        let mut runs = known.clone();
        let live = self.live.iter();
        let live = live.filter(|l| l.record.is_active() || l.record.runtime.stragglers_open);
        let rows = live.flat_map(|l| &l.hosts);
        runs.extend(
            rows.filter(|h| h.state == HostPhase::Applying)
                .filter_map(|h| h.runtime.apply_run.clone()),
        );
        match states.finish_lost(&c.host, &runs, self.now()).await {
            Ok(ended) => {
                for unit in ended {
                    tracing::info!(buckle.host = %c.host, buckle.unit = %unit, "its host knows nothing of this run any more");
                    self.events.stack_changed(&unit);
                }
            }
            Err(error) => {
                tracing::error!(buckle.host = %c.host, %error, "the locks of runs that were lost could not be released")
            }
        }
    }

    /// Hands stack `record`'s lease to `session`: the revision it is on, how
    /// often to look for drift, and when that is next due. `false` when the
    /// session is gone.
    pub(super) async fn send_stack_lease(
        &mut self,
        session: &str,
        record: &crate::store::HostRecord,
    ) -> bool {
        let target = record.id.as_str();
        // One about to be destroyed is not looked at for drift: its runner
        // knows it by the plan that destroys it.
        let mut applied = match self.destroying(target, None) {
            true => String::new(),
            false => record.applied_revision.clone().unwrap_or_default(),
        };
        if !applied.is_empty() {
            let stable = self.stable.as_deref() == Some(applied.as_str());
            let assign = self.assign_message(session, target, "", &applied, stable);
            match assign.await {
                Some(assign) => {
                    if !self.link.send(session, assign) {
                        return false;
                    }
                }
                None => applied.clear(),
            }
        }
        let every = record.stack.as_ref().map_or(0, |s| s.drift_seconds) as i64;
        // Leases come and go more often than that: the check is due an
        // interval after the stack was last known to match, whoever held it.
        let last = of_target(target)
            .and_then(|name| self.applied_stack(name))
            .and_then(|a| a.at)
            .max(record.drift_at);
        let now = self.now();
        let seconds = |seconds| prost_types::Duration { seconds, nanos: 0 };
        let drift_in = last.map(|at| {
            let due = at + chrono::Duration::seconds(every);
            seconds((due - now).num_seconds().max(0))
        });
        self.link.send(
            session,
            msg(server_message::Msg::Lease(pb::Lease {
                target: target.to_owned(),
                cluster: Some(runner_target(record)),
                applied_revision: applied,
                watch: Some(pb::Watch {
                    health: Some(seconds(HEALTH_SECONDS)),
                    drift: Some(seconds(every)),
                }),
                drift_in,
                units: Vec::new(),
            })),
        )
    }
}

/// How often a stack's checks are read between rollouts.
const HEALTH_SECONDS: i64 = 300;
