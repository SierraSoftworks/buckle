//! Rollouts and their per-host rows.

use super::cache::Caches;
use super::plans::{PlanDoc, Plans};
use super::{db_error, from_json, parse_ts, parse_ts_opt, to_json, ts};
use crate::rollout::model::HostPhase;
pub use crate::rollout::model::{RolloutHostRecord, RolloutRecord};
use buckle_api::{ChangeCounts, RolloutState};
use buckle_core::Result;
use rusqlite::{Connection, OptionalExtension, Row, params};

/// Repository over `rollouts` and `rollout_hosts`.
pub struct Rollouts<'c> {
    conn: &'c Connection,
    caches: &'c Caches,
}

/// How far a rollout's rows are, without reading them.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub total: u32,
    pub done: u32,
    pub failed: u32,
}

impl Progress {
    /// Counts `n` more rows in `state`.
    pub fn add(&mut self, state: HostPhase, n: u32) {
        self.total += n;
        match state {
            HostPhase::Healthy | HostPhase::RolledBack => self.done += n,
            HostPhase::Failed => self.failed += n,
            _ => {}
        }
    }

    pub fn of(rows: &[RolloutHostRecord]) -> Self {
        let mut out = Self::default();
        for row in rows {
            out.add(row.state, 1);
        }
        out
    }
}

/// Whether the controller still works on the rollout: it has not ended, or
/// it completed with its stragglers stage open.
fn is_live(r: &RolloutRecord) -> bool {
    match r.state {
        RolloutState::RolledBack | RolloutState::Aborted | RolloutState::Skipped => false,
        RolloutState::Completed => r.runtime.stragglers_open,
        _ => true,
    }
}

pub(crate) fn state_str(s: RolloutState) -> String {
    match serde_json::to_value(s) {
        Ok(serde_json::Value::String(s)) => s,
        _ => "detected".into(),
    }
}

fn parse_state(s: &str) -> Result<RolloutState> {
    from_json(&format!("\"{s}\""))
}

const R_COLUMNS: &str =
    "id, revision, state, policy, started_at, finished_at, triggered_by, detail";

type RawRollout = (
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    String,
    String,
);

fn r_row(r: &Row<'_>) -> rusqlite::Result<RawRollout> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
    ))
}

fn r_record(raw: RawRollout) -> Result<RolloutRecord> {
    let (id, revision, state, policy, started, finished, triggered_by, detail) = raw;
    Ok(RolloutRecord {
        id,
        revision,
        state: parse_state(&state)?,
        policy: from_json(&policy)?,
        started_at: parse_ts(&started)?,
        finished_at: parse_ts_opt(finished)?,
        triggered_by,
        runtime: from_json(&detail)?,
    })
}

/// The newest placement row of each workload on cluster `?1`, where it
/// applied (baking or healthy). Each workload's newest row is one seek of
/// `rollout_hosts_workload`, so the cost follows the workloads, not the
/// rollout history (every health report and fleet view asks for it).
const NEWEST_PLACEMENTS: &str = "FROM rollout_hosts WHERE rowid IN (\
     SELECT (SELECT x.rowid FROM rollout_hosts x WHERE x.host = ?1 AND x.workload = w.workload \
             ORDER BY x.created_at DESC, x.rowid DESC LIMIT 1) \
     FROM (SELECT DISTINCT workload FROM rollout_hosts WHERE host = ?1 AND workload != '') w) \
     AND state IN ('baking', 'healthy')";

const H_COLUMNS: &str = "rollout, host, workload, phase, wave, state, plan_digest, plan, result, health, created_at, updated_at, detail";

type RawHost = (
    String,
    String,
    String,
    String,
    Option<u32>,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
    String,
);

fn h_row(r: &Row<'_>) -> rusqlite::Result<RawHost> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
        r.get(8)?,
        r.get(9)?,
        r.get(10)?,
        r.get(11)?,
        r.get(12)?,
    ))
}

