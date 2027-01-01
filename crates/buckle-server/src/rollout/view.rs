//! Converts persisted rollout records into the `buckle-api` DTOs the UI reads.

use super::model::{HostPhase, HostRuntime, PhaseRuntime, RolloutHostRecord, RolloutRecord};
use crate::store::{ApprovalRecord, Db, PlanDoc, Progress};
use buckle_api::RolloutNodeState as NodeState;
use buckle_api::{
    AuditEntry, PlanGroup, RolloutDetail, RolloutEvent, RolloutHost, RolloutPhase, RolloutSummary,
    Stands, State, Status, TargetKind,
};
use buckle_core::model::{ApprovalPolicy, Parallelism};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

pub(crate) fn parallel_str(p: Parallelism) -> String {
    match p {
        Parallelism::Count(n) => n.to_string(),
        Parallelism::Percent(p) => format!("{p}%"),
    }
}

pub(crate) fn approval_str(a: ApprovalPolicy) -> String {
    match a {
        ApprovalPolicy::Auto => "auto",
        ApprovalPolicy::Required => "required",
        ApprovalPolicy::IfDestructive => "if_destructive",
    }
    .into()
}

/// Whether the host's current plan needs an approval it does not have.
pub fn needs_approval(
    phase: Option<&PhaseRuntime>,
    host: &RolloutHostRecord,
    approvals: &[ApprovalRecord],
) -> bool {
    // A target held at its baseline waits for an approval of its failing
    // checks as its starting state, whatever the phase's policy.
    if host.state == HostPhase::Held && host.runtime.held_at_baseline {
        return true;
    }
    let Some(phase) = phase else { return false };
    let policy = match &host.runtime.stack {
        _ if host.runtime.repair => match super::limits::unchanged(host) {
            true => ApprovalPolicy::Auto,
            false => host.runtime.unit_approval,
        },
        // A plan that changes nothing asks only where the phase always does.
        Some(_) if super::limits::unchanged(host) => match phase.approval {
            ApprovalPolicy::Required => ApprovalPolicy::Required,
            _ => ApprovalPolicy::Auto,
        },
        Some(stack) if stack.first || host.runtime.removal => ApprovalPolicy::Required,
        Some(stack) => stack.approval.in_phase(phase.approval),
        None => phase.approval.stricter(host.runtime.unit_approval),
    };
    let required = match policy {
        ApprovalPolicy::Auto => false,
        ApprovalPolicy::Required => true,
        // A deferred module's plan is only known at apply time, so it may
        // turn out destructive: the plan is reviewed as if it were.
        ApprovalPolicy::IfDestructive => {
            host.runtime.destructive || !host.runtime.deferred_modules.is_empty()
        }
    };
    if !required {
        return false;
    }
    let Some(digest) = &host.plan_digest else {
        return false;
    };
    let intent = host.runtime.approval_digest.as_deref();
    !approvals.iter().any(|a| {
        a.phase == phase.name
            && (a.plan_digests.iter().any(|d| d == digest)
                || intent.is_some_and(|i| a.approval_digests.iter().any(|d| d == i)))
    })
}

/// The phases before phase `index` that have not finished: until they have,
/// its plans can be looked at but not approved.
pub fn unfinished_before(record: &RolloutRecord, index: usize) -> Vec<&str> {
    let before = record.runtime.phases.iter().take(index);
    before
        .filter(|p| {
            !matches!(
                p.state,
                buckle_api::PhaseState::Done | buckle_api::PhaseState::Skipped
            )
        })
        .map(|p| p.name.as_str())
        .collect()
}

/// The plan documents a set of rows name, as the UI reads them. Rows are
/// read without their plans, which only what shows them needs.
#[derive(Debug, Default)]
pub struct PlanViews(HashMap<String, Arc<buckle_api::PlanView>>);

