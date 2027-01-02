//! The persisted shape of a rollout: what the controller checkpoints on every
//! transition so a restart resumes rather than restarts.

use super::stages::Step;
use crate::store::PlanDoc;
use buckle_api::{HostRolloutState, PhaseState, RolloutState, TargetKind};
use buckle_core::model::{ApprovalPolicy, FleetConfig, Parallelism, StackApproval, StackConfig};
use buckle_core::plan::ResourceKey;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

/// The name of the virtual final stage.
pub const STRAGGLERS: &str = "stragglers";

/// Per-host state inside a rollout. Finer than the UI's
/// [`HostRolloutState`], which [`HostPhase::api`] maps onto.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostPhase {
    /// Assign + RequestPlan sent (or due when the host connects).
    PlanPending,
    /// A plan has arrived; waiting for approval and a wave slot.
    Planned,
    /// Baseline health requested.
    Baseline,
    /// Baseline failed; waiting for an operator to force or skip.
    Held,
    /// Its run disrupts a node of a cluster whose `maintenance` drains it:
    /// the cluster's steward takes the node out of scheduling before the
    /// Apply is sent. Nothing is applied yet.
    Draining,
    /// Apply sent; waiting for ApplyResult.
    Applying,
    /// Applied, and the run asked for a reboot: waiting for the agent to
    /// come back from a new boot (or the reboot timeout) before baking.
    Rebooting,
    /// Applied; checks repeating for the bake window.
    Baking,
    /// Applied and baked: the cluster's steward hands the node it drained
    /// back to the scheduler before the host counts as healthy.
    Undraining,
    /// Applied and baked.
    Healthy,
    /// Apply, bake or a local rollback failed; counts against the budget.
    Failed,
    /// Excluded by an operator or by `baseline: skip`.
    Skipped,
    /// Never started during its phase (offline, plan pending); a straggler candidate.
    Missed,
    /// Rollback sent.
    RollingBack,
    /// Back on the previous stable revision.
    RolledBack,
}

impl HostPhase {
    /// The UI state.
    pub fn api(self) -> HostRolloutState {
        match self {
            HostPhase::PlanPending => HostRolloutState::PlanPending,
            HostPhase::Planned | HostPhase::Baseline => HostRolloutState::Planned,
            HostPhase::Held => HostRolloutState::Held,
            HostPhase::Draining | HostPhase::Applying | HostPhase::RollingBack => {
                HostRolloutState::Applying
            }
            HostPhase::Rebooting => HostRolloutState::Rebooting,
            HostPhase::Baking | HostPhase::Undraining => HostRolloutState::Baking,
            HostPhase::Healthy => HostRolloutState::Healthy,
            HostPhase::Failed => HostRolloutState::Failed,
            HostPhase::Skipped => HostRolloutState::Skipped,
            HostPhase::Missed => HostRolloutState::Pending,
            HostPhase::RolledBack => HostRolloutState::RolledBack,
        }
    }

    /// Occupies a wave slot.
    pub fn in_flight(self) -> bool {
        matches!(
            self,
            HostPhase::Baseline
                | HostPhase::Draining
                | HostPhase::Applying
                | HostPhase::Rebooting
                | HostPhase::Baking
                | HostPhase::Undraining
        )
    }

    /// Nothing more will happen without an operator.
    pub fn finished(self) -> bool {
        matches!(
            self,
            HostPhase::Healthy
                | HostPhase::Failed
                | HostPhase::Skipped
                | HostPhase::Missed
                | HostPhase::RolledBack
        )
    }

    /// Stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            HostPhase::PlanPending => "plan_pending",
            HostPhase::Planned => "planned",
            HostPhase::Baseline => "baseline",
            HostPhase::Held => "held",
            HostPhase::Draining => "draining",
            HostPhase::Applying => "applying",
            HostPhase::Rebooting => "rebooting",
            HostPhase::Baking => "baking",
            HostPhase::Undraining => "undraining",
            HostPhase::Healthy => "healthy",
            HostPhase::Failed => "failed",
            HostPhase::Skipped => "skipped",
            HostPhase::Missed => "missed",
            HostPhase::RollingBack => "rolling_back",
            HostPhase::RolledBack => "rolled_back",
        }
    }

    /// Parses a stored name.
    pub fn parse(s: &str) -> Option<Self> {
        serde_json::from_value(serde_json::Value::String(s.to_owned())).ok()
    }
}