fn h_record(raw: RawHost) -> Result<RolloutHostRecord> {
    let (
        rollout,
        host,
        workload,
        phase,
        wave,
        state,
        digest,
        plan,
        result,
        health,
        created,
        updated,
        detail,
    ) = raw;
    Ok(RolloutHostRecord {
        rollout,
        host,
        workload,
        phase,
        wave,
        state: HostPhase::parse(&state).ok_or_else(|| {
            buckle_core::error::system(
                format!("A rollout host row has an unknown state '{state}'."),
                &["The database may be from an incompatible Buckle version."],
            )
        })?,
        plan_digest: digest,
        plan: plan.map(PlanDoc::stored),
        result: result.as_deref().map(from_json).transpose()?,
        health: health.as_deref().map(from_json).transpose()?,
        created_at: parse_ts(&created)?,
        updated_at: parse_ts(&updated)?,
        runtime: from_json(&detail)?,
    })
}

/// Parses rollout rows, skipping (and logging by id) any that cannot be
/// read, so one corrupt row cannot stop the controller from starting.
fn readable_rollouts(rows: Vec<RawRollout>) -> Vec<RolloutRecord> {
    rows.into_iter()
        .filter_map(|raw| {
            let id = raw.0.clone();
            r_record(raw)
                .map_err(|e| {
                    tracing::error!(rollout = %id, error = %e, "skipping a rollout row that cannot be read");
                })
                .ok()
        })
        .collect()
}

impl<'c> Rollouts<'c> {
    pub(super) fn new(conn: &'c Connection, caches: &'c Caches) -> Self {
        Self { conn, caches }
    }

