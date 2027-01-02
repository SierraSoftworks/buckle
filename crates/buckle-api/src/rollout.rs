use crate::{FleetPlan, HostSummary, PlanView, RevisionSummary};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RolloutState {
    Detected,
    Planning,
    AwaitingApproval,
    Rolling,
    Baking,
    Paused,
    RollingBack,
    RolledBack,
    Completed,
    Aborted,
    /// Never started: a newer revision superseded it while it was queued.
    Skipped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhaseState {
    Pending,
    AwaitingApproval,
    Running,
    Baking,
    Done,
    Paused,
    Skipped,
    /// For the stragglers stage: accepting hosts as they appear.
    Open,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostRolloutState {
    Pending,
    PlanPending,
    Planned,
    Held,
    Applying,
    /// Applied; the run asked for a reboot and the rollout waits for the
    /// agent to come back from a new boot before it bakes.
    Rebooting,
    Baking,
    Healthy,
    Failed,
    RolledBack,
    Skipped,
}

/// How long a target's step bakes: its phase's `bake`, raised by the `bake`
/// of each module (or workload) its run changed, or not at all when the run
/// changed nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BakeWindow {
    pub seconds: u64,
    /// The changed module (or workload) whose own `bake` set the window,
    /// when it is longer than the phase's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module: Option<String>,
    /// The run changed nothing, so the step does not bake.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unchanged: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutHost {
    /// The host, or for a cluster's rows the cluster.
    pub host: String,
    /// For a workload placement: the workload rolled out on the cluster
    /// `host` names. Each placement is its own row (`kind: workload`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload: Option<String>,
    /// The path of the unit that the row is about (`nomad/web`); none for a
    /// host's row, which has all of its units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    pub phase: String,
    pub wave: Option<u32>,
    pub state: HostRolloutState,
    /// How it stands, in one state and a sentence ([`crate::Status`]).
    #[serde(default)]
    pub standing: crate::Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_changes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_removals: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_module: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_checks: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waived_checks: Vec<String>,
    /// Required checks already failing before the rollout touched the
    /// target (its latest baseline reading, taken before approval or at its
    /// start). An approval accepts them as the target's starting state: they
    /// are waived for the run, so only regressions hold or fail it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub baseline_failing: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub updated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bake_until: Option<DateTime<Utc>>,
    /// The host's current plan is not covered by an approval of its phase
    /// (never approved, or the plan changed after approval).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub needs_approval: bool,
    /// A rollback the host ran on its own (local or module-scoped) failed:
    /// the original failure and the rollback's own result are both in
    /// `error` (and the stored result), and an operator must look.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub needs_attention: bool,
    /// `error` as a structured error (message, causes, advice), when the agent
    /// reported one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_detail: Option<crate::run::ErrorView>,
    /// The host's run for this rollout, for `GET /rollouts/{id}/hosts/{host}/report`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// The reboot the host's run asked for in this rollout, once it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reboot: Option<HostReboot>,
    /// A host, one workload placement on a cluster, or a Terraform stack.
    #[serde(default)]
    pub kind: crate::TargetKind,
    /// The dependency step inside the phase the target's current step runs
    /// in (0-based): `needs` edges between the phase's targets (a workload
    /// after the module or workload it needs, a host's dependent modules
    /// after the workload) put the dependent in a later step.
    #[serde(default, alias = "stage")]
    pub step: u32,
    /// For a cluster: the host agent speaking for it in this rollout, once
    /// one is picked (`None`: no agent can run it yet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor: Option<String>,
    /// The bake window the current step resolved to from what its run
    /// changed, once its result arrived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bake: Option<BakeWindow>,
    /// The plan was made before the target's stage opened (at the rollout's
    /// start): an estimate, planned again when the stage opens.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub preview: bool,
    /// The digest of the preview the current plan differs from: what will
    /// apply changed between the rollout's start and the stage opening.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drifted_from: Option<String>,
    /// A placement whose workload left the configuration: it removes what
    /// the workload owned on the cluster.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removal: bool,
    /// Plans the target applied earlier in this rollout, oldest first: an
    /// attempt before a retry (or force apply), or an earlier step. The
    /// current plan (`plan_digest`) is not among them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier: Vec<RolloutAttempt>,
    /// What the rollout changes on the target across its attempts and
    /// steps: the current plan with what the earlier ones applied folded in
    /// (see [`crate::PlanView::absorb`]). Only set with `earlier`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<crate::ChangeCounts>,
    /// Why the target has not started yet, while something other than its
    /// phase's `parallel` keeps it: a `needs` entry, or the `parallel` or
    /// `max_failures` of a module or workload it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<RolloutWait>,
    /// The host's nodes the rollout takes out of scheduling around its run
    /// (a cluster's `maintenance.drain`), one per cluster. While a node
    /// drains the host shows as applying, and while it is handed back as
    /// baking.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<RolloutNode>,
}

/// A host's node of a cluster, as the rollout drains it before a run that
/// disrupts it and hands it back once the host is healthy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutNode {
    pub cluster: String,
    pub state: RolloutNodeState,
    /// Why the run disrupts the node: `k3s changes and disrupts the node`,
    /// `a change in os notifies the reboot handler os:reboot`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
    /// What the cluster's steward last said, or why it was not asked yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Since when the node is in `state`.
    pub since: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RolloutNodeState {
    /// Being taken out of scheduling; the run waits for it.
    Draining,
    /// Out of scheduling while the run applies and its checks pass.
    Drained,
    /// Being handed back to the scheduler; the host is healthy then.
    Undraining,
    /// Handed back.
    Undrained,
    /// The host failed (or was skipped) while its node was out of
    /// scheduling: it stays so until the host is retried and healthy, or
    /// an operator hands it back on the scheduler.
    LeftDrained,
    /// Neither drained nor handed back by the rollout: the scheduler has
    /// no live node of the host's name, or it was out of scheduling before.
    Unmanaged,
}

impl RolloutNodeState {
    pub fn as_str(self) -> &'static str {
        match self {
            RolloutNodeState::Draining => "draining",
            RolloutNodeState::Drained => "drained",
            RolloutNodeState::Undraining => "undraining",
            RolloutNodeState::Undrained => "undrained",
            RolloutNodeState::LeftDrained => "left_drained",
            RolloutNodeState::Unmanaged => "unmanaged",
        }
    }
}