/// Why a rollout is paused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PauseInfo {
    /// `operator`, `failure_budget`, `gate`, `local_rollback`.
    pub kind: String,
    pub reason: String,
    #[serde(default)]
    pub host: Option<String>,
    pub at: DateTime<Utc>,
    /// It goes on by itself once the cluster that it stopped on is ready.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub until_ready: bool,
}

/// The pre-phase gate's progress.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateRuntime {
    /// Hosts still to answer, with the request id each was sent.
    pub pending: BTreeMap<String, String>,
    pub passed: Vec<String>,
}

/// One phase as evaluated when the rollout started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseRuntime {
    pub name: String,
    pub state: PhaseState,
    pub parallel: Parallelism,
    pub approval: ApprovalPolicy,
    pub bake_seconds: u64,
    pub max_failures: Parallelism,
    #[serde(default)]
    pub virtual_stage: bool,
    /// Failures an operator accepted with `resume`.
    #[serde(default)]
    pub accepted_failures: u32,
    /// Hosts started so far (for wave numbering).
    #[serde(default)]
    pub started: u32,
    #[serde(default)]
    pub gate: Option<GateRuntime>,
    #[serde(default)]
    pub bake_until: Option<DateTime<Utc>>,
    /// How deep the dependency order of the phase's targets goes.
    #[serde(default = "one")]
    pub stages: u32,
    /// The deepest dependency level a target has opened at so far.
    #[serde(default)]
    pub open_stage: u32,
    /// Each target's own minimum bake. `None`: a rollout from before the
    /// phase window, whose targets bake `bake_seconds` each and whose phase
    /// keeps no window of its own.
    #[serde(default)]
    pub target_bake_seconds: Option<u64>,
    /// An operator ended the phase's window early.
    #[serde(default)]
    pub window_ended: bool,
    /// The placements the phase selects and has nothing new for.
    #[serde(default)]
    pub unchanged: u32,
}

fn one() -> u32 {
    1
}

impl PhaseRuntime {
    /// Failures the phase tolerates for `total` hosts: a count is taken as
    /// is, a percentage of the phase's hosts rounds down (so `10%` of nine
    /// hosts tolerates none).
    pub fn failure_budget(&self, total: usize) -> u32 {
        let base = match self.max_failures {
            Parallelism::Count(n) => n,
            Parallelism::Percent(p) => ((total as u64 * p as u64) / 100) as u32,
        };
        base + self.accepted_failures
    }
}

/// The rollout-level checkpoint beyond the indexed columns.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutRuntime {
    pub phases: Vec<PhaseRuntime>,
    /// Index into `phases` of the phase being worked on.
    #[serde(default)]
    pub current_phase: usize,
    #[serde(default)]
    pub pause: Option<PauseInfo>,
    /// The stable revision when this rollout started (what rollback applies).
    #[serde(default)]
    pub previous_stable: Option<String>,
    /// The virtual stragglers stage is accepting hosts.
    #[serde(default)]
    pub stragglers_open: bool,
    #[serde(default)]
    pub trace_id: Option<String>,
    /// W3C traceparent of the `rollout.run` span.
    #[serde(default)]
    pub traceparent: Option<String>,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub revision_message: String,
    /// While rolling back: the phase index being rolled back.
    #[serde(default)]
    pub rollback_phase: Option<usize>,
    /// The cluster that the current phase waits for, and why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waits_for: Option<String>,
    /// Why the rollout ended, when it did not complete.
    #[serde(default)]
    pub end_reason: Option<String>,
    /// It was aborted because it could not be run, not because anyone or a
    /// newer rollout asked for it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refused: bool,
    /// The newer rollout that skipped (or replaced) this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    /// Hosts the target-set freeze matched to no phase.
    #[serde(default)]
    pub untargeted: Vec<String>,
    /// An action rollout: what each target runs in place of an apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<RolloutAction>,
    /// A repair: what it puts back to the stable revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair: Option<buckle_api::RepairScope>,
    /// Stacks of the revision with no row, because nothing they are given
    /// changed since they last applied: they count as on it once it
    /// completes, and are shown as done in their phase.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settled_stacks: Vec<SettledStack>,
    /// The hosts that are machines of each cluster, as its driver listed them
    /// when the rollout first needed to know. They stay, so that a machine
    /// that restarts on the way is still one of them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub machines: BTreeMap<String, BTreeSet<String>>,
}