    fn plans(&self) -> Plans<'c> {
        Plans::new(self.conn, self.caches)
    }

    /// Inserts or replaces the rollout row.
    pub fn save(&self, r: &RolloutRecord) -> Result<()> {
        self.conn
            .execute(
                &format!("INSERT INTO rollouts ({R_COLUMNS}, live) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) ON CONFLICT(id) DO UPDATE SET state = excluded.state, policy = excluded.policy, finished_at = excluded.finished_at, detail = excluded.detail, live = excluded.live, changes = CASE WHEN excluded.live THEN NULL ELSE changes END"),
                params![
                    r.id,
                    r.revision,
                    state_str(r.state),
                    to_json(&r.policy)?,
                    ts(r.started_at),
                    r.finished_at.map(ts),
                    r.triggered_by,
                    to_json(&r.runtime)?,
                    is_live(r),
                ],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// The rollout, if known.
    pub fn get(&self, id: &str) -> Result<Option<RolloutRecord>> {
        self.conn
            .query_row(
                &format!("SELECT {R_COLUMNS} FROM rollouts WHERE id = ?1"),
                params![id],
                r_row,
            )
            .optional()
            .map_err(db_error)?
            .map(r_record)
            .transpose()
    }

    /// The ids of rollouts named `name`, newest first: the candidates sharing
    /// its id prefix, narrowed to those whose full name matches.
    pub fn ids_named(&self, name: &buckle_api::RolloutName) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id FROM rollouts WHERE id >= ?1 AND id < ?1 || '~' ORDER BY started_at DESC, rowid DESC",
            )
            .map_err(db_error)?;
        let ids = stmt
            .query_map(params![name.id_prefix()], |r| r.get::<_, String>(0))
            .map_err(db_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_error)?;
        Ok(ids
            .into_iter()
            .filter(|id| buckle_api::RolloutName::of(id).as_ref() == Some(name))
            .collect())
    }

    /// Newest first.
    pub fn list(&self, limit: u32, offset: u32) -> Result<Vec<RolloutRecord>> {
        let mut stmt = self
            .conn
            .prepare(&format!(
                "SELECT {R_COLUMNS} FROM rollouts ORDER BY started_at DESC, rowid DESC LIMIT ?1 OFFSET ?2"
            ))
            .map_err(db_error)?;
        let rows = stmt
            .query_map(params![limit, offset], r_row)
            .map_err(db_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_error)?;
        Ok(readable_rollouts(rows))
    }

    /// Total number of rollouts.
    pub fn count(&self) -> Result<u64> {
        self.conn
            .query_row("SELECT COUNT(*) FROM rollouts", [], |r| r.get::<_, i64>(0))
            .map(|n| n as u64)
            .map_err(db_error)
    }

    /// How far the rollout's rows are.
    pub fn progress(&self, rollout: &str) -> Result<Progress> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT state, COUNT(*) FROM rollout_hosts WHERE rollout = ?1 GROUP BY state",
            )
            .map_err(db_error)?;
        let rows = stmt
            .query_map(params![rollout], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?))
            })
            .map_err(db_error)?;
        let mut out = Progress::default();
        for row in rows {
            let (state, n) = row.map_err(db_error)?;
            if let Some(state) = HostPhase::parse(&state) {
                out.add(state, n);
            }
        }
        Ok(out)
    }

    /// What an ended rollout changed, once worked out ([`Self::set_changes`]):
    /// `Some(None)` when it changed nothing anyone planned.
    pub fn changes(&self, rollout: &str) -> Result<Option<Option<ChangeCounts>>> {
        self.conn
            .prepare_cached("SELECT changes FROM rollouts WHERE id = ?1")
            .and_then(|mut s| {
                s.query_row(params![rollout], |r| r.get::<_, Option<String>>(0))
                    .optional()
            })
            .map_err(db_error)?
            .flatten()
            .as_deref()
            .map(from_json)
            .transpose()
    }

    /// Keeps what an ended rollout changed. One the controller still works
    /// on keeps nothing: its plans may yet change.
    pub fn set_changes(&self, rollout: &str, changes: Option<ChangeCounts>) -> Result<()> {
        self.conn
            .execute(
                "UPDATE rollouts SET changes = ?2 WHERE id = ?1 AND live = 0",
                params![rollout, to_json(&changes)?],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// Rollouts that ended without [`Self::changes`], newest first.
    pub fn untallied(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM rollouts WHERE changes IS NULL AND live = 0 ORDER BY started_at DESC")
            .map_err(db_error)?;
        stmt.query_map([], |r| r.get(0))
            .map_err(db_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_error)
    }

    /// Rollouts the controller must keep in memory: everything not terminal,
    /// plus completed rollouts whose stragglers stage is open. Oldest first.
    pub fn live(&self) -> Result<Vec<RolloutRecord>> {
        let mut stmt = self
            .conn
            .prepare_cached(&format!(
                "SELECT {R_COLUMNS} FROM rollouts WHERE live = 1 ORDER BY started_at, rowid"
            ))
            .map_err(db_error)?;
        let rows = stmt
            .query_map([], r_row)
            .map_err(db_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_error)?;
        Ok(readable_rollouts(rows))
    }

    /// The rollout in progress, if one is: the newest active one.
    pub fn active(&self) -> Result<Option<RolloutRecord>> {
        Ok(self.live()?.into_iter().rfind(|r| r.is_active()))
    }

    /// The latest rollout of a revision. Action rollouts record the
    /// revision they ran under but roll none of it out, so they are not one.
    pub fn latest_for_revision(&self, revision: &str) -> Result<Option<RolloutRecord>> {
        self.conn
            .query_row(
                &format!("SELECT {R_COLUMNS} FROM rollouts WHERE revision = ?1 AND json_extract(detail, '$.action') IS NULL ORDER BY started_at DESC, rowid DESC LIMIT 1"),
                params![revision],
                r_row,
            )
            .optional()
            .map_err(db_error)?
            .map(r_record)
            .transpose()
    }

    /// Inserts or replaces a row (a host's, or one placement of a cluster's),
    /// with the plan documents it names.
    pub fn save_host(&self, h: &RolloutHostRecord) -> Result<()> {
        let earlier = h.runtime.earlier.iter().filter_map(|a| a.plan.as_ref());
        for plan in h.plan.iter().chain(earlier) {
            self.plans().save(plan)?;
        }
        self.conn
            .execute(
                &format!("INSERT INTO rollout_hosts ({H_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13) ON CONFLICT(rollout, host, workload) DO UPDATE SET phase = excluded.phase, wave = excluded.wave, state = excluded.state, plan_digest = excluded.plan_digest, plan = excluded.plan, result = excluded.result, health = excluded.health, updated_at = excluded.updated_at, detail = excluded.detail"),
                params![
                    h.rollout,
                    h.host,
                    h.workload,
                    h.phase,
                    h.wave,
                    h.state.as_str(),
                    h.plan_digest,
                    h.plan.as_ref().map(PlanDoc::id),
                    h.result.as_ref().map(to_json).transpose()?,
                    h.health.as_ref().map(to_json).transpose()?,
                    ts(h.created_at),
                    ts(h.updated_at),
                    to_json(&h.runtime)?,
                ],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// Every host row of a rollout, in insertion order, without the plan
    /// documents they name ([`super::Db::plans`]).
    pub fn hosts(&self, rollout: &str) -> Result<Vec<RolloutHostRecord>> {
        let mut stmt = self
            .conn
            .prepare(&format!(
                "SELECT {H_COLUMNS} FROM rollout_hosts WHERE rollout = ?1 ORDER BY rowid"
            ))
            .map_err(db_error)?;
        let rows = stmt
            .query_map(params![rollout], h_row)
            .map_err(db_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_error)?;
        let mut hosts: Vec<RolloutHostRecord> = rows
            .into_iter()
            .filter_map(|raw| {
                let (rollout, host) = (raw.0.clone(), raw.1.clone());
                h_record(raw)
                    .map_err(|e| {
                        tracing::error!(rollout = %rollout, host = %host, error = %e, "skipping a rollout host row that cannot be read");
                    })
                    .ok()
            })
            .collect();
        for h in &mut hosts {
            self.fill_planned(h)?;
        }
        Ok(hosts)
    }

    /// Works out what the plan of a row changes where the row was written
    /// before rows kept that (`runtime.planned`) and something still goes by
    /// it: the row is under way, or it failed.
    fn fill_planned(&self, h: &mut RolloutHostRecord) -> Result<()> {
        let settled = h.state.finished() && h.state != HostPhase::Failed;
        if h.runtime.planned.is_none() && h.plan.is_some() && !settled {
            let plan = self.plans().read(h.plan.as_ref())?;
            h.runtime.planned = plan.map(|p| crate::rollout::planned(&p));
        }
        Ok(())
    }

    /// The row of `host` in `rollout`: the host's own, or, with `workload`,
    /// that placement's (an empty `workload` is a host's or a whole
    /// cluster's row).
    pub fn host(
        &self,
        rollout: &str,
        host: &str,
        workload: &str,
    ) -> Result<Option<RolloutHostRecord>> {
        let raw = self
            .conn
            .query_row(
                &format!("SELECT {H_COLUMNS} FROM rollout_hosts WHERE rollout = ?1 AND host = ?2 AND workload = ?3"),
                params![rollout, host, workload],
                h_row,
            )
            .optional()
            .map_err(db_error)?;
        raw.map(h_record).transpose()
    }

    /// The row of `host` in `rollout` whose plan is `plan_digest`: the one a
    /// run of that plan belongs to (a cluster rolled by placements has a row,
    /// with a plan of its own, per workload).
    pub fn host_by_plan(
        &self,
        rollout: &str,
        host: &str,
        plan_digest: &str,
    ) -> Result<Option<RolloutHostRecord>> {
        let raw = self
            .conn
            .query_row(
                &format!("SELECT {H_COLUMNS} FROM rollout_hosts WHERE rollout = ?1 AND host = ?2 AND plan_digest = ?3 ORDER BY rowid LIMIT 1"),
                params![rollout, host, plan_digest],
                h_row,
            )
            .optional()
            .map_err(db_error)?;
        raw.map(h_record).transpose()
    }

    /// The plan `plan_digest` of `host` in `rollout`: a row's current plan,
    /// else one a row applied in an earlier attempt or step.
    pub fn plan_of(&self, rollout: &str, host: &str, plan_digest: &str) -> Result<Option<PlanDoc>> {
        if let Some(plan) = self
            .host_by_plan(rollout, host, plan_digest)?
            .and_then(|h| h.plan)
        {
            return Ok(Some(plan));
        }
        Ok(self
            .hosts(rollout)?
            .into_iter()
            .filter(|h| h.host == host)
            .flat_map(|h| h.runtime.earlier)
            .find(|a| a.digest == plan_digest)
            .and_then(|a| a.plan))
    }

    /// The rollout whose plan `plan_digest` `host` is about to apply or
    /// applying: the newest one holding that plan for the host in a state
    /// that leads to an apply. Used to attach a run to its rollout.
    pub fn applying_with_plan(&self, host: &str, plan_digest: &str) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT rh.rollout FROM rollout_hosts rh JOIN rollouts r ON r.id = rh.rollout WHERE rh.host = ?1 AND rh.plan_digest = ?2 AND rh.state IN ('planned', 'baseline', 'held', 'draining', 'applying', 'rolling_back') ORDER BY r.started_at DESC, rh.rowid DESC LIMIT 1",
                params![host, plan_digest],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_error)
    }

    /// Removes a target's rows (a forgotten host; every placement of a
    /// forgotten cluster).
    pub fn delete_host(&self, rollout: &str, host: &str) -> Result<()> {
        self.conn
            .execute(
                "DELETE FROM rollout_hosts WHERE rollout = ?1 AND host = ?2",
                params![rollout, host],
            )
            .map_err(db_error)?;
        Ok(())
    }
}

impl Rollouts<'_> {
    /// The revisions rollouts currently ask `host` to fetch: the target of
    /// every rollout that is not rolled back or aborted and has a row for the
    /// host (the rollout's revision, the host row's own target, which is the
    /// stable revision in the stragglers stage, and the previous stable
    /// revision a rollback sends it to). Rows that cannot be read are skipped.
    pub fn revisions_for_host(&self, host: &str) -> Result<std::collections::BTreeSet<String>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT r.id, r.revision, r.state, r.policy, r.started_at, r.finished_at, r.triggered_by, r.detail, h.detail \
                 FROM rollout_hosts h JOIN rollouts r ON r.id = h.rollout \
                 WHERE h.host = ?1 AND r.state NOT IN ('rolled_back', 'aborted', 'skipped')",
            )
            .map_err(db_error)?;
        let rows = stmt
            .query_map(params![host], |r| Ok((r_row(r)?, r.get::<_, String>(8)?)))
            .map_err(db_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_error)?;
        let mut out = std::collections::BTreeSet::new();
        for (raw, host_detail) in rows {
            let id = raw.0.clone();
            let record = match r_record(raw) {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!(rollout = %id, error = %e, "skipping a rollout row that cannot be read");
                    continue;
                }
            };
            if record.is_terminal() && !record.runtime.stragglers_open {
                continue;
            }
            out.insert(record.revision.clone());
            if let Some(prev) = &record.runtime.previous_stable {
                out.insert(prev.clone());
            }
            if let Ok(rt) = from_json::<crate::rollout::model::HostRuntime>(&host_detail)
                && !rt.revision.is_empty()
            {
                out.insert(rt.revision);
            }
        }
        Ok(out)
    }

    /// The most recent healthy row for a host (what it last converged to).
    pub fn latest_healthy_for_host(&self, host: &str) -> Result<Option<RolloutHostRecord>> {
        self.conn
            .query_row(
                &format!("SELECT {H_COLUMNS} FROM rollout_hosts WHERE host = ?1 AND state = 'healthy' ORDER BY updated_at DESC LIMIT 1"),
                params![host],
                h_row,
            )
            .optional()
            .map_err(db_error)?
            .map(h_record)
            .transpose()
    }

    /// What a target last converged to, row by row: a host's (or a whole
    /// cluster's) latest healthy row, and for a cluster rolled by placements
    /// the latest healthy row of each workload, newest first.
    pub fn latest_healthy_rows_for_host(&self, host: &str) -> Result<Vec<RolloutHostRecord>> {
        let mut stmt = self
            .conn
            .prepare(&format!(
                "SELECT {H_COLUMNS} FROM rollout_hosts h WHERE host = ?1 AND state = 'healthy' \
                 AND updated_at = (SELECT MAX(updated_at) FROM rollout_hosts x WHERE x.host = h.host AND x.workload = h.workload AND x.state = 'healthy') \
                 ORDER BY updated_at DESC, rowid DESC"
            ))
            .map_err(db_error)?;
        let rows = stmt
            .query_map(params![host], h_row)
            .map_err(db_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_error)?;
        rows.into_iter().map(h_record).collect()
    }

    /// The workloads cluster `host` no longer runs: those whose newest
    /// placement row is a removal that applied (baking or healthy). A
    /// workload added back has a newer row and runs again.
    pub fn removed_workloads(&self, host: &str) -> Result<std::collections::BTreeSet<String>> {
        let mut stmt = self
            .conn
            .prepare_cached(&format!("SELECT workload, detail {NEWEST_PLACEMENTS}"))
            .map_err(db_error)?;
        let rows = stmt
            .query_map(params![host], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(db_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_error)?;
        let mut out = std::collections::BTreeSet::new();
        for (workload, detail) in rows {
            if from_json::<Removal>(&detail)?.removal {
                out.insert(workload);
            }
        }
        Ok(out)
    }
}

