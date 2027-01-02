//! End-to-end scenarios: one real server, real agents, the production engine
//! over fake hosts, driven and observed through the HTTP API, SSE and the
//! agents' own state. One binary, so the expensive link happens once.

mod auto_trigger;
mod cluster;
mod common;
mod drift;
mod durability;
mod enrolment;
mod failures;
mod fleet_plan;
mod gaps;
mod health_gating;
mod local_rollback;
mod outside;
mod outside_access;
mod outside_rollouts;
mod phased;
mod reports;
mod sdk;
mod secrets;
#[cfg(unix)]
mod stacks;
mod staleness;
mod suspend;
mod unchanged;
