use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostStatus {
    /// Enrolled but awaiting an admin's approval.
    Pending,
    Active,
    /// Kept in the fleet but excluded from rollouts and repairs.
    Paused,
}

/// A unit an operator suspended: a module on a host, or a workload on a
/// cluster target. Rollouts, repairs, local rollback and every
/// action leave it alone until it is resumed, and its checks read
/// `paused`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PausedUnit {
    /// The host, or the cluster target.
    pub target: String,
    /// The module, or the workload.
    pub unit: String,
    /// Why, as the operator said.
    pub note: String,
    pub by: String,
    pub at: DateTime<Utc>,
    /// When the operator meant to look at it again. Passing it raises
    /// attention and changes nothing else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_at: Option<DateTime<Utc>>,
}

/// Body of `POST /units/suspend` and `POST /units/resume`: the units of
/// one `target`, or of every target `selector` matches (a host as itself,
/// a cluster as the placement of each workload, as an action rollout's
/// selector reads them).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitsRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    /// The module or workload. Absent: every workload of the clusters
    /// matched (hosts are paused whole instead).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// Workloads on clusters; otherwise modules on hosts.
    #[serde(default)]
    pub workload: bool,
    /// Kept in the audit log and shown with the unit. Required.
    #[serde(default)]
    pub note: String,
    /// Suspend only: see [`PausedUnit::review_at`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_at: Option<DateTime<Utc>>,
}

/// What `POST /units/suspend` or `POST /units/resume` did to one unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitOutcome {
    pub target: String,
    pub unit: String,
    /// The run of its `@suspend` or `@resume` hook, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    /// Why it was left as it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitsResponse {
    pub units: Vec<UnitOutcome>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Connection {
    Online,
    /// Connected with an agent of Buckle 2, which can only be upgraded: it
    /// gets no work.
    Outdated,
    Offline,
}

/// Health as the server last heard it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthSummary {
    Healthy,
    Failing,
    Held,
    Unknown,
}

/// A label only the server may set (`fleet.labels.reserved`), on one host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReservedLabel {
    pub key: String,
    /// The value set on the server; absent until an operator sets one,
    /// which a pending host needs before it can be approved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// What the agent reports for the key, when it reports one: ignored,
    /// and worth a look when it differs from `value`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported: Option<String>,
}

impl ReservedLabel {
    /// Whether the agent reports a value other than the server's.
    pub fn conflicts(&self) -> bool {
        self.reported.is_some() && self.reported != self.value
    }
}

/// The summary row of a target: a host, or (with `kind: cluster` and
/// `cluster` set) a cluster target that has no agent of its own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostSummary {
    pub id: String,
    /// `host` from servers that predate cluster targets.
    #[serde(default)]
    pub kind: crate::TargetKind,
    /// A plugin that manages no machine, and only serves other targets.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_machine: bool,
    /// The cluster half of a cluster target; absent for a host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster: Option<crate::ClusterInfo>,
    /// For a cluster: its executor and workload tally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster_status: Option<crate::ClusterStatus>,
    /// For a host: the required checks that fail, as `module/check`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failing: Vec<String>,
    /// The units whose last apply here failed, by path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<String>,
    pub status: HostStatus,
    /// How it stands, in one state and a sentence ([`crate::Status`]).
    #[serde(default)]
    pub standing: crate::Status,
    pub connection: Connection,
    /// Seed labels reported by the agent.
    pub agent_labels: BTreeMap<String, String>,
    /// Labels set by operators; win on conflict.
    pub labels: BTreeMap<String, String>,
    /// The merged view: what selectors read. A reserved label is in it only
    /// with the value set on the server.
    pub effective_labels: BTreeMap<String, String>,
    /// The labels the fleet reserves, as this host has them. Empty when the
    /// fleet reserves none, and for a cluster.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reserved_labels: Vec<ReservedLabel>,
    /// The ACL tags the server's own tailscaled verified for the host,
    /// which `target.facts.tailscale.tags` reads; absent for a host the
    /// server did not authenticate over the tailnet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_tags: Option<Vec<String>>,
    pub groups: Vec<String>,
    pub platform: Option<String>,
    pub arch: Option<String>,
    pub agent_version: Option<String>,
    pub applied_revision: Option<String>,
    pub health: HealthSummary,
    /// When the health reading was taken.
    pub health_at: Option<DateTime<Utc>>,
    pub drifted: bool,
    /// When the latest drift check reported (for a cluster, of any of its
    /// placements); absent before the first, and from older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drift_at: Option<DateTime<Utc>>,
    pub first_seen: DateTime<Utc>,
    pub last_seen: Option<DateTime<Utc>>,
    #[serde(default)]
    pub notes: String,
    /// An agent upgrade the server asked for and the agent has not yet
    /// settled. Cleared when the agent reconnects running `version`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upgrade: Option<AgentUpgrade>,
}