/// A stack a rollout has nothing to apply to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "StoredSettledStack")]
pub struct SettledStack {
    pub name: String,
    /// The phase that selects it; `None` in a rollout frozen by an older
    /// server, which kept the name alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase_index: Option<usize>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StoredSettledStack {
    Name(String),
    Stack {
        name: String,
        #[serde(default)]
        phase_index: Option<usize>,
    },
}

impl From<StoredSettledStack> for SettledStack {
    fn from(stored: StoredSettledStack) -> Self {
        match stored {
            StoredSettledStack::Name(name) => SettledStack {
                name,
                phase_index: None,
            },
            StoredSettledStack::Stack { name, phase_index } => SettledStack { name, phase_index },
        }
    }
}

/// The action an action rollout runs on each of its targets, from the
/// revision each runs (in place of a plan and an apply of the rollout's).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutAction {
    /// The module (a cluster's: the workload) declaring it.
    pub module: String,
    pub action: String,
    pub label: String,
    /// It asks for confirmation: an `if_destructive` phase needs approval.
    #[serde(default)]
    pub confirm: bool,
    /// The selector the targets were picked by, as the operator wrote it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    /// Where each target runs it, for an action offering the choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instances: Option<buckle_api::ActionInstances>,
    /// The schedule that started it; absent when an operator did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
    /// Its phases go ahead without the approvals they ask for (a schedule
    /// declared with `approval: auto`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_approve: bool,
}

impl RolloutAction {
    /// `module/action`, as runs name it.
    pub fn key(&self) -> String {
        format!("{}/{}", self.module, self.action)
    }

    /// What every target's "plan" is: one digest, so one approval covers
    /// the phase.
    pub fn digest(&self) -> String {
        let key = match self.instances {
            Some(i) => format!("action:{}@{}", self.key(), i.as_str()),
            None => format!("action:{}", self.key()),
        };
        buckle_core::Digest::of(key.as_bytes()).as_str().to_owned()
    }
}

/// One rollout row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RolloutRecord {
    pub id: String,
    pub revision: String,
    pub state: RolloutState,
    /// The rollout policy as it was in the revision.
    pub policy: buckle_core::model::RolloutPolicy,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub triggered_by: String,
    pub runtime: RolloutRuntime,
}

impl RolloutRecord {
    /// Planning, awaiting approval, rolling or baking.
    pub fn is_running(&self) -> bool {
        matches!(
            self.state,
            RolloutState::Planning
                | RolloutState::AwaitingApproval
                | RolloutState::Rolling
                | RolloutState::Baking
        )
    }

    /// Started and not yet in a terminal state (paused and rolling back count).
    pub fn is_active(&self) -> bool {
        self.is_running() || matches!(self.state, RolloutState::Paused | RolloutState::RollingBack)
    }

    /// Ended (completed, rolled back, aborted, skipped).
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.state,
            RolloutState::Completed
                | RolloutState::RolledBack
                | RolloutState::Aborted
                | RolloutState::Skipped
        )
    }
}