impl PlanViews {
    /// The plans of `hosts`: their current ones, and those they applied in
    /// earlier attempts and steps.
    pub fn of(db: &Db<'_>, hosts: &[RolloutHostRecord]) -> buckle_core::Result<Self> {
        let mut out = HashMap::new();
        for h in hosts {
            let earlier = h.runtime.earlier.iter().filter_map(|a| a.plan.as_ref());
            for doc in h.plan.iter().chain(earlier) {
                if !out.contains_key(doc.id())
                    && let Some(view) = db.plans().view(doc)?
                {
                    out.insert(doc.id().to_owned(), view);
                }
            }
        }
        Ok(Self(out))
    }

    pub fn get(&self, doc: Option<&PlanDoc>) -> Option<&buckle_api::PlanView> {
        self.0.get(doc?.id()).map(Arc::as_ref)
    }
}

/// The host row as the UI sees it, less what the rollout changed on it in
/// all ([`total`]), which takes its plans.
pub fn host(
    record: &RolloutRecord,
    h: &RolloutHostRecord,
    approvals: &[ApprovalRecord],
) -> RolloutHost {
    let phase = h
        .runtime
        .phase_index
        .and_then(|i| record.runtime.phases.get(i));
    let waiting = matches!(h.state, HostPhase::Planned | HostPhase::Held);
    let mut row = RolloutHost {
        host: h.host.clone(),
        workload: (!h.workload.is_empty()).then(|| h.workload.clone()),
        phase: h.phase.clone(),
        wave: h.wave,
        state: h.state.api(),
        standing: Default::default(),
        plan_digest: h.plan_digest.clone(),
        plan_changes: h.runtime.plan_changes,
        plan_removals: h.runtime.plan_removals,
        failed_module: h.runtime.failed_module.clone(),
        failed_checks: h.runtime.failed_checks.clone(),
        waived_checks: h.runtime.waived_checks.clone(),
        baseline_failing: h.runtime.baseline_failing.clone(),
        error: h.runtime.error.clone(),
        updated_at: h.updated_at,
        bake_until: h.runtime.bake_until,
        needs_approval: waiting && needs_approval(phase, h, approvals),
        needs_attention: h.runtime.needs_attention,
        error_detail: h.runtime.error_detail.clone(),
        run_id: None,
        reboot: h
            .runtime
            .reboot
            .as_ref()
            .map(super::model::RebootWait::view),
        kind: h.runtime.kind,
        step: h.runtime.stage,
        executor: h.runtime.executor.clone(),
        bake: h.runtime.bake.clone(),
        preview: h.runtime.preview && h.plan_digest.is_some(),
        drifted_from: h.runtime.drifted_from.clone(),
        removal: h.runtime.removal,
        earlier: h
            .runtime
            .earlier
            .iter()
            .map(|a| buckle_api::RolloutAttempt {
                attempt: a.attempt,
                step: a.stage,
                digest: a.digest.clone(),
                changes: a.changes,
                removals: a.removals,
                state: a.state.api(),
                error: a.error.clone(),
                at: a.at,
                run_id: None,
            })
            .collect(),
        total: None,
        waiting: h
            .runtime
            .waiting
            .as_ref()
            .filter(|_| matches!(h.state, HostPhase::PlanPending | HostPhase::Planned))
            .map(|w| buckle_api::RolloutWait {
                kind: w.kind.api(),
                reason: w.reason.clone(),
            }),
        nodes: h.runtime.nodes.iter().map(|n| n.view()).collect(),
    }
    .stand();
    if let Some(standing) = finer(record, h, &row) {
        row.standing = standing;
    }
    row
}