/// The part of a row's checkpoint [`Rollouts::removed_workloads`] reads.
#[derive(serde::Deserialize)]
struct Removal {
    #[serde(default)]
    removal: bool,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::Store;
    use super::*;
    use crate::rollout::model::{HostRuntime, RolloutRuntime};

    pub(crate) fn rollout(id: &str, revision: &str, state: RolloutState) -> RolloutRecord {
        RolloutRecord {
            id: id.into(),
            revision: revision.into(),
            state,
            policy: Default::default(),
            started_at: chrono::Utc::now(),
            finished_at: None,
            triggered_by: "controller".into(),
            runtime: RolloutRuntime {
                previous_stable: Some("old".into()),
                ..Default::default()
            },
        }
    }

    pub(crate) fn host_row(rollout: &str, host: &str, revision: &str) -> RolloutHostRecord {
        RolloutHostRecord {
            rollout: rollout.into(),
            host: host.into(),
            workload: String::new(),
            phase: "all".into(),
            wave: None,
            state: HostPhase::PlanPending,
            plan_digest: None,
            plan: None,
            result: None,
            health: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            runtime: HostRuntime {
                revision: revision.into(),
                ..Default::default()
            },
        }
    }

    /// A placement row of `workload` on cluster `c`, created `at` minutes in.
    fn placement(
        rollout: &str,
        workload: &str,
        state: HostPhase,
        removal: bool,
        at: i64,
    ) -> RolloutHostRecord {
        let mut h = host_row(rollout, "c", "r");
        h.workload = workload.into();
        h.state = state;
        h.runtime.removal = removal;
        h.created_at += chrono::Duration::minutes(at);
        h
    }