/// The per-host checkpoint beyond the indexed columns.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostRuntime {
    /// The revision this host is being moved to (the rollout's, or the
    /// stable one in the stragglers stage).
    pub revision: String,
    /// The target was removed since. One that comes back under its name has
    /// its own part in the rollout.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub former: bool,
    #[serde(default)]
    pub plan_changes: Option<u32>,
    #[serde(default)]
    pub plan_removals: Option<u32>,
    /// The modules (or workloads) the plan expects to change
    /// ([`super::bake::planned`]); `None` without a plan that says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planned: Option<BTreeSet<String>>,
    /// What of it had drifted when it was planned, in the units it changes.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub drifted: BTreeSet<ResourceKey>,
    #[serde(default)]
    pub destructive: bool,
    /// The strictest `approval` among the units the plan changes: the
    /// stricter of it and the phase's holds.
    #[serde(default)]
    pub unit_approval: ApprovalPolicy,
    /// A repair's row: `unit_approval` is what its units say of repairs, and
    /// decides alone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub repair: bool,
    /// Outstanding RunHealth request (baseline).
    #[serde(default)]
    pub request_id: Option<String>,
    /// When the current step's apply finished (its bake started): the
    /// phase's window counts from its last one.
    #[serde(default)]
    pub applied_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub bake_until: Option<DateTime<Utc>>,
    /// The bake window the current step resolved to from what its run
    /// changed; absent until then (the phase's `bake` applies).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bake: Option<super::bake::BakeWindow>,
    /// Required checks currently failing during bake, since when.
    #[serde(default)]
    pub failing_since: BTreeMap<String, DateTime<Utc>>,
    /// Checks that failed and then recovered inside the settle window.
    #[serde(default)]
    pub flaps: Vec<String>,
    #[serde(default)]
    pub failed_module: Option<String>,
    #[serde(default)]
    pub failed_checks: Vec<String>,
    #[serde(default)]
    pub waived_checks: Vec<String>,
    #[serde(default)]
    pub error: Option<String>,
    /// The last failed apply's error, structured (from the agent's
    /// ApplyResult), stored once when the result arrives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_detail: Option<buckle_api::ErrorView>,
    /// Apply was sent (the host may be on the new revision).
    #[serde(default)]
    pub applied: bool,
    /// An operator forced the apply past a failing baseline.
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub disconnected_at: Option<DateTime<Utc>>,
    /// Since when the row, which could start, waits for its cluster to be
    /// able to take work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unready_since: Option<DateTime<Utc>>,
    #[serde(default)]
    pub apply_started_at: Option<DateTime<Utc>>,
    /// What the Apply calls its run, which holds the unit's lock where its
    /// driver has one. An Apply that is sent again has the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apply_run: Option<String>,
    #[serde(default)]
    pub attempts: u32,
    /// The phase index the host belongs to (stragglers use `usize::MAX` → None).
    #[serde(default)]
    pub phase_index: Option<usize>,
    /// A rollback the host ran on its own failed; both results are recorded.
    #[serde(default)]
    pub needs_attention: bool,
    /// How often the Apply was re-sent after reconnects without being run.
    #[serde(default)]
    pub apply_resends: u32,
    /// How often the agent refused the approved Apply because its fresh plan
    /// differed (a non-deterministic plan); reset once an Apply is accepted
    /// or an operator re-plans.
    #[serde(default)]
    pub stale_refusals: u32,
    /// An operator retried or continued this host: it may proceed while the
    /// rollout is paused by a failure (never under an operator's pause).
    /// Cleared when the host finishes.
    #[serde(default)]
    pub released: bool,
    /// Bake health reports received since the bake (re)started; a host with
    /// a bake window completes only once it has reported.
    #[serde(default)]
    pub bake_reports: u32,
    /// The bake requests sent during this bake (reports answering others,
    /// e.g. another rollout's, are not this bake's).
    #[serde(default)]
    pub bake_requests: Vec<String>,
    /// The `until` of the latest bake request: the agent samples no longer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bake_asked_until: Option<DateTime<Utc>>,
    /// Modules the plan defers to apply time (their plan is unknown yet).
    #[serde(default)]
    pub deferred_modules: Vec<String>,
    /// The host was held at baseline (`baseline: hold`); if it was never
    /// applied (still held, or released by an operator's skip) it moves to
    /// the stragglers stage on promotion.
    #[serde(default)]
    pub held_at_baseline: bool,
    /// Required checks failing in the row's latest baseline reading: one
    /// taken while its plan awaits approval (so the approver sees them), or
    /// the one at its start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub baseline_failing: Vec<String>,
    /// The plan digest a pre-approval baseline reading was asked for: one
    /// per plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_probed: Option<String>,
    /// Checks an approval accepted as failing before the run (they were in
    /// `baseline_failing` when it was given): still failing at the row's
    /// start, they are waived instead of holding it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accepted_baseline: Vec<String>,
    /// The intent digest of the host's current plan
    /// (`PlanResult.approval_digest`), from agents that report one. An
    /// approval binding it covers re-plans that differ only in content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_digest: Option<String>,
    /// An operator force-applied the host: the Apply binds no digest and the
    /// agent runs whatever it plans. Cleared by the result or a re-plan.
    #[serde(default)]
    pub force_plan: bool,
    /// The reboot the host's run asked for. Kept once the host is back, so
    /// that its bake checks the host after the reboot; cleared by the next
    /// apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reboot: Option<RebootWait>,
    /// A host, a cluster applied through an executor, a placement on one, or
    /// a stack.
    #[serde(default)]
    pub kind: TargetKind,
    /// A placement's driver; none for one that an upgrade from 2.x found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<buckle_core::model::Driver>,
    /// What a stack's row goes by beyond its phase; `None` for the rest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<StackRow>,
    /// The target's steps through its phase, in order, each with what it
    /// waits for (see [`super::stages`]). Empty means one whole step that
    /// waits for nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<Step>,
    /// Index into `steps` of the step being worked on.
    #[serde(default)]
    pub step: usize,
    /// How deep the current step sits in its phase's dependency order.
    #[serde(default)]
    pub stage: u32,
    /// For a cluster or a stack: the host agent its messages travel through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor: Option<String>,
    /// The latest plan request went out before the target's stage opened:
    /// its plan is a preview, planned again when the stage opens.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub preview: bool,
    /// The intent (else full) digest of the preview being re-planned, until
    /// the fresh plan arrives and is compared with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previewed: Option<String>,
    /// On a host: the units the rollout has something new for, its others
    /// being left alone. `None` for all of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub units: Option<Vec<String>>,
    /// What its plans give each unit, by path (see
    /// [`crate::store::PlacementRecord::inputs`]): kept with the placement
    /// once the row is healthy.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<String, String>,
    /// The placements that ended with what it applied: a rollback brings
    /// their units back.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<crate::store::PlacementRecord>,
    /// The preview digest the current plan drifted from: the plan changed
    /// between the rollout's start and its stage opening.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drifted_from: Option<String>,
    /// In an action rollout: the run of the action sent (its result's
    /// `action_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_run: Option<String>,
    /// A placement whose workload left the configuration: its plan removes
    /// what the workload owned on the cluster, once the placements that
    /// needed it (`after`) are done.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removal: bool,
    /// Placements of the same cluster that must finish before this one
    /// starts (a removal's dependents, by the applied revision's `needs`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<String>,
    /// Plans the row applied before it was planned again (a retry, a force
    /// apply, its next step), oldest first, so that the rollout still shows
    /// everything it changed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier: Vec<PlanAttempt>,
    /// Everything the current step needs is done: the row is planned for
    /// real (not as a preview) and starts as soon as a slot and the limits
    /// of what it runs allow. A step that needs nothing is open without it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub opened: bool,
    /// Why the row has not started yet, while something other than its
    /// phase's `parallel` keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<Waiting>,
    /// What the row runs that a module's or workload's `parallel` and
    /// `max_failures` count: `module:NAME` for each module selected on a
    /// host, `workload:NAME` for a placement (for a cluster applied as one
    /// unit: each of its workloads); for a stack `runner:NAME`, whose
    /// `parallel` it counts against, and its own id.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runs: Vec<String>,
    /// On the placement that runs the server: the run of the server that
    /// last saw its apply through (sent it, took its result, or confirmed
    /// it after a restart). Another run finding the row under way was
    /// started by that apply, and settles it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_boot: Option<String>,
    /// The server restarted while the placement that runs it baked: the
    /// steward is asked whether the cluster runs what the revision has, and
    /// the row is not baked before it answers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub confirming: bool,
    /// The host's nodes of clusters whose `maintenance` drains them, as
    /// this rollout drained (or left) them: one per cluster, kept across
    /// attempts so that a node a failed attempt left drained is handed
    /// back once a later one is healthy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<NodeHold>,
    /// The row is draining and has yet to find out which of its nodes the
    /// run drains (that needs its host's facts and the run's revision).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub node_check: bool,
    /// Every node the current run drains is out of scheduling: the next
    /// Apply goes out without draining again. Cleared once it is sent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub drain_ready: bool,
}