/// How row `h` stands, where the record says more than `row` does.
fn finer(record: &RolloutRecord, h: &RolloutHostRecord, row: &RolloutHost) -> Option<Status> {
    let action = record.runtime.action.as_ref().map(|a| &a.label);
    let over = record.is_terminal() && !record.runtime.stragglers_open;
    let nodes = &h.runtime.nodes;
    let returning = nodes.iter().any(|n| n.state == NodeState::Undraining);
    let first = match h.runtime.phase_index {
        Some(i) if row.needs_approval => unfinished_before(record, i),
        _ => Vec::new(),
    };
    Some(match (h.state, action) {
        (
            HostPhase::PlanPending
            | HostPhase::Planned
            | HostPhase::Held
            | HostPhase::Baseline
            | HostPhase::Missed,
            _,
        ) if over => match h.runtime.earlier.last() {
            None => Status::new(State::Off, "Never started, the rollout ended first"),
            // It waited for its next attempt or step.
            Some(last) => Status::new(
                match last.state {
                    HostPhase::Failed => State::Failed,
                    _ => State::Off,
                },
                "Stopped part way, the rollout ended first",
            ),
        },
        // What it was doing is not followed any further.
        (HostPhase::Draining | HostPhase::Applying | HostPhase::Rebooting, _)
            if over && !returning =>
        {
            Status::new(State::Off, "Was being changed when the rollout ended")
        }
        (HostPhase::Baking | HostPhase::Undraining, _) if over && !returning => Status::new(
            State::Off,
            "Applied, the rollout ended before its checks did",
        ),
        // Nobody can approve it yet.
        (HostPhase::Planned, _) if !first.is_empty() && row.standing.state == State::NeedsYou => {
            let what = match action {
                Some(label) => format!("{label} to approve"),
                None => row.standing.message.clone(),
            };
            let have = if first.len() == 1 { "has" } else { "have" };
            let when = format!("once {} {have} finished", first.join(", "));
            Status::new(State::Waiting, format!("{what} {when}"))
        }
        (HostPhase::Baseline, _) => {
            Status::new(State::Working, "Checking its health before it changes")
        }
        (HostPhase::RollingBack, _) => Status::new(State::Working, "Rolling back"),
        (HostPhase::Missed, _) if row.error.is_none() => {
            Status::new(State::Waiting, "Missed its phase, follows once it can")
        }
        (HostPhase::Planned, Some(label)) if row.needs_approval => {
            Status::new(State::NeedsYou, format!("{label} to approve"))
        }
        (HostPhase::Applying, Some(label)) => {
            Status::new(State::Working, format!("Running {label}"))
        }
        (HostPhase::Healthy, Some(label)) => Status::new(State::Ok, format!("Ran {label}")),
        _ => return None,
    })
}

/// Row `h`'s plan as the rollout's record of it: its current plan with what
/// its earlier attempts and steps of the same revision applied folded in
/// ([`buckle_api::PlanView::absorb`]), so that a retry, which plans only
/// what is left, does not hide what the rollout already changed. The
/// current plan alone stays what approvals and plan groups bind.
pub fn rollout_plan<'a>(
    h: &RolloutHostRecord,
    plans: &'a PlanViews,
) -> Option<Cow<'a, buckle_api::PlanView>> {
    let mut out = plans.get(h.plan.as_ref()).map(Cow::Borrowed);
    let earlier = h.runtime.earlier.iter();
    for earlier in earlier.filter_map(|a| plans.get(a.plan.as_ref())) {
        match &mut out {
            Some(p) if p.revision == earlier.revision => p.to_mut().absorb(earlier),
            Some(_) => {}
            None => out = Some(Cow::Borrowed(earlier)),
        }
    }
    // A repair is all drift: marking each of its steps would say nothing.
    if let Some(plan) = &mut out
        && !h.runtime.drifted.is_empty()
        && !h.runtime.repair
    {
        for module in &mut plan.to_mut().modules {
            for step in module.steps.iter_mut().filter(|s| s.is_change()) {
                step.drifted =
                    h.runtime.drifted.iter().any(|d| {
                        d.module == module.module && d.kind == step.kind && d.key == step.key
                    });
            }
        }
    }
    out
}

/// What the rollout changed on row `h` over all its attempts and steps;
/// `None` for a row with one plan, whose own counts say it.
pub fn total(h: &RolloutHostRecord, plans: &PlanViews) -> Option<buckle_api::ChangeCounts> {
    if h.runtime.earlier.is_empty() {
        return None;
    }
    rollout_plan(h, plans).map(|p| buckle_api::ChangeCounts::of_plan(&p))
}