/// What keeps a rollout target from starting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutWait {
    pub kind: RolloutWaitKind,
    /// In words: `k3s-agent needs group:k3s-server: waiting for pi-1`.
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RolloutWaitKind {
    /// Something it needs is still being rolled out.
    Needs,
    /// Something it needs will not be done in this phase (offline, missed,
    /// or in a later phase and not running): the target misses its phase
    /// and converges in the stragglers stage.
    Hold,
    /// Something it needs failed, or a module or workload it runs failed
    /// on another target beyond its `max_failures`: it waits for an
    /// operator to retry or skip the failed target.
    Blocked,
    /// The `parallel` limit of a module or workload it runs is in use.
    Limit,
}

/// A plan a rollout target applied before it was planned again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutAttempt {
    /// The target's attempt the plan belonged to, from 1.
    pub attempt: u32,
    /// The dependency step it applied in (see [`RolloutHost::step`]).
    #[serde(default)]
    pub step: u32,
    pub digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removals: Option<u32>,
    /// Where the attempt ended (failed, healthy, …).
    pub state: HostRolloutState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// When it was planned again.
    pub at: DateTime<Utc>,
    /// The attempt's run, for `GET /hosts/{host}/runs/{run}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

/// A reboot a rollout host's run asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostReboot {
    /// What asked for it: `module/kind[key]` or `owner:handler`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requested_by: Vec<String>,
    /// When the result announcing it arrived.
    pub since: DateTime<Utc>,
    /// When the host fails if it has not come back from a new boot.
    pub until: DateTime<Utc>,
    /// When the agent came back from the reboot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub back_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutPhase {
    pub name: String,
    pub state: PhaseState,
    /// How it stands, in one state and a sentence ([`crate::Status`]).
    #[serde(default)]
    pub standing: crate::Status,
    pub parallel: String,
    pub approval: String,
    pub bake_seconds: u64,
    pub max_failures: String,
    pub virtual_stage: bool,
    pub hosts: Vec<RolloutHost>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bake_until: Option<DateTime<Utc>>,
    /// The health gate: the required checks (`module/check`) of the modules
    /// selected for this phase's hosts, which baseline, bake and the
    /// pre-phase re-check hold the phase to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub health_checks: Vec<String>,
    /// How many dependency steps the phase's targets are laid out in (1
    /// when no `needs` edge crosses between its targets).
    #[serde(default = "one")]
    pub stages: u32,
    /// How many more units the phase selects on its targets that the
    /// rollout has nothing new for: they have no plan, and are not in
    /// `hosts`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unchanged: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