    #[rstest::rstest]
    #[case::applied_removal(vec![("w", HostPhase::Healthy, false, 0), ("w", HostPhase::Healthy, true, 1)], true)]
    #[case::removal_baking(vec![("w", HostPhase::Baking, true, 0)], true)]
    #[case::removal_not_applied(vec![("w", HostPhase::Planned, true, 0)], false)]
    #[case::removal_failed(vec![("w", HostPhase::Failed, true, 0)], false)]
    #[case::removal_rolled_back(vec![("w", HostPhase::RolledBack, true, 0)], false)]
    #[case::added_back(vec![("w", HostPhase::Healthy, true, 0), ("w", HostPhase::Planned, false, 1)], false)]
    #[case::never_removed(vec![("w", HostPhase::Healthy, false, 0)], false)]
    #[tokio::test]
    async fn a_workload_is_removed_once_its_newest_row_applied_a_removal(
        #[case] rows: Vec<(&'static str, HostPhase, bool, i64)>,
        #[case] removed: bool,
    ) {
        let store = Store::in_memory().await.unwrap();
        let got = store
            .call(move |db| {
                for (i, (workload, state, removal, at)) in rows.into_iter().enumerate() {
                    let id = format!("ro-{i}");
                    db.rollouts()
                        .save(&rollout(&id, "r", RolloutState::Rolling))?;
                    db.rollouts()
                        .save_host(&placement(&id, workload, state, removal, at))?;
                }
                db.rollouts().removed_workloads("c")
            })
            .await
            .unwrap();
        assert_eq!(got.contains("w"), removed, "{got:?}");
    }

