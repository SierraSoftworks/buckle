//! Health check results: what each check reads now, and how it read before.
//!
//! A row is a stretch of time in which a check read the same under the same
//! rollout: it ends (`until`) when the check reads otherwise, or is no longer
//! read at all. A reading that says what the last one said writes nothing:
//! when a check was last read is the target's own time
//! ([`super::hosts::HostRecord::health_at`]). Ended rows are kept for
//! [`HEALTH_RETENTION`], the newest [`HEALTH_KEPT`] of each check.

use super::placements::CALLED;
use super::{db_error, parse_ts, parse_ts_opt, ts};
use buckle_api::{CheckEpoch, HostCheck};
use buckle_core::Result;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// How long a reading is kept after it ended.
pub const HEALTH_RETENTION: chrono::Duration = chrono::Duration::days(90);

/// How many ended rows of one check are kept: what bounds one that flaps.
pub const HEALTH_KEPT: u32 = 50;

/// How many rollouts a check's history goes back.
pub const HEALTH_EPOCHS: usize = 10;

const COLUMNS: &str =
    "module, check_name, kind, required, scope, status, reason, rollout, revision, at, until";

/// What one check read, from when and until when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthEventRecord {
    pub module: String,
    pub check: String,
    pub kind: String,
    pub required: bool,
    /// What it was first read for: `baseline`, `bake`, `rollout`, `drift` or
    /// `manual`.
    pub scope: String,
    /// `pass`, `fail`, `unknown` or `paused`.
    pub status: String,
    pub reason: Option<String>,
    /// The rollout that had last changed the unit, and the revision it had
    /// then.
    pub rollout: Option<String>,
    pub revision: String,
    pub at: DateTime<Utc>,
    /// Absent while it still reads so.
    pub until: Option<DateTime<Utc>>,
}

impl HealthEventRecord {
    fn says_the_same(&self, other: &Self) -> bool {
        self.status == other.status
            && self.reason == other.reason
            && self.kind == other.kind
            && self.required == other.required
            && self.rollout == other.rollout
            && self.revision == other.revision
    }

    /// How much it weighs when several readings go by one name: a failure of
    /// a required check comes first, as that is what the unit's state is.
    fn weight(&self) -> (bool, u8) {
        (self.required && self.status == "fail", rank(&self.status))
    }
}

/// One reading for each check of each unit. A workload of several jobs reads
/// `job` once for each, and a check is one row: the worst reading stands, with
/// the reasons of all that read as badly.
fn one_for_each(readings: &[HealthEventRecord]) -> Vec<HealthEventRecord> {
    let mut by_check: BTreeMap<(&str, &str), Vec<&HealthEventRecord>> = BTreeMap::new();
    for r in readings {
        by_check.entry((&r.module, &r.check)).or_default().push(r);
    }
    let merged = by_check.into_values().filter_map(|same| {
        // The first of the worst, so that the same readings say the same.
        let mut worst = (*same.iter().rev().max_by_key(|r| r.weight())?).clone();
        let as_bad = same.iter().filter(|r| r.weight() == worst.weight());
        let mut reasons: Vec<&str> = Vec::new();
        for reason in as_bad.filter_map(|r| r.reason.as_deref()) {
            if !reasons.contains(&reason) {
                reasons.push(reason);
            }
        }
        worst.reason = (!reasons.is_empty()).then(|| reasons.join("; "));
        Some(worst)
    });
    merged.collect()
}

/// Repository over `health`.
pub struct HealthEvents<'c> {
    conn: &'c Connection,
}

type Row = (HealthEventRecord, String, Option<String>);

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    let record = HealthEventRecord {
        module: r.get(0)?,
        check: r.get(1)?,
        kind: r.get(2)?,
        required: r.get(3)?,
        scope: r.get(4)?,
        status: r.get(5)?,
        reason: r.get(6)?,
        rollout: r.get(7)?,
        revision: r.get(8)?,
        at: Default::default(),
        until: None,
    };
    Ok((record, r.get(9)?, r.get(10)?))
}