fn one() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutSummary {
    pub id: String,
    /// The memorable `word.word.word` form of `id` ([`crate::rollout_name`]),
    /// accepted wherever the API takes a rollout id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub revision: String,
    /// The revision's full commit message (subject, then body); rollouts
    /// started before the body was kept carry the subject alone.
    pub revision_message: String,
    pub state: RolloutState,
    /// How it stands, in one state and a sentence ([`crate::Status`]).
    #[serde(default)]
    pub standing: crate::Status,
    pub started_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    pub triggered_by: String,
    pub hosts_total: u32,
    pub hosts_done: u32,
    pub hosts_failed: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_reason: Option<String>,
    /// It is paused on a cluster that cannot take work, and goes on by itself
    /// once that can. Pausing it keeps it from that.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub until_ready: bool,
    /// What keeps its current phase from starting, while nothing else of it
    /// runs: a cluster that cannot take work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waits_for: Option<String>,
    /// Why a finished rollout ended (`superseded by …`, `aborted by …`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_reason: Option<String>,
    /// The newer rollout that skipped (or replaced) this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    /// A link to `trace_id` in the configured tracing UI (Honeycomb), when the
    /// server knows one (otherwise the UI shows the id as text).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_url: Option<String>,
    /// An action rollout: the action each target runs in place of an apply
    /// of `revision` (whose phases it follows).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<RolloutActionInfo>,
    /// What the rollout changes across its fleet ([`crate::FleetPlan::changes`]),
    /// once any host has planned. Lists and the detail carry it; live
    /// updates leave it out, so a client keeps the one it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes: Option<crate::ChangeCounts>,
    /// A repair: it puts drifted units back to `revision`, which already
    /// runs, so it has nothing to roll back to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair: Option<RepairScope>,
}

impl RolloutSummary {
    /// Whether it rolls out its revision's commit, where an action and a
    /// repair run under one that is there already.
    pub fn of_commit(&self) -> bool {
        self.action.is_none() && self.repair.is_none()
    }
}

/// What a repair puts back: the `units` of `target`, all of them when none
/// is named. Without a target, the `units` (by path) wherever they are, or
/// everything there is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairScope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub units: Vec<String>,
}

impl RepairScope {
    pub fn covers_target(&self, target: &str) -> bool {
        self.target.as_deref().is_none_or(|t| t == target)
    }

    /// Whether the unit at `path` on `target` is among them, which may name it
    /// with or without its driver.
    pub fn covers(&self, target: &str, path: &str) -> bool {
        let name = path.split_once('/').map_or(path, |(_, name)| name);
        self.covers_target(target)
            && (self.units.is_empty() || self.units.iter().any(|u| u == path || u == name))
    }
}