/// What a stack's row goes by beyond its phase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackRow {
    /// Its own `approval`: the stricter of it and the phase's holds.
    pub approval: StackApproval,
    /// It has never applied: there is no health to read beforehand, and its
    /// first changes always ask.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub first: bool,
    /// How long an apply (which plans again first) may take before the
    /// server gives up on the runner. OpenTofu is interrupted sooner.
    pub apply_seconds: u64,
    /// Its runner (a host of its target's `served_by`).
    #[serde(default)]
    pub runner: String,
    /// The hosts the runner selects, as selector text.
    #[serde(default)]
    pub hosts: String,
}

impl StackRow {
    /// What the server allows on top of a stack's own timeouts: installing
    /// providers, and the time OpenTofu takes to stop.
    const GRACE: Duration = Duration::from_secs(15 * 60);

    pub fn new(config: &StackConfig, fleet: &FleetConfig, first: bool) -> Self {
        let apply = config.timeouts.plan + config.timeouts.apply + Self::GRACE;
        let runner = fleet.fleet.runners.get(&config.runner);
        Self {
            approval: config.approval,
            first,
            apply_seconds: apply.as_secs(),
            runner: config.runner.clone(),
            hosts: runner.map_or_else(String::new, |r| {
                r.served_by
                    .as_ref()
                    .map_or_else(String::new, |f| f.raw().to_owned())
            }),
        }
    }
}