/// The stacks `record` has nothing to apply to, as targets of phase `index`
/// that were done from the start: they have no row of their own.
fn settled(record: &RolloutRecord, index: usize) -> Vec<RolloutHost> {
    let Some(phase) = record.runtime.phases.get(index) else {
        return Vec::new();
    };
    record
        .runtime
        .settled_stacks
        .iter()
        .filter(|s| s.phase_index == Some(index))
        .map(|stack| {
            let row = RolloutHostRecord {
                rollout: record.id.clone(),
                host: buckle_core::stacks::target(&stack.name),
                workload: String::new(),
                phase: phase.name.clone(),
                wave: None,
                state: HostPhase::Healthy,
                plan_digest: None,
                plan: None,
                result: None,
                health: None,
                created_at: record.started_at,
                updated_at: record.started_at,
                runtime: HostRuntime {
                    phase_index: Some(index),
                    kind: TargetKind::Stack,
                    plan_changes: Some(0),
                    plan_removals: Some(0),
                    ..Default::default()
                },
            };
            host(record, &row, &[])
        })
        .collect()
}

/// The rollout summary. The stacks it has nothing to apply to count as
/// done, like any other target it does not change.
pub fn summary(record: &RolloutRecord, progress: Progress) -> RolloutSummary {
    let settled = record
        .runtime
        .settled_stacks
        .iter()
        .filter(|s| s.phase_index.is_some())
        .count() as u32;
    let mut summary = RolloutSummary {
        id: record.id.clone(),
        name: buckle_api::rollout_name(&record.id),
        revision: record.revision.clone(),
        revision_message: record.runtime.revision_message.clone(),
        state: record.state,
        standing: Default::default(),
        started_at: record.started_at,
        finished_at: record.finished_at,
        triggered_by: record.triggered_by.clone(),
        hosts_total: progress.total + settled,
        hosts_done: progress.done + settled,
        hosts_failed: progress.failed,
        current_phase: record
            .runtime
            .phases
            .get(record.runtime.current_phase)
            .map(|p| p.name.clone()),
        pause_reason: record.runtime.pause.as_ref().map(|p| p.reason.clone()),
        end_reason: record.runtime.end_reason.clone(),
        superseded_by: record.runtime.superseded_by.clone(),
        trace_id: record.runtime.trace_id.clone(),
        trace_url: None,
        action: record
            .runtime
            .action
            .as_ref()
            .map(|a| buckle_api::RolloutActionInfo {
                module: a.module.clone(),
                action: a.action.clone(),
                label: a.label.clone(),
                selector: a.selector.clone(),
                instances: a.instances,
                schedule: a.schedule.clone(),
            }),
        changes: None,
        repair: record.runtime.repair.clone(),
    }
    .stand();
    if record.state == buckle_api::RolloutState::Aborted && record.runtime.refused {
        let why = summary.standing.message;
        summary.standing = Status::new(State::Failed, why);
    }
    summary
}

/// Hosts grouped by plan digest, without the plans.
pub fn plan_groups(hosts: &[RolloutHostRecord]) -> Vec<PlanGroup> {
    let mut groups: BTreeMap<String, PlanGroup> = BTreeMap::new();
    for h in hosts {
        let Some(digest) = &h.plan_digest else {
            continue;
        };
        let entry = groups.entry(digest.clone()).or_insert_with(|| PlanGroup {
            digest: digest.clone(),
            hosts: Vec::new(),
            changes: h.runtime.plan_changes.unwrap_or(0),
            removals: h.runtime.plan_removals.unwrap_or(0),
            destructive: h.runtime.destructive,
            plan: None,
        });
        entry.hosts.push(row_key(h));
    }
    groups.into_values().collect()
}

/// How lists of names write a row: the host, or `cluster/workload` for a
/// placement ([`buckle_api::placement_key`]).
pub fn row_key(h: &RolloutHostRecord) -> String {
    buckle_api::placement_key(&h.host, Some(&h.workload))
}

/// Whether a finished row changed nothing: its plan had no changes and no
/// removals, nor had any plan it applied before, so it was counted rather
/// than rolled.
fn unchanged(h: &RolloutHostRecord) -> bool {
    h.runtime.plan_changes == Some(0)
        && h.runtime.plan_removals == Some(0)
        && h.runtime.deferred_modules.is_empty()
        && h.runtime
            .earlier
            .iter()
            .all(|a| a.changes == Some(0) && a.removals == Some(0))
}