/// `app on pi-1`, `pi-1`, `host/app` wherever it is, or `everything`.
impl std::fmt::Display for RepairScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Some(target) = &self.target else {
            return match self.units.as_slice() {
                [] => f.write_str("everything"),
                units => f.write_str(&units.join(", ")),
            };
        };
        // A stack is a target of its own, with itself as its one unit.
        if let Some(stack) = target.strip_prefix("stack:") {
            return f.write_str(stack);
        }
        if !self.units.is_empty() {
            write!(f, "{} on ", self.units.join(", "))?;
        }
        f.write_str(target)
    }
}

/// `POST /api/v1/repairs`: put units back to the stable revision. Answers
/// with the rollout that does.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepairRequest {
    /// As in [`RepairScope`], which can't be flattened here: a misspelt
    /// `target` would then repair everything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// By name or by path: `sysctl` or `host/sysctl`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub units: Vec<String>,
    #[serde(default)]
    pub note: String,
}

impl RepairRequest {
    pub fn new(RepairScope { target, units }: RepairScope, note: String) -> Self {
        Self {
            target,
            units,
            note,
        }
    }

    pub fn into_parts(self) -> (RepairScope, String) {
        let Self {
            target,
            units,
            note,
        } = self;
        (RepairScope { target, units }, note)
    }
}

/// The action an action rollout runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutActionInfo {
    /// The module (a cluster's: the workload) declaring it.
    pub module: String,
    pub action: String,
    pub label: String,
    /// The selector the targets were picked by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    /// Where each target runs it, when the operator picked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instances: Option<crate::ActionInstances>,
    /// The schedule (`buckle.yaml` `schedules:`) that started it; absent
    /// when an operator did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
}

/// `GET /api/v1/schedules`: one of the stable revision's
/// `schedules/<name>.yaml`, an action rolled out on a cron schedule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleInfo {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The cron expression, as written.
    pub cron: String,
    /// The expression in words (`At 04:00 on Sunday`).
    #[serde(default)]
    pub cron_text: String,
    /// The IANA time zone it is read in.
    pub timezone: String,
    /// The module (a workload's, when `workload`) declaring the action.
    pub module: String,
    pub action: String,
    /// The action's label, where a target offers it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default)]
    pub workload: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    /// `phases` (its rollouts wait where a phase asks for approval) or
    /// `auto` (they never wait).
    pub approval: String,
    /// How long an occurrence may wait for a busy fleet before it is skipped.
    pub window_seconds: u64,
    /// When it fires next; absent when the expression never fires again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_at: Option<DateTime<Utc>>,
    /// Its latest occurrence, with the rollout it started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<ScheduleOccurrence>,
}

/// One occurrence of a schedule: the rollout it started, or why it started
/// none (yet).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleOccurrence {
    /// When it was due.
    pub due_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout: Option<RolloutSummary>,
    /// Why it started no rollout (a rollout under way past its window, no
    /// target offering the action).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
    /// Why it is still waiting to start (a rollout under way).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<String>,
}

/// `GET /api/v1/schedules/{name}`: a schedule, the targets it picks now and
/// its occurrences, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleDetail {
    #[serde(flatten)]
    pub schedule: ScheduleInfo,
    pub targets: Vec<ScheduleTarget>,
    pub history: Vec<ScheduleOccurrence>,
}

/// A target a schedule picks, with how its latest rollout went there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleTarget {
    pub id: String,
    pub kind: crate::TargetKind,
    /// Its row in the schedule's latest rollout, where it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<RolloutHost>,
}

