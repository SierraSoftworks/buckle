//! Placements: one unit on one target, and how it stands there. They are
//! listed a page at a time, since a fleet can have thousands.

use crate::{State, Status};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// A unit on a target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementState {
    pub target: String,
    /// The unit's path (`nomad/web`).
    pub unit: String,
    pub standing: Status,
    /// The revision it last applied from, or that is being applied where it
    /// never did.
    pub revision: String,
    /// The rollout that did; none for what an upgrade from 2.x found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout_id: Option<String>,
    /// When it last applied; none where it never did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_at: Option<DateTime<Utc>>,
}

/// How many there are in one state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateCount {
    pub state: State,
    pub count: u32,
}

/// A page of placements (`GET /placements`), the most pressing first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementList {
    pub items: Vec<PlacementState>,
    /// What to pass as `after` for the next page; none on the last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    /// All that the filters but `state` leave, by state.
    pub counts: Vec<StateCount>,
}

/// A unit and where it is (`GET /units`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitState {
    pub unit: String,
    /// The most pressing of its placements'.
    pub standing: Status,
    /// How many targets it is on.
    pub targets: u32,
    /// The target, where it is on one alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Its placements by state.
    pub counts: Vec<StateCount>,
}

/// A page of units, the most pressing first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitList {
    pub items: Vec<UnitState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    pub counts: Vec<StateCount>,
    /// The drivers that any unit has, whatever was asked for.
    #[serde(default)]
    pub drivers: Vec<String>,
}

/// A unit by itself (`GET /units/{driver}/{name}`). Where it is, and how it
/// stands there, is `GET /placements?unit=`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UnitDetail {
    pub unit: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Whether the repository still has it.
    pub declared: bool,
    /// The most pressing of its placements'.
    pub standing: Status,
    pub targets: u32,
    /// Its placements by state.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub counts: Vec<StateCount>,
    /// How many of its resources changed outside Buckle.
    #[serde(default)]
    pub drifted: u32,
    /// The rollout that is changing it, or the one in which it last failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout: Option<String>,
    /// What has to be done before it, as `needs` says it, outputs that it
    /// reads included.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
    /// The units that need it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needed_by: Vec<String>,
    /// The targets that need it for every unit on them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needed_by_targets: Vec<String>,
    /// The kinds of what it declares, in order, each once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub manages: Vec<String>,
    /// What becomes of it where it is removed, where its driver gives a choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removal: Option<String>,
    /// What an operator can have it do.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<crate::ActionInfo>,
    /// Where a run holds it, for a driver that locks each unit on its target.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locks: Vec<UnitLock>,
}

/// The run that may change a unit on one target, to the exclusion of others.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitLock {
    pub target: String,
    #[serde(flatten)]
    pub lock: crate::StackLock,
}

/// `POST /api/v1/units/{driver}/{name}/unlock`: takes the lock away from the
/// run that holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnlockUnit {
    pub target: String,
    /// How the operator knows that the run is over, for the audit log.
    pub reason: String,
    /// The unit's name, typed out.
    pub confirm: String,
}

/// What changed since a page last asked (`GET /changes?since=`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Changes {
    /// What to pass as `since` next time.
    pub next: String,
    /// What was asked for is too long ago to say: the page has to be loaded
    /// again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reset: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub placements: Vec<PlacementState>,
    /// The targets that changed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<crate::HostSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rollouts: Vec<crate::RolloutSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gone: Vec<Gone>,
    /// Every unit by state, as `GET /overview` has them, once any placement
    /// changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_counts: Option<Vec<StateCount>>,
    /// Every target by state, once any target changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_counts: Option<Vec<StateCount>>,
}

/// A record that is there no more.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Gone {
    Placement { target: String, unit: String },
    Target { id: String },
    Rollout { id: String },
}