/// The full rollout as the detail page shows it, less what takes its plans
/// ([`fill_plans`]). `audit` is the audit trail whose subject is this
/// rollout, newest first.
pub fn detail(
    record: &RolloutRecord,
    hosts: &[RolloutHostRecord],
    approvals: &[ApprovalRecord],
    audit: &[AuditEntry],
) -> RolloutDetail {
    let phases = record
        .runtime
        .phases
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let approval = approvals.iter().rev().find(|a| a.phase == p.name);
            RolloutPhase {
                name: p.name.clone(),
                state: p.state,
                standing: Default::default(),
                parallel: parallel_str(p.parallel),
                approval: approval_str(p.approval),
                bake_seconds: p.bake_seconds,
                max_failures: parallel_str(p.max_failures),
                virtual_stage: p.virtual_stage,
                hosts: hosts
                    .iter()
                    .filter(|h| h.runtime.phase_index == Some(i))
                    .map(|h| host(record, h, approvals))
                    .chain(settled(record, i))
                    .collect(),
                approved_by: approval.map(|a| a.approver.clone()),
                approved_at: approval.map(|a| a.at),
                bake_until: p.bake_until,
                health_checks: Vec::new(),
                stages: p.stages,
                unchanged: hosts
                    .iter()
                    .filter(|h| h.runtime.phase_index == Some(i) && unchanged(h))
                    .count() as u32
                    + settled(record, i).len() as u32,
            }
            .stand()
        })
        .collect();
    let events = audit
        .iter()
        .map(|e| RolloutEvent {
            at: e.at,
            kind: e.action.clone(),
            message: e.message.clone(),
            host: e
                .detail
                .as_ref()
                .and_then(|d| d.get("host"))
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            workload: e
                .detail
                .as_ref()
                .and_then(|d| d.get("workload"))
                .and_then(|v| v.as_str())
                .filter(|w| !w.is_empty())
                .map(str::to_owned),
            phase: e
                .detail
                .as_ref()
                .and_then(|d| d.get("phase"))
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            actor: Some(e.actor.clone()),
        })
        .collect();
    RolloutDetail {
        summary: summary(record, Progress::of(hosts)),
        phases,
        plans: plan_groups(hosts),
        fleet: None,
        events,
        limits: Vec::new(),
    }
}

/// Fills in what a [`detail`] of `hosts` takes from their plans: each
/// group's plan, and what each row changed in all. A group takes the first
/// copy its hosts hold.
pub fn fill_plans(detail: &mut RolloutDetail, hosts: &[RolloutHostRecord], plans: &PlanViews) {
    for group in &mut detail.plans {
        group.plan = group_plan(group, hosts, plans).cloned();
    }
    fill_totals(detail, hosts, plans);
}

/// [`fill_plans`], with only what each group's plan warns of.
pub fn fill_outlines(detail: &mut RolloutDetail, hosts: &[RolloutHostRecord], plans: &PlanViews) {
    for group in &mut detail.plans {
        group.plan = group_plan(group, hosts, plans).map(|p| buckle_api::PlanView {
            revision: p.revision.clone(),
            host: p.host.clone(),
            digest: p.digest.clone(),
            warnings: p.warnings.clone(),
            ..Default::default()
        });
    }
    fill_totals(detail, hosts, plans);
}

fn group_plan<'a>(
    group: &PlanGroup,
    hosts: &[RolloutHostRecord],
    plans: &'a PlanViews,
) -> Option<&'a buckle_api::PlanView> {
    hosts
        .iter()
        .filter(|h| h.plan_digest.as_deref() == Some(group.digest.as_str()))
        .find_map(|h| plans.get(h.plan.as_ref()))
}

fn fill_totals(detail: &mut RolloutDetail, hosts: &[RolloutHostRecord], plans: &PlanViews) {
    for shown in detail.phases.iter_mut().flat_map(|p| &mut p.hosts) {
        let row = hosts
            .iter()
            .filter(|h| !h.runtime.earlier.is_empty())
            .find(|h| {
                h.host == shown.host && h.workload == shown.workload.as_deref().unwrap_or_default()
            });
        shown.total = row.and_then(|h| total(h, plans));
    }
}