/// `POST /api/v1/rollouts`: run an action on every target offering it (that
/// `selector` matches) through the stable revision's phases.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartActionRollout {
    pub module: String,
    pub action: String,
    /// The action is the workload `module`'s, run on the clusters running
    /// it (one placement each); else a host module's.
    #[serde(default)]
    pub workload: bool,
    /// A filter over the targets' context (`labels.role == "web"`); absent
    /// for every target offering the action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    /// Required when the action asks for confirmation.
    #[serde(default)]
    pub note: String,
    /// Where each target runs it, for an action offering the choice
    /// ([`crate::ActionInfo::instances`]); absent: its default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instances: Option<crate::ActionInstances>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutDetail {
    #[serde(flatten)]
    pub summary: RolloutSummary,
    pub phases: Vec<RolloutPhase>,
    /// Distinct plans across hosts, for review.
    pub plans: Vec<PlanGroup>,
    /// Every host's plan of the rollout's revision as one union, each change
    /// marked with the hosts it applies to (see [`FleetPlan`]). `None` from
    /// servers that predate it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fleet: Option<FleetPlan>,
    /// The timeline, oldest first (the newest 200 entries); later entries
    /// arrive as [`LiveEvent::RolloutTimeline`].
    pub events: Vec<RolloutEvent>,
    /// What the rollout's modules and workloads have in flight against
    /// their own `parallel` and `max_failures` (see [`RolloutLimit`]). Empty
    /// from servers that predate it, and when none sets a limit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limits: Vec<RolloutLimit>,
}

/// `GET /api/v1/rollouts/{id}/runs`: how far each target got through what
/// the rollout changes on it, module by module and step by step. Targets
/// that have not started are left out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutRuns {
    pub targets: Vec<TargetRun>,
}

/// One target's run in a rollout, across its attempts: the current one, with
/// what earlier ones applied folded in, as [`crate::PlanView::absorb`] does
/// for its plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetRun {
    /// The host, or `cluster/workload` ([`crate::placement_key`]).
    pub target: String,
    /// The run without what a progress view has no use for: steps already in
    /// place, output and health readings.
    /// `GET /rollouts/{id}/hosts/{host}/report` has the whole of it.
    pub report: crate::RunReport,
    /// Modules an earlier attempt applied and the current one had nothing
    /// left to change in, with that attempt's number.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub earlier: std::collections::BTreeMap<String, u32>,
}

impl TargetRun {
    pub fn new(target: String, mut report: crate::RunReport) -> Self {
        trim(&mut report);
        Self {
            target,
            report,
            earlier: Default::default(),
        }
    }

    /// Folds in the run of attempt `number`, which came before this one and
    /// every attempt absorbed so far.
    pub fn absorb(&mut self, number: u32, mut attempt: crate::RunReport) {
        use crate::{ModuleState, StepState};
        trim(&mut attempt);
        for before in attempt.modules {
            let applied = before.state == ModuleState::Applied;
            let idle = |m: &crate::ModuleReport| {
                m.steps.is_empty()
                    && m.handlers.is_empty()
                    && matches!(
                        m.state,
                        ModuleState::Pending | ModuleState::Unchanged | ModuleState::NotStarted
                    )
            };
            match self
                .report
                .modules
                .iter_mut()
                .find(|m| m.name == before.name)
            {
                Some(now) if idle(now) => {
                    if applied {
                        self.earlier.insert(before.name.clone(), number);
                        *now = before;
                    }
                }
                Some(now) => {
                    for (steps, earlier) in [
                        (&mut now.steps, before.steps),
                        (&mut now.handlers, before.handlers),
                    ] {
                        let done = earlier
                            .into_iter()
                            .filter(|s| s.state == StepState::Changed);
                        for (at, step) in done.enumerate() {
                            if !steps.iter().any(|s| s.id == step.id) {
                                steps.insert(at.min(steps.len()), step);
                            }
                        }
                    }
                }
                None if applied => {
                    self.earlier.insert(before.name.clone(), number);
                    self.report.modules.push(before);
                }
                None => {}
            }
        }
        for removal in attempt.removals {
            if removal.state == StepState::Changed
                && !self
                    .report
                    .removals
                    .iter()
                    .any(|r| r.resource == removal.resource)
            {
                self.report.removals.push(removal);
            }
        }
        self.report.recount();
    }
}

/// Leaves only what a run changes or stumbled on.
fn trim(report: &mut crate::RunReport) {
    use crate::StepState;
    for m in &mut report.modules {
        m.health.clear();
        m.steps.retain(|s| {
            s.diff.is_some() || !matches!(s.state, StepState::Pending | StepState::Unchanged)
        });
        for s in m.steps.iter_mut().chain(&mut m.handlers) {
            s.output = None;
        }
    }
    report.recount();
}