/// A host's node of a cluster that drains it around disruptive runs
/// (`maintenance` in `fleet.targets`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeHold {
    pub cluster: String,
    pub state: buckle_api::RolloutNodeState,
    /// Why the run that drained it disrupts the node.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
    /// The node was in scheduling when the rollout read it before its
    /// drain (or an earlier attempt drained it), so the rollout hands it
    /// back. A node out of scheduling before the rollout stays so.
    #[serde(default)]
    pub ours: bool,
    /// The name the scheduler knows the node by, and the host's other
    /// verified names (see [`crate::node_ops::names`]).
    pub node: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// The revision whose fleet declares the cluster, for the steward's
    /// credential.
    pub revision: String,
    /// `maintenance.deadline`, in seconds; absent: the steward's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<u64>,
    /// When it entered `state`.
    pub since: DateTime<Utc>,
    /// When the drain or undrain under way gives up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<DateTime<Utc>>,
    /// When to ask the steward next (a drain, a poll of one under way, an
    /// undrain); absent while an answer is awaited or nothing is to ask.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_at: Option<DateTime<Utc>>,
    /// The drain was started: the steward is polled until the scheduler
    /// has moved the node's work.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub started: bool,
    /// The operation awaiting the steward's answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op: Option<NodeOpWait>,
    /// What the steward last said, or why it was not asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

impl NodeHold {
    /// Whether the rollout has the node out of scheduling.
    pub fn is_out(&self) -> bool {
        use buckle_api::RolloutNodeState as S;
        matches!(
            self.state,
            S::Draining | S::Drained | S::Undraining | S::LeftDrained
        )
    }
}

impl NodeHold {
    /// Out of scheduling (or on its way) by the rollout's doing: handed
    /// back once the host is healthy.
    pub fn held(&self) -> bool {
        use buckle_api::RolloutNodeState as S;
        self.ours && matches!(self.state, S::Draining | S::Drained | S::LeftDrained)
    }

    pub fn view(&self) -> buckle_api::RolloutNode {
        buckle_api::RolloutNode {
            cluster: self.cluster.clone(),
            state: self.state,
            reasons: self.reasons.clone(),
            summary: self.summary.clone(),
            since: self.since,
        }
    }
}

/// A node operation sent to a cluster's steward for a rollout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeOpWait {
    /// Echoed in the steward's answer (see [`super::controller::NODE_OP_PREFIX`]).
    pub id: String,
    /// The only agent whose answer counts.
    pub steward: String,
    pub op: NodeOpKind,
    pub sent_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeOpKind {
    Drain,
    /// Reads a drain under way.
    Status,
    Undrain,
}

/// What keeps a row from starting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waiting {
    pub kind: WaitKind,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitKind {
    /// Something it needs is still on its way.
    Needs,
    /// Something it needs will not get there in this phase (offline,
    /// missed, in a later phase and not running): the row misses the phase.
    Hold,
    /// Something it needs failed, or what it runs failed elsewhere beyond
    /// its `max_failures`: it waits for an operator.
    Blocked,
    /// A `parallel` limit of what it runs is in use.
    Limit,
}

impl WaitKind {
    pub fn api(self) -> buckle_api::RolloutWaitKind {
        match self {
            WaitKind::Needs => buckle_api::RolloutWaitKind::Needs,
            WaitKind::Hold => buckle_api::RolloutWaitKind::Hold,
            WaitKind::Blocked => buckle_api::RolloutWaitKind::Blocked,
            WaitKind::Limit => buckle_api::RolloutWaitKind::Limit,
        }
    }
}

/// A plan a row applied in an earlier attempt or step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanAttempt {
    /// From 1.
    pub attempt: u32,
    #[serde(default)]
    pub stage: u32,
    pub digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<PlanDoc>,
    #[serde(default)]
    pub changes: Option<u32>,
    #[serde(default)]
    pub removals: Option<u32>,
    pub state: HostPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub at: DateTime<Utc>,
}