/// An agent upgrade requested from the server (`POST /hosts/{id}/upgrade`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentUpgrade {
    /// The release the agent was asked to install.
    pub version: String,
    pub state: UpgradeState,
    pub requested_at: DateTime<Utc>,
    pub requested_by: String,
    /// Why it failed, when it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpgradeState {
    /// Sent; the agent installs it once idle, then restarts.
    Requested,
    Failed,
}

/// `POST /api/v1/hosts/{id}/upgrade`. Without a version the agent is moved to
/// the fleet's desired agent version (`agents.desired_version`, or else the
/// server's own).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostDetail {
    #[serde(flatten)]
    pub summary: HostSummary,
    /// The facts tree.
    pub facts: serde_json::Value,
    pub facts_at: Option<DateTime<Utc>>,
    /// It has too many units to say all there is of each at once: this is
    /// without their resources, workloads and actions, and with the checks
    /// of failing ones only. `?unit=NAME` gives all of one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partial: bool,
    pub resources: Vec<ResourceSummary>,
    pub recent_runs: Vec<RunSummary>,
    pub health_results: Vec<HealthResultDto>,
    /// Each check the host runs now: its latest reading and how it fared in
    /// the host's recent rollouts. Empty from servers that predate it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub health_checks: Vec<HostCheck>,
    /// What the latest drift check found different from the applied revision,
    /// one entry per drifted resource. Empty when the host has not drifted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drift: Vec<DriftItem>,
    /// The newest run on this host, module by module and step by step (live
    /// while it is applying). `GET /hosts/{id}/runs/{run}` serves older ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_run: Option<crate::run::RunReport>,
    /// For a cluster: the workloads its revision selects for it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workloads: Vec<crate::WorkloadView>,
    /// For a cluster: the host agents able to speak for it (run its
    /// workloads and operations), active hosts its `served_by` selector
    /// matches or its in-cluster executors, sorted. Empty for a host.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub executors: Vec<String>,
    /// What an operator can run on the target now, from its applied
    /// revision: each selected module's `actions:` (a cluster's: each
    /// selected workload's implicit and extra actions), in module order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<ActionInfo>,
    /// The modules (a cluster's: workloads) suspended on this target.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paused_units: Vec<PausedUnit>,
    /// How each of its units stands here, the most pressing first.
    #[serde(default)]
    pub placements: Vec<crate::PlacementState>,
    /// How many units it has: more than `placements` where they are too many
    /// to list here (`GET /units?target=` has them all).
    #[serde(default)]
    pub unit_count: u32,
}

/// An action an operator can run on a target
/// (`POST /hosts/{id}/actions/{module}/{name}`, with an
/// [`crate::ActionRequest`] note for the audit log).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionInfo {
    /// The module (or workload) declaring it.
    pub module: String,
    pub name: String,
    /// What the UI shows: the action's `name:`, else its key.
    pub label: String,
    /// The task kind it runs (`apt.upgrade`, `dispatch`, `restart` for an
    /// implicit workload action).
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Ask the operator to confirm, with a note for the audit log.
    #[serde(default)]
    pub confirm: bool,
    /// An implicit workload action (restart, stop, roll back, a Nomad
    /// task's `action` block).
    #[serde(default)]
    pub implicit: bool,
    /// Set where the operator may pick which of the workload's instances it
    /// runs in (a Nomad task action whose group may run several
    /// allocations): the default. Absent: it runs where it always does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instances: Option<ActionInstances>,
}

/// Which of a workload's instances (a Nomad task group's running
/// allocations) an action runs in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionInstances {
    /// One of them, picked by Buckle.
    #[default]
    Any,
    /// Each of them, one after another.
    All,
}

impl ActionInstances {
    pub fn as_str(self) -> &'static str {
        match self {
            ActionInstances::Any => "any",
            ActionInstances::All => "all",
        }
    }
}

