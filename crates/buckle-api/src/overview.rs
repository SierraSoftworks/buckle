use crate::{Fleet, PausedUnit, RevisionSummary, RolloutDetail, RolloutSummary};
use serde::{Deserialize, Serialize};

/// `GET /api/v1/overview`: what the Overview shows, in one answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Overview {
    pub fleet: Fleet,
    /// The targets of every driver, by state.
    #[serde(default)]
    pub targets: Vec<crate::StateCount>,
    /// The units on any target, by state.
    #[serde(default)]
    pub units: Vec<crate::StateCount>,
    /// The rollout in progress, or else the newest, without the text its
    /// plans write ([`crate::FleetPlan::outline`]): `GET
    /// /api/v1/rollouts/{id}` has that. `None` before the first.
    pub rollout: Option<RolloutDetail>,
    /// The newest revisions, newest first, followed by the stable one and
    /// the rollout's where they are older.
    pub revisions: Vec<RevisionSummary>,
    /// The latest rollout of each of `revisions` that has one.
    pub rollouts: Vec<RolloutSummary>,
    /// How many revisions there are in all.
    pub revisions_total: u64,
    /// The suspended modules and workloads.
    pub paused: Vec<PausedUnit>,
}