impl HostRuntime {
    /// The step being worked on (a whole step when none were laid out).
    pub fn current_step(&self) -> Step {
        self.steps
            .get(self.step)
            .cloned()
            .unwrap_or_else(super::stages::whole)
    }

    /// Everything the row covers, as one step.
    pub fn covered(&self) -> Step {
        Step {
            modules: self.units.clone(),
            ..super::stages::whole()
        }
    }

    /// Takes what a fresh plan of the current step gives its units, in place
    /// of what an earlier plan of it gave them.
    pub fn take_inputs(&mut self, inputs: BTreeMap<String, String>) {
        match self.current_step().modules {
            Some(step) => self.inputs.retain(|path, _| {
                let id = path.split_once('/').map_or(path.as_str(), |(_, id)| id);
                !step.iter().any(|unit| unit == id)
            }),
            None => self.inputs.clear(),
        }
        self.inputs.extend(inputs);
    }

    /// The step after the current one, if any.
    pub fn next_step(&self) -> Option<&Step> {
        self.steps.get(self.step + 1)
    }

    /// Whether the plan of the current step waits for the row to open: a
    /// cluster's, a placement's or a stack's (it depends on what applies
    /// before it), or any later step.
    pub fn plan_deferred(&self) -> bool {
        self.kind.is_executed() || self.step > 0
    }

    /// Lays the target out as `steps` and points it at the first.
    pub fn set_steps(&mut self, steps: Vec<Step>) {
        self.stage = steps.first().map_or(0, |s| s.stage);
        self.steps = steps;
        self.step = 0;
        self.opened = false;
        self.waiting = None;
    }

    /// Whether the current step waits for anything outside the row, its
    /// cluster among it. A step
    /// stored before needs were kept per target has only its depth to say
    /// so.
    pub fn has_needs(&self) -> bool {
        self.steps
            .get(self.step)
            .is_some_and(|s| !s.needs.is_empty() || s.stage > 0)
            || self.removal
            || self.unready_since.is_some()
    }

    /// Whether the row has completed its step `step` (`None`: all of them).
    pub fn past(&self, step: Option<usize>) -> bool {
        step.is_some_and(|s| self.step > s)
    }
}

/// A reboot a rollout waits out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RebootWait {
    /// The boot the run happened in: a session from another boot is the
    /// host back. `None` from hosts that expose no boot id (any new session
    /// counts).
    #[serde(default)]
    pub boot_id: Option<String>,
    pub requested_by: Vec<String>,
    /// When the result announcing it arrived.
    pub since: DateTime<Utc>,
    /// When the host fails if it is not back.
    pub until: DateTime<Utc>,
    #[serde(default)]
    pub back_at: Option<DateTime<Utc>>,
}

impl RebootWait {
    /// Whether a session from `boot` is the host back from this reboot.
    pub fn back_on(&self, boot: Option<&str>) -> bool {
        match (self.boot_id.as_deref(), boot) {
            (Some(then), Some(now)) => then != now,
            _ => true,
        }
    }

    pub fn view(&self) -> buckle_api::HostReboot {
        buckle_api::HostReboot {
            requested_by: self.requested_by.clone(),
            since: self.since,
            until: self.until,
            back_at: self.back_at,
        }
    }
}

/// One `rollout_hosts` row: a host, a stack, or one workload placement of a
/// cluster.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RolloutHostRecord {
    pub rollout: String,
    /// The host, or the cluster a placement is on.
    pub host: String,
    /// The placement's workload; empty for a host's or a whole cluster's row.
    #[serde(default)]
    pub workload: String,
    pub phase: String,
    pub wave: Option<u32>,
    pub state: HostPhase,
    pub plan_digest: Option<String>,
    /// The row's plan, by id: see [`crate::store::Db::plans`].
    pub plan: Option<PlanDoc>,
    pub result: Option<serde_json::Value>,
    pub health: Option<serde_json::Value>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub runtime: HostRuntime,
}

impl RolloutHostRecord {
    /// Takes `json`, as the target's agent sent it, for the row's plan.
    pub fn set_plan(&mut self, json: &[u8]) {
        self.plan = PlanDoc::new(json);
        self.runtime.planned = serde_json::from_slice(json)
            .ok()
            .map(|plan| super::bake::planned(&plan));
    }

    /// Leaves the row without a plan.
    pub fn clear_plan(&mut self) {
        self.plan = None;
        self.runtime.planned = None;
    }
}