impl<'c> HealthEvents<'c> {
    pub(super) fn new(conn: &'c Connection) -> Self {
        Self { conn }
    }

    /// Takes in `readings` of `host`'s checks; whether any says something
    /// new. They count towards the rollout that last changed their unit, or
    /// where that is not known (it is being changed) to the one they carry.
    /// With `whole` they are all the checks there are: others are no longer
    /// read.
    pub fn record(&self, host: &str, whole: bool, readings: &[HealthEventRecord]) -> Result<bool> {
        let readings = one_for_each(readings);
        // A cluster's checks come in one unit at a time, of thousands.
        let units: BTreeSet<&str> = readings.iter().map(|r| r.module.as_str()).collect();
        let only = match units.len() {
            1 if !whole => units.first().copied(),
            _ => None,
        };
        let now = self.current_of(host, only)?;
        let mut now: HashMap<(&str, &str), &HealthEventRecord> = now
            .iter()
            .map(|r| ((r.module.as_str(), r.check.as_str()), r))
            .collect();
        let applied = self.applied(host, only)?;
        let mut changed = false;
        for read in &readings {
            let mut reading = read.clone();
            if let Some((rollout, revision)) = applied.get(&reading.module) {
                reading.rollout.clone_from(rollout);
                reading.revision.clone_from(revision);
            }
            let before = now.remove(&(read.module.as_str(), read.check.as_str()));
            if before.is_some_and(|b| b.says_the_same(&reading)) {
                continue;
            }
            changed = true;
            if before.is_some() {
                self.end(host, &reading.module, Some(&reading.check), reading.at)?;
            }
            self.conn
                .prepare_cached(&format!(
                    "INSERT INTO health (host, {COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, NULL)"
                ))
                .and_then(|mut q| {
                    q.execute(params![
                        host,
                        reading.module,
                        reading.check,
                        reading.kind,
                        reading.required,
                        reading.scope,
                        reading.status,
                        reading.reason,
                        reading.rollout,
                        reading.revision,
                        ts(reading.at)
                    ])
                })
                .map_err(db_error)?;
        }
        if whole && let Some(at) = readings.iter().map(|r| r.at).max() {
            for (module, check) in now.into_keys() {
                changed = true;
                self.end(host, module, Some(check), at)?;
            }
        }
        if changed {
            super::Placements::new(self.conn).restate(host, only)?;
        }
        Ok(changed)
    }