/// Which layer a [`RolloutLimit`] is declared on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RolloutLimitKind {
    Module,
    Workload,
    /// A runner: how many stacks it runs at once.
    Runner,
}

/// A module's or workload's own limits across a rollout, and how much of
/// them is in use: its `parallel` counts the targets in flight and those
/// that failed (a failed target keeps its place), its `max_failures` the
/// failures charged to it. Listed for every module or workload that sets
/// either, and for any other with a failure charged to it (which stops its
/// other targets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutLimit {
    pub kind: RolloutLimitKind,
    pub name: String,
    /// Targets that may run it at once, resolved against `total`; absent
    /// when it sets no `parallel`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel: Option<u32>,
    /// Failures it tolerates before its other targets stop (0 by default).
    #[serde(default)]
    pub max_failures: u32,
    /// Targets of the rollout that run it.
    pub total: u32,
    /// Those applying or baking now.
    #[serde(default)]
    pub in_flight: u32,
    /// Those still to start.
    #[serde(default)]
    pub queued: u32,
    /// Failed targets that run it: each keeps a place of its `parallel`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub holding: Vec<String>,
    /// Failed targets whose failure is charged to it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<String>,
}

/// Hosts sharing one plan digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanGroup {
    pub digest: String,
    /// Hosts by id; a workload placement as `cluster/workload`
    /// ([`crate::placement_key`]).
    pub hosts: Vec<String>,
    pub changes: u32,
    pub removals: u32,
    pub destructive: bool,
    /// The plan, as one of `hosts` planned it. `None` when the server holds
    /// no readable copy (the counts above still come from the host's report).
    #[serde(default)]
    pub plan: Option<PlanView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutEvent {
    pub at: DateTime<Utc>,
    pub kind: String,
    pub message: String,
    /// The host, or the cluster of the placement, the event is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// The workload, when the event is about one placement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
}

/// `POST /api/v1/rollouts/{id}/approve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApproveRequest {
    pub phase: String,
    /// The plan digests being approved; the server rejects if a host's plan differs.
    pub plan_digests: Vec<String>,
    /// Approves this target's plan alone (`stack:NAME`, a host, or
    /// `cluster/workload`); absent, every plan of the phase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default)]
    pub note: String,
}

/// `POST /api/v1/rollouts/{id}/reject`: turns a rollout down while it waits
/// for approval. It ends aborted, with the reason in the audit log.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectRequest {
    /// Why; required, and recorded with the `rollout.reject` audit entry.
    pub reason: String,
}

/// `POST /api/v1/rollouts/{id}/hosts/{host}/continue`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContinueRequest {
    /// `module/check` names to waive for this host in this rollout.
    pub waive_checks: Vec<String>,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionRequest {
    #[serde(default)]
    pub note: String,
}

/// `POST /api/v1/targets/{id}/actions/{module}/{action}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunActionRequest {
    /// Required when the action asks for confirmation.
    #[serde(default)]
    pub note: String,
    /// Where an action offering the choice ([`crate::ActionInfo::instances`])
    /// runs; absent: its default. Ignored by other actions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instances: Option<crate::ActionInstances>,
}

/// `POST /api/v1/targets/{id}/steward`: move a cluster's lease to `host`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StewardRequest {
    pub host: String,
    #[serde(default)]
    pub note: String,
}

/// `POST /api/v1/{hosts|targets}/{id}/drift`: check the target for drift
/// now; for a cluster, only `workload`'s placement when named.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriftCheckRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload: Option<String>,
    #[serde(default)]
    pub note: String,
}