    /// Health reports and fleet views look removed workloads up: the lookup
    /// must seek each workload's newest row, never scan or sort the history.
    #[tokio::test]
    async fn newest_placements_are_found_by_index_not_by_scan() {
        let store = Store::in_memory().await.unwrap();
        let plan: Vec<String> = store
            .call(|db| {
                let mut stmt = db
                    .conn()
                    .prepare(&format!(
                        "EXPLAIN QUERY PLAN SELECT rowid {NEWEST_PLACEMENTS}"
                    ))
                    .map_err(db_error)?;
                stmt.query_map(params!["c"], |r| r.get::<_, String>(3))
                    .map_err(db_error)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(db_error)
            })
            .await
            .unwrap();
        assert!(
            plan.iter().all(
                |step| !step.contains("TEMP B-TREE") && !step.starts_with("SCAN rollout_hosts")
            ),
            "{plan:#?}"
        );
    }

    #[tokio::test]
    async fn corrupt_rows_are_skipped_rather_than_failing_the_load() {
        let store = Store::in_memory().await.unwrap();
        let (live, listed, hosts) = store
            .call(|db| {
                db.rollouts()
                    .save(&rollout("good", "a", RolloutState::Rolling))?;
                db.rollouts().save_host(&host_row("good", "pi-1", "a"))?;
                db.rollouts().save_host(&host_row("good", "pi-2", "a"))?;
                db.rollouts()
                    .save(&rollout("bad", "b", RolloutState::Rolling))?;
                db.conn()
                    .execute_batch(
                        "UPDATE rollouts SET state = 'exploded' WHERE id = 'bad'; \
                         UPDATE rollout_hosts SET detail = '{not json' WHERE host = 'pi-2';",
                    )
                    .map_err(crate::store::db_error)?;
                Ok((
                    db.rollouts().live()?,
                    db.rollouts().list(10, 0)?,
                    db.rollouts().hosts("good")?,
                ))
            })
            .await
            .unwrap();
        assert_eq!(
            live.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["good"]
        );
        assert_eq!(listed.len(), 1);
        assert_eq!(
            hosts.iter().map(|h| h.host.as_str()).collect::<Vec<_>>(),
            vec!["pi-1"]
        );
    }