    /// The rollout and revision each of `host`'s units last applied with, by
    /// its name.
    fn applied(
        &self,
        host: &str,
        unit: Option<&str>,
    ) -> Result<HashMap<String, (Option<String>, String)>> {
        let only = match unit {
            Some(_) => format!("AND {CALLED}"),
            None => String::new(),
        };
        let mut query = self
            .conn
            .prepare_cached(&format!("SELECT substr(unit, instr(unit, '/') + 1) AS name, rollout, revision FROM placements WHERE target = ?1 AND inputs != '' {only}"))
            .map_err(db_error)?;
        query
            .query_map(
                params_from_iter([Some(host), unit].into_iter().flatten()),
                |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))),
            )
            .map_err(db_error)?
            .collect::<rusqlite::Result<_>>()
            .map_err(db_error)
    }

    /// Marks `check` of `module` (every one without it) as no longer read.
    pub(super) fn end(
        &self,
        host: &str,
        module: &str,
        check: Option<&str>,
        at: DateTime<Utc>,
    ) -> Result<()> {
        self.conn
            .prepare_cached("UPDATE health SET until = ?4 WHERE host = ?1 AND module = ?2 AND (?3 IS NULL OR check_name = ?3) AND until IS NULL")
            .and_then(|mut q| q.execute(params![host, module, check, ts(at)]))
            .map_err(db_error)?;
        Ok(())
    }

    /// Whether a required check of `host` fails now.
    pub fn failing(&self, host: &str) -> Result<bool> {
        self.conn
            .prepare_cached("SELECT 1 FROM health WHERE host = ?1 AND until IS NULL AND required AND status = 'fail' LIMIT 1")
            .and_then(|mut q| q.exists([host]))
            .map_err(db_error)
    }

    /// The units of `host` that a required check fails on now, by name.
    pub fn failing_units(&self, host: &str) -> Result<Vec<String>> {
        let mut query = self
            .conn
            .prepare_cached("SELECT DISTINCT module FROM health WHERE host = ?1 AND until IS NULL AND required AND status = 'fail' ORDER BY module")
            .map_err(db_error)?;
        let rows = query.query_map([host], |r| r.get(0));
        rows.and_then(Iterator::collect).map_err(db_error)
    }

    /// Forgets rows that ended before `cutoff`, and all but the newest
    /// [`HEALTH_KEPT`] ended rows of a check; how many went.
    pub fn prune(&self, cutoff: DateTime<Utc>) -> Result<usize> {
        self.conn
            .execute(
                "DELETE FROM health WHERE until < ?1 OR id IN (
                    SELECT id FROM (SELECT id, ROW_NUMBER() OVER (PARTITION BY host, module, check_name ORDER BY at DESC, id DESC) AS n FROM health WHERE until IS NOT NULL)
                    WHERE n > ?2)",
                params![ts(cutoff), HEALTH_KEPT],
            )
            .map_err(db_error)
    }

    fn select(&self, rest: &str, args: impl rusqlite::Params) -> Result<Vec<HealthEventRecord>> {
        let mut query = self
            .conn
            .prepare_cached(&format!("SELECT {COLUMNS} FROM health {rest}"))
            .map_err(db_error)?;
        let rows = query.query_map(args, row).map_err(db_error)?;
        rows.map(|r| {
            let (mut record, at, until) = r.map_err(db_error)?;
            record.at = parse_ts(&at)?;
            record.until = parse_ts_opt(until)?;
            Ok(record)
        })
        .collect()
    }

    /// When `host`'s checks were last read.
    fn read_at(&self, host: &str) -> Result<Option<DateTime<Utc>>> {
        let at: Option<String> = self
            .conn
            .prepare_cached("SELECT health_at FROM hosts WHERE host_id = ?1")
            .and_then(|mut q| q.query_row([host], |r| r.get(0)).optional())
            .map_err(db_error)?
            .flatten();
        parse_ts_opt(at)
    }

    /// What `host`'s checks read now, by unit and check.
    pub fn current(&self, host: &str) -> Result<Vec<HealthEventRecord>> {
        self.current_of(host, None)
    }

    fn current_of(&self, host: &str, unit: Option<&str>) -> Result<Vec<HealthEventRecord>> {
        let now = "WHERE host = ?1 AND until IS NULL";
        match unit {
            Some(unit) => self.select(&format!("{now} AND module = ?2"), [host, unit]),
            None => self.select(&format!("{now} ORDER BY module, check_name"), [host]),
        }
    }

    /// What `host`'s checks said, newest first.
    pub fn for_host(&self, host: &str, limit: u32) -> Result<Vec<HealthEventRecord>> {
        self.select(
            "WHERE host = ?1 ORDER BY at DESC, id DESC LIMIT ?2",
            params![host, limit],
        )
    }

    /// What `host`'s checks read between `from` and `until` (open-ended when
    /// `None`), oldest first, at most the newest `limit`. What had begun
    /// before `from` reads as of `from`, and what had not ended by `until`
    /// until then, or until it was last read.
    pub fn between(
        &self,
        host: &str,
        from: DateTime<Utc>,
        until: Option<DateTime<Utc>>,
        limit: u32,
    ) -> Result<Vec<HealthEventRecord>> {
        let mut rows = self.select(
            "WHERE host = ?1 AND (until IS NULL OR until >= ?2) AND (?3 IS NULL OR at < ?3) ORDER BY at DESC, id DESC LIMIT ?4",
            params![host, ts(from), until.map(ts), limit],
        )?;
        let read_at = self.read_at(host)?;
        for r in &mut rows {
            r.at = r.at.max(from);
            let end = r.until.or(read_at).map(|at| at.max(r.at));
            r.until = match (end, until) {
                (Some(end), Some(until)) => Some(end.min(until)),
                (end, _) => end,
            };
        }
        rows.reverse();
        Ok(rows)
    }

    /// Each check `host` runs now, with how it fared under the rollouts that
    /// changed its unit; of `module` alone when that is given.
    pub fn checks(&self, host: &str, module: Option<&str>) -> Result<Vec<HostCheck>> {
        let read_at = self.read_at(host)?;
        // The index has each check's rows together.
        let by_check = "ORDER BY module, check_name, at DESC, id DESC";
        let rows = match module {
            Some(module) => self.select(
                &format!("WHERE host = ?1 AND module = ?2 {by_check}"),
                [host, module],
            )?,
            None => self.select(&format!("WHERE host = ?1 {by_check}"), [host])?,
        };
        let current: HashSet<(String, String)> = rows
            .iter()
            .filter(|r| r.until.is_none())
            .map(|r| (r.module.clone(), r.check.clone()))
            .collect();
        let mut checks: BTreeMap<(String, String), HostCheck> = BTreeMap::new();
        for r in rows {
            let key = (r.module.clone(), r.check.clone());
            if !current.contains(&key) {
                continue;
            }
            let last_at = r
                .until
                .unwrap_or_else(|| read_at.map_or(r.at, |at| at.max(r.at)));
            // The newest row of a check comes first: the one that stands.
            let check = checks.entry(key).or_insert_with(|| HostCheck {
                module: r.module.clone(),
                check: r.check.clone(),
                kind: r.kind.clone(),
                required: r.required,
                status: r.status.clone(),
                reason: r.reason.clone(),
                scope: r.scope.clone(),
                at: last_at,
                history: Vec::new(),
            });
            let full = check.history.len() == HEALTH_EPOCHS;
            match check.history.last_mut() {
                Some(e) if e.rollout_id == r.rollout && e.revision == r.revision => {
                    e.first_at = r.at;
                    if rank(&r.status) > rank(&e.worst) {
                        e.worst = r.status;
                    }
                }
                _ if full => {}
                _ => check.history.push(CheckEpoch {
                    rollout_id: r.rollout,
                    revision: r.revision,
                    worst: r.status.clone(),
                    status: r.status,
                    reason: r.reason,
                    first_at: r.at,
                    last_at,
                }),
            }
        }
        Ok(checks.into_values().collect())
    }
}