/// An action and the targets offering it now
/// (`GET /api/v1/actions?selector=…`), for an action rollout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetAction {
    pub action: ActionInfo,
    /// A workload's action, offered by the clusters running it; else a host
    /// module's.
    #[serde(default)]
    pub workload: bool,
    /// The targets offering it (that the selector matches), by name.
    pub targets: Vec<String>,
}

/// The run an action request started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionStarted {
    /// The run's id (`GET /hosts/{id}/runs/{run}`).
    pub run_id: String,
}

/// One resource whose live state no longer matches what Buckle applied, as
/// the drift check (design §04, §07) reported it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriftItem {
    pub module: String,
    pub kind: String,
    pub key: String,
    /// The task's own description of the difference (`1 → 60`, `mode 0644 → 0600`).
    pub summary: String,
    /// A unified diff of redacted shadows (applied vs current), when the kind
    /// can produce one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unified: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceSummary {
    pub module: String,
    pub kind: String,
    pub key: String,
    pub revision: String,
    pub applied_at: DateTime<Utc>,
    pub removal: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSummary {
    /// Stable identifier, the key for `GET /hosts/{id}/runs/{run}`. Empty from
    /// servers that predate run reports.
    #[serde(default)]
    pub id: String,
    /// The run's state; absent from servers that predate run reports (use
    /// `outcome`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<crate::run::RunState>,
    pub revision: String,
    pub plan_digest: String,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub outcome: String,
    pub changes: u32,
    pub removals: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    /// A link to the run's trace in the configured tracing UI, when the
    /// server knows one (otherwise the UI shows `trace_id` as text).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_url: Option<String>,
    /// For an operator's action, `module/action`; absent for an apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// For an apply someone ran at the host's own command line (`buckle
    /// apply` there), their user name on the host; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<String>,
}

/// An operator's action run on one target outside any rollout, as
/// `GET /actions/runs` lists them across the fleet, newest first. An action
/// rollout's runs are its rollout's, so they are not listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionRun {
    /// The run's id, the key for `GET /hosts/{target}/runs/{id}`.
    pub id: String,
    pub target: String,
    pub kind: crate::TargetKind,
    pub module: String,
    pub action: String,
    /// What the action is called; absent for runs recorded before servers
    /// kept it (show `module/action`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Who ran it; absent for runs recorded before servers kept it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    pub state: crate::run::RunState,
    pub started_at: DateTime<Utc>,
    /// When it finished; absent while it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResultDto {
    pub scope: String,
    pub module: String,
    pub check: String,
    pub kind: String,
    pub required: bool,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub at: DateTime<Utc>,
    /// The rollout the check ran for (`baseline`, `bake` and `rollout`
    /// scopes); absent for `drift` readings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout_id: Option<String>,
}

/// One check on one host, aggregated: what it reads now and, per recent
/// rollout, how it fared while that rollout's revision was applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCheck {
    pub module: String,
    pub check: String,
    pub kind: String,
    pub required: bool,
    /// The latest reading: `pass`, `fail` or `unknown`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The scope of the latest reading (`drift`, `bake`, …).
    pub scope: String,
    pub at: DateTime<Utc>,
    /// Newest first, one entry per recent rollout the check ran under.
    #[serde(default)]
    pub history: Vec<CheckEpoch>,
}

/// How one check fared while one rollout's revision was applied on a host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckEpoch {
    /// Absent for applies outside a rollout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout_id: Option<String>,
    pub revision: String,
    /// The last reading in the epoch.
    pub status: String,
    /// The worst reading in the epoch (`fail` over `unknown` over `pass`).
    pub worst: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub first_at: DateTime<Utc>,
    pub last_at: DateTime<Utc>,
}

/// `PATCH /api/v1/hosts/{id}` and `PATCH /api/v1/targets/{id}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// A new spec for a cluster target an operator created; rejected for a
    /// host and for a cluster `buckle.yaml` declares.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster: Option<crate::ClusterSpec>,
}

/// `POST /api/v1/hosts/{id}/preview` → which groups and phase a label set yields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostPreview {
    pub effective_labels: BTreeMap<String, String>,
    pub groups: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
}