    #[tokio::test]
    async fn a_revisions_latest_rollout_is_never_an_action_run_under_it() {
        let store = Store::in_memory().await.unwrap();
        let latest = store
            .call(|db| {
                db.rollouts()
                    .save(&rollout("apply", "rev", RolloutState::Completed))?;
                let mut action = rollout("action", "rev", RolloutState::Baking);
                action.started_at += chrono::Duration::minutes(5);
                action.runtime.action = Some(crate::rollout::model::RolloutAction {
                    module: "m".into(),
                    action: "a".into(),
                    label: "A".into(),
                    confirm: false,
                    selector: None,
                    instances: None,
                    schedule: None,
                    auto_approve: false,
                });
                db.rollouts().save(&action)?;
                db.rollouts().latest_for_revision("rev")
            })
            .await
            .unwrap();
        assert_eq!(latest.map(|r| r.id).as_deref(), Some("apply"));
    }

    #[tokio::test]
    async fn a_host_is_entitled_to_the_revisions_its_live_rollouts_name() {
        let store = Store::in_memory().await.unwrap();
        let revisions = store
            .call(|db| {
                db.rollouts()
                    .save(&rollout("r1", "new", RolloutState::Rolling))?;
                db.rollouts().save_host(&host_row("r1", "pi-1", "new"))?;
                db.rollouts()
                    .save(&rollout("r2", "dead", RolloutState::Aborted))?;
                db.rollouts().save_host(&host_row("r2", "pi-1", "dead"))?;
                db.rollouts()
                    .save(&rollout("r3", "other", RolloutState::Rolling))?;
                db.rollouts().save_host(&host_row("r3", "pi-2", "other"))?;
                db.rollouts().revisions_for_host("pi-1")
            })
            .await
            .unwrap();
        assert_eq!(
            revisions.into_iter().collect::<Vec<_>>(),
            vec!["new".to_string(), "old".to_string()]
        );
    }