/// Server-sent event payloads on `GET /api/v1/events`.
// Built once and serialised at once: a host summary's size is no concern.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LiveEvent {
    HostChanged {
        host: HostSummary,
    },
    /// Something about a stack changed other than its row in a rollout:
    /// `GET /api/v1/stacks/{stack}` says what.
    StackChanged {
        stack: String,
    },
    RolloutChanged {
        rollout: RolloutSummary,
    },
    RolloutHostChanged {
        rollout_id: String,
        host: RolloutHost,
    },
    /// An entry was added to a rollout's timeline (`RolloutDetail.events`).
    RolloutTimeline {
        rollout_id: String,
        event: RolloutEvent,
    },
    RevisionAdded {
        revision: RevisionSummary,
    },
    /// A step or module of a host's run changed state (SSE event `run_progress`).
    RunProgress {
        progress: crate::run::RunProgress,
    },
    Audit {
        entry: AuditEntryRef,
    },
    /// The attention list changed (`GET /api/v1/attention`): the whole list.
    Attention {
        list: crate::attention::AttentionList,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntryRef {
    pub id: u64,
    pub at: DateTime<Utc>,
    pub action: String,
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ModuleState, RunReport, StepState};
    use serde_json::json;

    /// A step's id, state and whether it changed something.
    type Step = (&'static str, &'static str, bool);

    /// A report of `(module, state, steps)`.
    fn report(modules: &[(&str, &str, &[Step])]) -> RunReport {
        serde_json::from_value(json!({
            "id": "r", "host": "pi-1", "revision": "a", "plan_digest": "d", "state": "running",
            "updated_at": "2026-12-18T00:00:00Z",
            "counts": {"modules": crate::ModuleCounts::default(), "steps": crate::StepCounts::default()},
            "modules": modules.iter().map(|(name, state, steps)| json!({
                "name": name, "state": state,
                "steps": steps.iter().map(|(id, state, change)| json!({
                    "id": id, "kind": "file.copy", "summary": "", "state": state,
                    "diff": change.then_some("update"), "output": "noise",
                })).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        }))
        .unwrap()
    }

    fn states<'a>(t: &'a TargetRun, module: &str) -> (ModuleState, Vec<(&'a str, StepState)>) {
        let m = t.report.modules.iter().find(|m| m.name == module).unwrap();
        let steps = m.steps.iter().map(|s| (s.id.as_str(), s.state)).collect();
        (m.state, steps)
    }

    #[test]
    fn a_target_run_keeps_only_what_it_changes() {
        let t = TargetRun::new(
            "pi-1".into(),
            report(&[(
                "nomad",
                "running",
                &[
                    ("a", "unchanged", false),
                    ("b", "pending", true),
                    ("c", "blocked", false),
                ],
            )]),
        );
        let (_, steps) = states(&t, "nomad");
        assert_eq!(
            steps,
            vec![("b", StepState::Pending), ("c", StepState::Blocked)]
        );
        assert!(t.report.modules[0].steps.iter().all(|s| s.output.is_none()));
    }

    #[test]
    fn a_retry_keeps_what_the_attempt_before_it_applied() {
        let mut t = TargetRun::new(
            "pi-1".into(),
            report(&[
                ("common", "unchanged", &[("x", "unchanged", false)]),
                ("nomad", "running", &[("b", "running", true)]),
            ]),
        );
        t.absorb(
            1,
            report(&[
                ("common", "applied", &[("x", "changed", true)]),
                (
                    "nomad",
                    "failed",
                    &[("a", "changed", true), ("b", "failed", true)],
                ),
                ("late", "not_started", &[("y", "not_run", true)]),
            ]),
        );
        assert_eq!(
            states(&t, "common"),
            (ModuleState::Applied, vec![("x", StepState::Changed)])
        );
        assert_eq!(
            states(&t, "nomad"),
            (
                ModuleState::Running,
                vec![("a", StepState::Changed), ("b", StepState::Running)]
            ),
            "the current attempt's own step wins"
        );
        assert_eq!(t.earlier.get("common"), Some(&1));
        assert_eq!(t.earlier.len(), 1);
        assert!(!t.report.modules.iter().any(|m| m.name == "late"));
    }
}