/// `GET /api/v1/fleet`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Fleet {
    pub hosts: Vec<HostSummary>,
    /// Cluster targets, declared in `buckle.yaml` or created through the API.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clusters: Vec<HostSummary>,
    /// Terraform stacks, as targets: their health and drift. What a stack
    /// is, `GET /api/v1/stacks` says.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stacks: Vec<HostSummary>,
    /// The plugins that are no target: they manage no machine, and serve
    /// others.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<HostSummary>,
    pub stable_revision: Option<String>,
    pub active_rollout: Option<String>,
    pub counts: FleetCounts,
    /// The server's own version, which agents converge to on self-update; the
    /// UI flags agents reporting a different one as version skew.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_version: Option<String>,
    /// The agent version the fleet should run: `agents.desired_version`, or
    /// else the server's own. What an upgrade without a version installs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desired_agent_version: Option<String>,
}

impl HostSummary {
    /// Whether it is a plugin and no target. One without a machine is listed
    /// as a host only while it asks to join.
    pub fn is_only_plugin(&self) -> bool {
        self.no_machine && self.status != HostStatus::Pending
    }
}

impl Fleet {
    /// Everything a rollout may target: the hosts, the clusters, then the
    /// stacks.
    pub fn targets(&self) -> impl Iterator<Item = &HostSummary> {
        self.hosts.iter().chain(&self.clusters).chain(&self.stacks)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetCounts {
    pub total: u32,
    pub online: u32,
    pub healthy: u32,
    pub failing: u32,
    pub drifted: u32,
    pub pending: u32,
    pub paused: u32,
    /// Cluster targets; not part of `total`, which counts hosts.
    #[serde(default)]
    pub clusters: u32,
}

#[cfg(test)]
mod tests {
    use crate::*;
    use serde_json::json;

    /// The fields the UI lane added are optional on the wire, so a server that
    /// predates them (or chooses not to fill them) still deserialises.
    #[test]
    fn fields_added_for_the_ui_default_when_absent() {
        let summary = json!({
            "id": "pi-1", "status": "active", "connection": "online",
            "agent_labels": {}, "labels": {}, "effective_labels": {}, "groups": [],
            "platform": null, "arch": null, "agent_version": null, "applied_revision": null,
            "health": "healthy", "health_at": null, "drifted": false,
            "first_seen": "2026-11-01T00:00:00Z", "last_seen": null
        });
        let mut detail = summary.clone();
        let extra = json!({
            "facts": {}, "facts_at": null, "resources": [],
            "recent_runs": [{
                "revision": "r", "plan_digest": "d",
                "started_at": "2026-11-01T00:00:00Z", "finished_at": "2026-11-01T00:01:00Z",
                "outcome": "success", "changes": 1, "removals": 0
            }],
            "health_results": [{
                "scope": "drift", "module": "m", "check": "c", "kind": "http",
                "required": true, "status": "pass", "at": "2026-11-01T00:00:00Z"
            }]
        });
        for (k, v) in extra.as_object().unwrap() {
            detail[k] = v.clone();
        }
        let detail: HostDetail = serde_json::from_value(detail).unwrap();
        assert!(detail.drift.is_empty());
        assert_eq!(detail.recent_runs[0].trace_url, None);
        assert_eq!(detail.health_results[0].rollout_id, None);
        assert!(detail.health_checks.is_empty());

        let fleet: Fleet = serde_json::from_value(json!({
            "hosts": [summary], "stable_revision": null, "active_rollout": null,
            "counts": FleetCounts::default()
        }))
        .unwrap();
        assert_eq!(fleet.server_version, None);
        assert_eq!(fleet.hosts[0].kind, TargetKind::Host);
        assert_eq!(fleet.hosts[0].cluster, None);
        assert!(fleet.clusters.is_empty());

        let rollout: RolloutSummary = serde_json::from_value(json!({
            "id": "42", "revision": "r", "revision_message": "m", "state": "rolling",
            "started_at": "2026-11-01T00:00:00Z", "triggered_by": "controller",
            "hosts_total": 1, "hosts_done": 0, "hosts_failed": 0
        }))
        .unwrap();
        assert_eq!(rollout.trace_url, None);
    }

    #[test]
    fn drift_items_round_trip_and_stay_off_the_wire_when_empty() {
        let item = DriftItem {
            module: "common".into(),
            kind: "sysctl.param".into(),
            key: "vm.swappiness".into(),
            summary: "1 → 60".into(),
            unified: None,
            detected_at: None,
        };
        let text = serde_json::to_string(&item).unwrap();
        assert!(!text.contains("unified"));
        assert_eq!(serde_json::from_str::<DriftItem>(&text).unwrap(), item);
    }
}