    /// Rows written when each carried its plans keep them, as documents.
    #[tokio::test]
    async fn the_migration_moves_plans_out_of_their_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("buckle.db");
        let store = Store::open_with(&path, &crate::store::MIGRATIONS[..21])
            .await
            .unwrap();
        store
            .call(|db| {
                let at = "2026-01-01T00:00:00Z";
                let rollouts = [
                    ("running", "rolling", r#"{"phases": []}"#),
                    ("ended", "completed", r#"{"phases": []}"#),
                    ("straggling", "completed", r#"{"phases": [], "stragglers_open": true}"#),
                    ("failed", "aborted", r#"{"phases": []}"#),
                ];
                for (id, state, detail) in rollouts {
                    db.conn()
                        .execute(
                            "INSERT INTO rollouts (id, revision, state, policy, started_at, triggered_by, detail) VALUES (?1, 'r', ?2, '{}', ?3, 'git', ?4)",
                            params![id, state, at, detail],
                        )
                        .map_err(db_error)?;
                }
                let earlier = r#"{"revision": "r", "earlier": [
                    {"attempt": 1, "digest": "d1", "state": "failed", "at": "2026-01-01T00:00:00Z", "plan": {"n": 1}},
                    {"attempt": 2, "digest": "d2", "state": "failed", "at": "2026-01-01T00:00:00Z"}
                ]}"#;
                let rows = [
                    ("retried", Some(r#"{"n": 3}"#), earlier),
                    ("planless", None, r#"{"revision": "r"}"#),
                    ("null", Some("null"), r#"{"revision": "r"}"#),
                    ("corrupt", Some(r#"{"n": 4}"#), "{not json"),
                ];
                for (host, plan, detail) in rows {
                    db.conn()
                        .execute(
                            "INSERT INTO rollout_hosts (rollout, host, workload, phase, state, plan, created_at, updated_at, detail) VALUES ('running', ?1, '', 'p', 'planned', ?2, ?3, ?3, ?4)",
                            params![host, plan, at, detail],
                        )
                        .map_err(db_error)?;
                }
                Ok(())
            })
            .await
            .unwrap();
        drop(store);

        let store = Store::open(&path).await.unwrap();
        store
            .read(|db| {
                let text = |plan: &Option<PlanDoc>| match plan {
                    Some(doc) => db.plans().text(doc),
                    None => Ok(None),
                };
                let mut live: Vec<_> = db.rollouts().live()?.into_iter().map(|r| r.id).collect();
                live.sort();
                assert_eq!(live, ["running", "straggling"]);

                let row = |host: &str| db.rollouts().host("running", host, "");
                let retried = row("retried")?.unwrap();
                assert_eq!(text(&retried.plan)?.as_deref(), Some(r#"{"n": 3}"#));
                let [first, second] = retried.runtime.earlier.as_slice() else {
                    panic!("two earlier attempts: {:?}", retried.runtime.earlier);
                };
                let first = serde_json::from_str::<serde_json::Value>(&text(&first.plan)?.unwrap());
                assert_eq!(first.unwrap(), serde_json::json!({"n": 1}));
                assert_eq!(second.plan, None);
                for host in ["planless", "null"] {
                    assert_eq!(row(host)?.unwrap().plan, None, "{host}");
                }
                Ok(())
            })
            .await
            .unwrap();
    }
}
