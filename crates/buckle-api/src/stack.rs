//! Terraform stacks: targets with no host or cluster of their own. A runner
//! (a host its target's `served_by` selects) plans and applies one, and the server
//! keeps its state.

use crate::{DriftItem, HealthSummary, RolloutHost};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// What happens to a stack's resources once it leaves the repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StackRemoval {
    /// They stay, and the state is archived.
    #[default]
    Keep,
    /// They are destroyed, once an operator approves.
    Destroy,
}

/// What makes a target a stack: what the repository last declared of it,
/// which outlives the declaration so that a stack can still be removed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackInfo {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// The terraform target it runs on.
    pub runner: String,
    /// That target's `served_by`, as selector text.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub runner_hosts: String,
    #[serde(default)]
    pub removal: StackRemoval,
    /// How often its runner looks for drift.
    #[serde(default)]
    pub drift_seconds: u64,
}

/// `GET /api/v1/stacks`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StackList {
    /// By name.
    pub stacks: Vec<StackSummary>,
    /// The runners the repository declares, by name.
    pub runners: Vec<StackRunner>,
}

/// How a stack stands.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StackSummary {
    pub name: String,
    #[serde(flatten)]
    pub info: StackInfo,
    /// Whether the repository still has it. One it no longer has is listed
    /// until a rollout has destroyed it or let go of it.
    pub declared: bool,
    /// How it stands, in one state and a sentence ([`crate::Status`]).
    #[serde(default)]
    pub standing: crate::Status,
    pub health: HealthSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_at: Option<DateTime<Utc>>,
    /// What the last drift check found changed outside Buckle.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drift: Vec<DriftItem>,
    /// When its runner last looked for drift.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drift_at: Option<DateTime<Utc>>,
    /// The revision it is on; `None` before its first apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_revision: Option<String>,
    /// When the last apply that finished well did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_at: Option<DateTime<Utc>>,
    /// Its newest state; `None` when it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<StackStateRef>,
    /// How many resources it manages, once a run has said so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock: Option<StackLock>,
    /// The host that runs it, while one can.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Why no host can run it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<String>,
    /// Its part in the rollout in progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout: Option<StackRollout>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notes: String,
}

/// One state among all a stack has had.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackStateRef {
    /// A new one begins when a state is replaced or archived.
    pub generation: u32,
    /// OpenTofu's count of the state's changes.
    pub serial: u64,
}

/// The run that may change a stack, to the exclusion of others.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackLock {
    pub host: String,
    /// `apply` or `import`.
    pub operation: String,
    pub since: DateTime<Utc>,
    /// The run is over, and only the store does not have its state yet.
    #[serde(default)]
    pub finished: bool,
    /// Whether the host is connected. While it is not, the run may be going
    /// on without anyone knowing, so the lock stays.
    #[serde(default)]
    pub online: bool,
    /// The host lost the run after it had begun: nothing ends it but an
    /// operator who has looked at what it did.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unsure: bool,
}

/// A stack's row in a rollout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StackRollout {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub revision: String,
    pub phase: String,
    pub entry: RolloutHost,
}

/// A runner: the hosts that may plan and apply the stacks which name it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackRunner {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Its `hosts`, as selector text.
    pub selector: String,
    /// How many stacks it runs at once.
    pub parallel: u32,
    /// The stacks it is applying.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub applying: Vec<String>,
    pub hosts: Vec<RunnerHost>,
    /// Its units by state.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub counts: Vec<crate::StateCount>,
    #[serde(default)]
    pub standing: crate::Status,
}

/// A host a runner selects.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerHost {
    pub id: String,
    /// The OpenTofu it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opentofu: Option<String>,
    /// What keeps it from running stacks (`is offline`, `has no OpenTofu`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// `GET /api/v1/stacks/{name}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StackDetail {
    #[serde(flatten)]
    pub summary: StackSummary,
    /// What it publishes, and what is read of it but not published yet, by
    /// name.
    pub outputs: Vec<StackOutputView>,
    /// What must apply before it, as a `needs` entry says it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
    /// What needs it, whether for an output or because it says so.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needed_by: Vec<StackReader>,
    /// The addresses of the resources it manages.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub addresses: Vec<String>,
    /// The runs that changed its state, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub states: Vec<StackState>,
    /// Where the server keeps its state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<String>,
}

/// An output of a stack. With neither a value nor a fingerprint, it is not
/// published yet.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StackOutputView {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<serde_json::Value>,
    /// Stands for the value of a sensitive one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub readers: Vec<StackReader>,
}

/// What reads from a stack, or needs it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct StackReader {
    pub kind: StackReaderKind,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StackReaderKind {
    Stack,
    Module,
    Workload,
}

/// The state a run left behind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackState {
    #[serde(flatten)]
    pub state: StackStateRef,
    pub at: DateTime<Utc>,
    /// `apply` or `import`.
    pub operation: String,
    pub host: String,
    pub revision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<u32>,
}

/// `POST /api/v1/stacks/{name}/unlock`: takes the lock away from the run
/// that holds it, whose changes may then be missing from the state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnlockStack {
    /// How the operator knows that the run is over, for the audit log.
    pub reason: String,
    /// The stack's name, typed out.
    pub confirm: String,
}
