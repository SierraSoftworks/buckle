//! Terraform stacks: targets with no host or cluster of their own. A runner
//! (a host `fleet.runners` selects) plans and applies one, and the server
//! keeps its state.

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
    /// The runner (`fleet.runners`) it names.
    pub runner: String,
    /// The runner's `hosts`, as selector text.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub runner_hosts: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default)]
    pub removal: StackRemoval,
    /// How often its runner looks for drift.
    #[serde(default)]
    pub drift_seconds: u64,
}