fn rank(status: &str) -> u8 {
    match status {
        "fail" => 2,
        "unknown" => 1,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{NewHost, PlacementRecord, Store};
    use buckle_api::HostStatus;
    use chrono::Duration;

    fn reading(rollout: &str, check: &str, status: &str, at: DateTime<Utc>) -> HealthEventRecord {
        HealthEventRecord {
            module: "web".into(),
            check: check.into(),
            kind: "http".into(),
            required: true,
            scope: "drift".into(),
            status: status.into(),
            reason: (status != "pass").then(|| format!("{check} is {status}")),
            rollout: Some(rollout.into()),
            revision: format!("r-{rollout}"),
            at,
            until: None,
        }
    }

    async fn store_with_host() -> Store {
        let store = Store::in_memory().await.unwrap();
        store
            .call(|db| {
                db.hosts().create(&NewHost {
                    id: "pi-1".into(),
                    status: HostStatus::Active,
                    token_hash: None,
                    auth_method: "token".into(),
                    at: Utc::now(),
                })?;
                Ok(())
            })
            .await
            .unwrap();
        store
    }

    /// Records a whole reading; whether it said something new.
    async fn read(store: &Store, readings: Vec<HealthEventRecord>) -> bool {
        store
            .call(move |db| db.health().record("pi-1", true, &readings))
            .await
            .unwrap()
    }

    async fn checks(store: &Store) -> Vec<HostCheck> {
        store
            .call(|db| db.health().checks("pi-1", None))
            .await
            .unwrap()
    }

    async fn stored(store: &Store) -> Vec<(String, String)> {
        let rows = store.call(|db| db.health().for_host("pi-1", 100)).await;
        rows.unwrap()
            .into_iter()
            .rev()
            .map(|r| (r.check, r.status))
            .collect()
    }

    #[tokio::test]
    async fn only_what_changed_is_written() {
        let store = store_with_host().await;
        let t0 = Utc::now() - Duration::hours(1);
        let mut wrote = Vec::new();
        for (i, status) in ["pass", "pass", "fail", "fail", "pass"].iter().enumerate() {
            let at = t0 + Duration::minutes(i as i64);
            let readings = vec![
                reading("ro", "api", status, at),
                reading("ro", "db", "pass", at),
            ];
            wrote.push(read(&store, readings).await);
        }
        assert_eq!(wrote, [true, false, true, false, true]);
        let stored = stored(&store).await;
        let api: Vec<&str> = stored
            .iter()
            .filter(|(check, _)| check == "api")
            .map(|(_, status)| status.as_str())
            .collect();
        assert_eq!(api, ["pass", "fail", "pass"]);
        assert_eq!(stored.len(), 4);
    }

    #[tokio::test]
    async fn a_check_carries_how_it_fared_under_each_rollout() {
        let store = store_with_host().await;
        let t0 = Utc::now() - Duration::hours(3);
        for (i, status) in ["pass", "fail", "pass"].into_iter().enumerate() {
            let at = t0 + Duration::minutes(i as i64);
            read(&store, vec![reading("one", "api", status, at)]).await;
        }
        let later = t0 + Duration::hours(1);
        read(&store, vec![reading("two", "api", "unknown", later)]).await;
        let last = later + Duration::minutes(5);
        store
            .call(move |db| {
                db.hosts()
                    .set_health("pi-1", buckle_api::HealthSummary::Healthy, last)
            })
            .await
            .unwrap();

        let checks = checks(&store).await;
        let [api] = checks.as_slice() else {
            panic!("{checks:?}");
        };
        assert_eq!(api.status, "unknown");
        assert_eq!(
            api.at.timestamp(),
            last.timestamp(),
            "it was read since, and said the same"
        );
        let epochs: Vec<_> = api
            .history
            .iter()
            .map(|e| (e.rollout_id.as_deref(), &*e.status, &*e.worst))
            .collect();
        assert_eq!(
            epochs,
            [
                (Some("two"), "unknown", "unknown"),
                (Some("one"), "pass", "fail")
            ]
        );
        assert_eq!(api.history[1].first_at.timestamp(), t0.timestamp());
    }

    /// A workload of several jobs reads `job` once for each of them.
    #[rstest::rstest]
    #[case::all_pass(&[("pass", true), ("pass", true)], "pass", None)]
    #[case::one_fails(&[("fail", true), ("pass", true)], "fail", Some("0 is fail"))]
    #[case::the_last_passes_no_more_than_the_rest(&[("pass", true), ("fail", true)], "fail", Some("1 is fail"))]
    #[case::all_fail(&[("fail", true), ("unknown", true), ("fail", true)], "fail", Some("0 is fail; 2 is fail"))]
    #[case::required_first(&[("fail", false), ("unknown", true), ("fail", true)], "fail", Some("2 is fail"))]
    #[tokio::test]
    async fn readings_of_one_name_are_one_check(
        #[case] jobs: &[(&str, bool)],
        #[case] status: &str,
        #[case] reason: Option<&str>,
    ) {
        let store = store_with_host().await;
        let jobs = |at: DateTime<Utc>| -> Vec<HealthEventRecord> {
            let of = |(i, (status, required)): (usize, &(&str, bool))| HealthEventRecord {
                required: *required,
                reason: (*status != "pass").then(|| format!("{i} is {status}")),
                ..reading("ro", "job", status, at)
            };
            let other = reading("ro", "services", "pass", at);
            jobs.iter().enumerate().map(of).chain([other]).collect()
        };
        let now = Utc::now();
        assert!(read(&store, jobs(now)).await);
        assert!(
            !read(&store, jobs(now + Duration::minutes(1))).await,
            "the same again says nothing new"
        );
        let checks = checks(&store).await;
        let job = checks.iter().find(|c| c.check == "job").unwrap();
        assert_eq!((&*job.status, job.reason.as_deref()), (status, reason));
        assert_eq!(checks.len(), 2, "the target's other checks are stored too");

        // And once every job passes, so does the check.
        let well = vec![
            reading("ro", "job", "pass", now),
            reading("ro", "job", "pass", now),
        ];
        read(&store, well).await;
        let failing = store.call(|db| db.health().failing("pi-1")).await.unwrap();
        assert!(!failing);
    }

    /// A rollout that leaves a unit alone starts no new history for it.
    #[tokio::test]
    async fn readings_count_towards_the_rollout_that_changed_the_unit() {
        let store = store_with_host().await;
        let now = Utc::now();
        store
            .call(move |db| {
                db.placements().put(&PlacementRecord {
                    target: "pi-1".into(),
                    unit: "host/web".into(),
                    inputs: "digest".into(),
                    revision: "r1".into(),
                    rollout: Some("changed-it".into()),
                    at: Some(now),
                })
            })
            .await
            .unwrap();
        assert!(read(&store, vec![reading("one", "api", "pass", now)]).await);
        assert!(!read(&store, vec![reading("two", "api", "pass", now)]).await);
        let history = &checks(&store).await[0].history;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].rollout_id.as_deref(), Some("changed-it"));
    }

    #[rstest::rstest]
    #[case::of_everything(true, &["metrics"])]
    #[case::of_some_units(false, &["api", "metrics"])]
    #[tokio::test]
    async fn a_check_missing_from_a_reading(#[case] whole: bool, #[case] left: &[&str]) {
        let store = store_with_host().await;
        let at = Utc::now();
        let both = vec![
            reading("ro", "api", "fail", at),
            reading("ro", "metrics", "pass", at),
        ];
        read(&store, both).await;
        let failing = store
            .call(move |db| {
                let one = [reading("ro", "metrics", "pass", at)];
                db.health().record("pi-1", whole, &one)?;
                db.health().failing("pi-1")
            })
            .await
            .unwrap();
        let checks = checks(&store).await;
        let names: Vec<&str> = checks.iter().map(|c| c.check.as_str()).collect();
        assert_eq!(names, left);
        assert_eq!(failing, !whole);
    }

    #[tokio::test]
    async fn a_flapping_check_keeps_a_bounded_history() {
        let store = store_with_host().await;
        let t0 = Utc::now() - Duration::hours(5);
        for i in 0..i64::from(HEALTH_KEPT) + 20 {
            let status = if i % 2 == 0 { "pass" } else { "fail" };
            let at = t0 + Duration::minutes(i);
            read(&store, vec![reading("ro", "api", status, at)]).await;
        }
        store
            .call(|db| db.health().prune(Utc::now() - HEALTH_RETENTION))
            .await
            .unwrap();
        assert_eq!(stored(&store).await.len() as u32, HEALTH_KEPT + 1);
    }

    #[tokio::test]
    async fn between_returns_what_was_read_in_the_window_oldest_first() {
        let store = store_with_host().await;
        let t0 = Utc::now() - Duration::hours(1);
        let at = |m: i64| t0 + Duration::minutes(m);
        for (m, status) in [(0, "pass"), (10, "fail"), (20, "pass"), (30, "fail")] {
            read(&store, vec![reading("ro", "api", status, at(m))]).await;
        }
        let (from, until) = (at(12), at(25));
        let window = store
            .call(move |db| db.health().between("pi-1", from, Some(until), 10))
            .await
            .unwrap();
        let read: Vec<_> = window.iter().map(|r| (&*r.status, r.at)).collect();
        assert_eq!(read[0].0, "fail", "what had begun before");
        assert_eq!(read[0].1, from);
        assert_eq!((read[1].0, read.len()), ("pass", 2));
        let capped = store
            .call(move |db| db.health().between("pi-1", t0, None, 2))
            .await
            .unwrap();
        let capped: Vec<&str> = capped.iter().map(|r| r.status.as_str()).collect();
        assert_eq!(capped, ["pass", "fail"], "the newest within the cap");
    }

    /// An old failure of a unit that is gone since is not how its target
    /// stands after the upgrade.
    #[tokio::test]
    async fn an_upgrade_ends_the_checks_of_units_that_are_gone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("buckle.db");
        let before = &crate::store::MIGRATIONS[..23];
        let store = Store::open_with(&path, before).await.unwrap();
        store
            .call(|db| {
                db.conn()
                    .execute_batch(
                        r#"INSERT INTO hosts (host_id, status, first_seen, kind, cluster) VALUES
                            ('home', 'active', '2026-01-01T00:00:00Z', 'cluster', '{"kind":"nomad"}'),
                            ('pi-1', 'active', '2026-01-01T00:00:00Z', 'host', NULL);
                        INSERT INTO rollouts (id, revision, state, policy, started_at, triggered_by, detail) VALUES
                            ('one', 'r1', 'completed', '{}', '2026-01-01T00:00:00Z', 'alice', '{}');
                        INSERT INTO rollout_hosts (rollout, host, workload, phase, state, created_at, updated_at, detail) VALUES
                            ('one', 'home', 'web', 'p', 'healthy', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '{}'),
                            ('one', 'home', 'old', 'p', 'healthy', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '{"removal":true}');
                        INSERT INTO health_status (host, rollout, revision, module, check_name, kind, required, scope, status, worst, first_at, last_at) VALUES
                            ('home', 'one', 'r1', 'web', 'api', 'http', 1, 'drift', 'fail', 'fail', '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z'),
                            ('home', 'one', 'r1', 'old', 'api', 'http', 1, 'drift', 'fail', 'fail', '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z'),
                            ('pi-1', 'one', 'r1', 'old', 'api', 'http', 1, 'drift', 'fail', 'fail', '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z'),
                            ('pi-1', '', 'r2', 'web', 'api', 'http', 1, 'drift', 'fail', 'fail', '2026-01-03T00:00:00Z', '2026-01-04T00:00:00Z');"#,
                    )
                    .map_err(db_error)
            })
            .await
            .unwrap();
        drop(store);
        let store = Store::open(&path).await.unwrap();
        for target in ["home", "pi-1"] {
            let failing = store
                .read(move |db| db.health().failing_units(target))
                .await
                .unwrap();
            assert_eq!(failing, ["web"], "{target}");
        }
    }

    #[tokio::test]
    async fn an_upgrade_keeps_what_checks_read_and_how_they_fared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("buckle.db");
        let before = &crate::store::MIGRATIONS[..23];
        let store = Store::open_with(&path, before).await.unwrap();
        store
            .call(|db| {
                db.conn()
                    .execute_batch(
                        "INSERT INTO health_status (host, rollout, revision, module, check_name, kind, required, scope, status, reason, worst, readings, first_at, last_at) VALUES
                            ('pi-1', 'one', 'r1', 'web', 'api', 'http', 1, 'drift', 'pass', NULL, 'fail', 9, '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z'),
                            ('pi-1', '', 'r2', 'web', 'api', 'http', 1, 'drift', 'fail', 'refused', 'fail', 2, '2026-01-02T00:00:00Z', '2026-01-03T00:00:00Z');",
                    )
                    .map_err(db_error)
            })
            .await
            .unwrap();
        drop(store);
        let store = Store::open(&path).await.unwrap();
        let checks = checks(&store).await;
        let [api] = checks.as_slice() else {
            panic!("{checks:?}");
        };
        assert_eq!(
            (&*api.status, api.reason.as_deref()),
            ("fail", Some("refused"))
        );
        let epochs: Vec<_> = api
            .history
            .iter()
            .map(|e| (e.rollout_id.as_deref(), &*e.status, &*e.worst))
            .collect();
        assert_eq!(
            epochs,
            [(None, "fail", "fail"), (Some("one"), "pass", "fail")]
        );
    }
}
