//! The current state of every unit on every target: one row per placement,
//! overwritten. It holds what the unit last applied (a rollout has work for a
//! placement only when what it gives the unit differs from that), and how it
//! stands, worked out again by whoever writes something it follows from.
//!
//! A unit that a rollout is to bring to a target has a row before its first
//! apply as well, without a revision, so that the lists show it. Rollouts go
//! by what was applied and never see such a row.

use super::{db_error, parse_ts_opt, ts};
use buckle_api::{PlacementState, State, StateCount, Status, UnitState};
use buckle_core::Result;
use chrono::{DateTime, Utc};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// A unit as it last applied on a target.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PlacementRecord {
    /// The target's id (`stack:NAME` for a Terraform unit).
    pub target: String,
    /// The unit's path, such as `host/web`.
    pub unit: String,
    /// The digest of what it was given; while that is unchanged there is
    /// nothing to plan. Empty when it is not known, as from the moment an
    /// apply that changes it is sent until one succeeds.
    pub inputs: String,
    pub revision: String,
    /// The rollout that applied it.
    pub rollout: Option<String>,
    /// None until an apply first succeeds.
    pub at: Option<DateTime<Utc>>,
}

/// The unit on ?1 is called ?2, whichever driver it is of: its path said this
/// way is found through the key. A target has one driver, so any of its units
/// says what an outside one is called.
pub(super) const CALLED: &str = "unit IN ('host/' || ?2, 'nomad/' || ?2, 'kubernetes/' || ?2, 'terraform/' || ?2, (SELECT substr(one.unit, 1, instr(one.unit, '/')) FROM placements one WHERE one.target = ?1 LIMIT 1) || ?2)";

/// The unit was sent to the target once.
const APPLIED: &str = "revision != ''";

/// Repository over `placements`.
pub struct Placements<'c> {
    conn: &'c Connection,
}

const COLUMNS: &str = "target, unit, inputs, revision, rollout, applied_at";

impl<'c> Placements<'c> {
    pub(super) fn new(conn: &'c Connection) -> Self {
        Self { conn }
    }

    fn select(&self, rest: &str, args: impl rusqlite::Params) -> Result<Vec<PlacementRecord>> {
        let mut query = self
            .conn
            .prepare_cached(&format!("SELECT {COLUMNS} FROM placements {rest}"))
            .map_err(db_error)?;
        let rows = query
            .query_map(args, |r| {
                Ok((
                    PlacementRecord {
                        target: r.get(0)?,
                        unit: r.get(1)?,
                        inputs: r.get(2)?,
                        revision: r.get(3)?,
                        rollout: r.get(4)?,
                        at: Default::default(),
                    },
                    r.get::<_, Option<String>>(5)?,
                ))
            })
            .map_err(db_error)?;
        rows.map(|row| {
            let (mut record, at) = row.map_err(db_error)?;
            record.at = parse_ts_opt(at)?;
            Ok(record)
        })
        .collect()
    }

    pub fn all(&self) -> Result<Vec<PlacementRecord>> {
        self.select(&format!("WHERE {APPLIED}"), [])
    }

    /// The units on `target`, by path.
    pub fn of(&self, target: &str) -> Result<Vec<PlacementRecord>> {
        self.select(
            &format!("WHERE target = ?1 AND {APPLIED} ORDER BY unit"),
            [target],
        )
    }

    /// The units called `name` on `target`.
    pub fn named(&self, target: &str, name: &str) -> Result<Vec<PlacementRecord>> {
        self.select(
            &format!("WHERE target = ?1 AND {CALLED} AND {APPLIED} ORDER BY unit"),
            [target, name],
        )
    }

    /// The drivers of the units that are on each target.
    pub fn drivers_by_target(&self) -> Result<BTreeMap<String, BTreeSet<String>>> {
        let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut query = self
            .conn
            .prepare_cached(&format!(
                "SELECT DISTINCT target, substr(unit, 1, instr(unit, '/') - 1) FROM placements WHERE {APPLIED}"
            ))
            .map_err(db_error)?;
        let rows = query
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(db_error)?;
        for row in rows {
            let (target, driver) = row.map_err(db_error)?;
            out.entry(target).or_default().insert(driver);
        }
        Ok(out)
    }

    /// How many units there are on `target`.
    pub fn count_of(&self, target: &str) -> Result<u32> {
        self.conn
            .prepare_cached(&format!(
                "SELECT COUNT(*) FROM placements WHERE target = ?1 AND {APPLIED}"
            ))
            .and_then(|mut q| q.query_row([target], |r| r.get(0)))
            .map_err(db_error)
    }

    /// Writes what it last applied.
    pub fn put(&self, record: &PlacementRecord) -> Result<()> {
        self.conn
            .prepare_cached(&format!(
                "INSERT INTO placements ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (target, unit) DO UPDATE SET inputs = excluded.inputs, revision = excluded.revision, rollout = excluded.rollout, applied_at = excluded.applied_at"
            ))
            .and_then(|mut q| {
                q.execute(params![
                    record.target,
                    record.unit,
                    record.inputs,
                    record.revision,
                    record.rollout,
                    record.at.map(ts)
                ])
            })
            .map_err(db_error)?;
        self.restate(&record.target, Some(&record.unit))
    }

    /// Keeps what the rollout says of it, until it has nothing to say. The
    /// unit gets its row here if it was never applied.
    pub fn tell(&self, target: &str, unit: &str, word: Option<&Status>) -> Result<()> {
        if word.is_some() {
            self.conn
                .prepare_cached(
                    "INSERT INTO placements (target, unit, inputs, revision) VALUES (?1, ?2, '', '') ON CONFLICT DO NOTHING",
                )
                .and_then(|mut q| q.execute([target, unit]))
                .map_err(db_error)?;
        }
        self.conn
            .prepare_cached(
                "UPDATE placements SET row_state = ?3, row_message = ?4 WHERE target = ?1 AND unit = ?2",
            )
            .and_then(|mut q| {
                q.execute(params![
                    target,
                    unit,
                    word.map(|w| w.state as i64),
                    word.map(|w| w.message.as_str())
                ])
            })
            .map_err(db_error)?;
        self.restate(target, Some(unit))
    }

    /// Drops the units never applied: the rollout that starts has a row for
    /// each that is still to come.
    pub fn drop_unapplied(&self) -> Result<()> {
        self.conn
            .execute("DELETE FROM placements WHERE revision = ''", [])
            .map(|_| ())
            .map_err(db_error)
    }

    /// The units whose last apply on `target` failed, by path.
    pub fn failed(&self, target: &str) -> Result<Vec<String>> {
        self.conn
            .prepare_cached(
                "SELECT unit FROM placements WHERE target = ?1 AND state = ?2 AND row_state = ?2 ORDER BY unit",
            )
            .and_then(|mut q| {
                q.query_map(params![target, State::Failed as i64], |r| r.get(0))?
                    .collect()
            })
            .map_err(db_error)
    }

    /// Works out how the units of `target` stand, from the most pressing of
    /// what is known of each: all of them, or `unit` alone (its path, or its
    /// name).
    pub fn restate(&self, target: &str, unit: Option<&str>) -> Result<()> {
        // Whether `unit` is null is asked here: in the SQL, no index would
        // find one unit among a target's thousands.
        let of = |sql: &str, column: &str| -> Result<HashMap<String, Vec<String>>> {
            let (sql, args) = match unit {
                Some(unit) => (
                    format!("{sql} AND {column} = ?2"),
                    vec![target, name_of(unit)],
                ),
                None => (sql.to_owned(), vec![target]),
            };
            let mut query = self.conn.prepare_cached(&sql).map_err(db_error)?;
            let rows = query
                .query_map(params_from_iter(args), |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(db_error)?;
            let mut out: HashMap<String, Vec<String>> = HashMap::new();
            for row in rows {
                let (unit, what) = row.map_err(db_error)?;
                out.entry(unit).or_default().push(what);
            }
            Ok(out)
        };
        let paused = of(
            "SELECT unit, note FROM paused_units WHERE target = ?1",
            "unit",
        )?;
        let mut failing = of(
            "SELECT module, check_name FROM health WHERE host = ?1 AND until IS NULL AND required AND status = 'fail'",
            "module",
        )?;
        let drift = of(
            "SELECT module, key FROM host_drift WHERE host_id = ?1",
            "module",
        )?;

        type Row = (String, bool, bool, i64, String, Option<i64>, Option<String>);
        let rows: Vec<Row> = {
            let only = match unit {
                Some(path) if path.contains('/') => "AND unit = ?2".to_owned(),
                Some(_) => format!("AND {CALLED}"),
                None => String::new(),
            };
            let mut query = self
                .conn
                .prepare_cached(&format!("SELECT unit, {APPLIED}, inputs != '', state, message, row_state, row_message FROM placements WHERE target = ?1 {only}"))
                .map_err(db_error)?;
            let args = params_from_iter([Some(target), unit].into_iter().flatten());
            let rows = query.query_map(args, |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            });
            rows.and_then(Iterator::collect).map_err(db_error)?
        };
        for (path, applied, known, state, message, row_state, row_message) in rows {
            let unit = name_of(&path);
            let now = if paused.contains_key(unit) {
                Status::new(State::Off, "Suspended")
            } else if let Some(rank) = row_state {
                Status::new(state_of(rank), row_message.unwrap_or_default())
            } else if self.cut_off(target, &path)? {
                Status::new(State::NeedsYou, buckle_api::status::CUT_OFF)
            } else if let Some(checks) = failing.get_mut(unit) {
                checks.sort_unstable();
                Status::new(State::Failed, format!("{} failing", checks.join(", ")))
            } else if let Some(items) = drift.get(unit) {
                let n = match items.len() {
                    1 => "1 resource differs".to_owned(),
                    n => format!("{n} resources differ"),
                };
                Status::new(State::NeedsYou, format!("{n} from the configuration"))
            } else if !applied {
                Status::new(State::Waiting, "Not applied yet")
            } else if !known {
                Status::new(State::Waiting, "Planned again by the next rollout")
            } else {
                Status::new(State::Ok, "In sync")
            };
            if (now.state as i64, &now.message) == (state, &message) {
                continue;
            }
            self.conn
                .prepare_cached(
                    "UPDATE placements SET state = ?3, message = ?4 WHERE target = ?1 AND unit = ?2",
                )
                .and_then(|mut q| {
                    q.execute(params![target, path, now.state as i64, now.message])
                })
                .map_err(db_error)?;
        }
        Ok(())
    }

    /// Whether the unit's last apply was lost once it had begun, so that
    /// somebody has to unlock it.
    fn cut_off(&self, target: &str, path: &str) -> Result<bool> {
        let unlocked = ["host/", "nomad/", "kubernetes/"];
        if unlocked.iter().any(|driver| path.starts_with(driver)) {
            return Ok(false);
        }
        let key = crate::stacks::key(path, target);
        let lock = super::Kv::new(self.conn).get(&crate::stacks::record(&key))?;
        let lock = lock.and_then(|json| serde_json::from_str::<serde_json::Value>(&json).ok());
        Ok(lock.is_some_and(|lock| lock["unsure"] == true))
    }

    /// Works out how those stand that an upgrade found.
    pub(super) fn restate_unsaid(&self) -> Result<()> {
        let targets: Vec<String> = {
            let mut query = self
                .conn
                .prepare("SELECT DISTINCT target FROM placements WHERE message = ''")
                .map_err(db_error)?;
            let rows = query.query_map([], |r| r.get(0));
            rows.and_then(Iterator::collect).map_err(db_error)?
        };
        for target in targets {
            self.restate(&target, None)?;
        }
        Ok(())
    }

    /// Drops the placement, and what its checks last read: they are read no
    /// more.
    pub fn remove(&self, target: &str, unit: &str) -> Result<()> {
        self.conn
            .execute(
                "DELETE FROM placements WHERE target = ?1 AND unit = ?2",
                [target, unit],
            )
            .map_err(db_error)?;
        super::HealthEvents::new(self.conn).end(target, name_of(unit), None, Utc::now())
    }

    /// Which of `units` (names) are on `target`; `None` where it is not known
    /// what is.
    pub fn placed(&self, target: &str, units: &BTreeSet<&str>) -> Result<Option<HashSet<String>>> {
        let mut any = self
            .conn
            .prepare_cached(&format!(
                "SELECT EXISTS (SELECT 1 FROM placements WHERE target = ?1 AND {APPLIED})"
            ))
            .map_err(db_error)?;
        if !any.query_row([target], |r| r.get(0)).map_err(db_error)? {
            return Ok(None);
        }
        let mut query = self
            .conn
            .prepare_cached(&format!(
                "SELECT EXISTS (SELECT 1 FROM placements WHERE target = ?1 AND {CALLED} AND {APPLIED})"
            ))
            .map_err(db_error)?;
        let mut found = HashSet::new();
        for unit in units {
            if query
                .query_row([target, unit], |r| r.get(0))
                .map_err(db_error)?
            {
                found.insert((*unit).to_owned());
            }
        }
        Ok(Some(found))
    }

    /// One page of what `query` asks for.
    pub fn list(&self, query: &PlacementQuery) -> Result<StatePage<PlacementState>> {
        let (filter, args) = query.filter(false);
        let by_state = {
            let sql =
                format!("SELECT state, COUNT(*) FROM placements WHERE {filter} GROUP BY state");
            let mut stmt = self.conn.prepare_cached(&sql).map_err(db_error)?;
            let rows = stmt.query_map(params_from_iter(&args), |r| Ok((r.get(0)?, r.get(1)?)));
            rows.and_then(Iterator::collect::<rusqlite::Result<Vec<(i64, u32)>>>)
                .map_err(db_error)?
        };
        let counts = counts_of(by_state);
        let (mut rest, mut args) = (filter, args);
        if let Some(state) = query.state {
            args.push((state as i64).into());
            rest += &format!(" AND state = ?{}", args.len());
        }
        let order = match query.by_unit {
            true => "unit, target",
            false => "state, unit, target",
        };
        if let Some((state, unit, target)) = &query.after {
            if !query.by_unit {
                args.push((*state as i64).into());
            }
            args.push(unit.clone().into());
            args.push(target.clone().into());
            let n = args.len();
            rest += &match query.by_unit {
                true => format!(" AND (unit, target) > (?{}, ?{n})", n - 1),
                false => format!(
                    " AND (state, unit, target) > (?{}, ?{}, ?{n})",
                    n - 2,
                    n - 1
                ),
            };
        }
        args.push(i64::from(query.limit).into());
        let n = args.len();
        let items = self.states(
            &format!("WHERE {rest} ORDER BY {order} LIMIT ?{n}"),
            params_from_iter(&args),
        )?;
        Ok(StatePage { items, counts })
    }

    /// One page of the units that `query` asks for, each with its placements
    /// counted. It stands as the most pressing of them. One that is found by
    /// a target's name is still counted on all of its targets.
    pub fn units(&self, query: &PlacementQuery) -> Result<StatePage<UnitState>> {
        let (filter, mut args) = query.filter(true);
        // SQLite takes the message and the target from the row that has the
        // smallest state, as long as that is the only MIN or MAX.
        let units = format!(
            "SELECT unit, MIN(state) AS worst, message, COUNT(*) AS n, SUM(state = 0), SUM(state = 1), SUM(state = 2), SUM(state = 3), SUM(state = 4), SUM(state = 5), target FROM placements WHERE {filter} GROUP BY unit"
        );
        let counts = {
            let sql = format!("SELECT worst, COUNT(*) FROM ({units}) GROUP BY worst");
            let mut stmt = self.conn.prepare_cached(&sql).map_err(db_error)?;
            let rows = stmt.query_map(params_from_iter(&args), |r| Ok((r.get(0)?, r.get(1)?)));
            let rows = rows.and_then(Iterator::collect::<rusqlite::Result<Vec<(i64, u32)>>>);
            counts_of(rows.map_err(db_error)?)
        };
        let mut rest = String::from("1");
        if let Some(state) = query.state {
            args.push((state as i64).into());
            rest += &format!(" AND worst = ?{}", args.len());
        }
        if let Some((state, unit, _)) = &query.after {
            args.push((*state as i64).into());
            args.push(unit.clone().into());
            let n = args.len();
            rest += &format!(" AND (worst, unit) > (?{}, ?{n})", n - 1);
        }
        args.push(i64::from(query.limit).into());
        let sql = format!(
            "SELECT u.*, (SELECT {RUNS_ON} FROM hosts WHERE host_id = u.target AND kind = 'stack') FROM ({units}) u WHERE {rest} ORDER BY worst, unit LIMIT ?{}",
            args.len()
        );
        let mut stmt = self.conn.prepare_cached(&sql).map_err(db_error)?;
        let items = stmt
            .query_map(params_from_iter(&args), |r| {
                let mut counts = Vec::new();
                for state in 0..6 {
                    counts.push((state, r.get(4 + state as usize)?));
                }
                let targets = r.get(3)?;
                let target = match r.get(11)? {
                    Some(runs_on) => Some(runs_on),
                    None => r.get(10)?,
                };
                Ok(UnitState {
                    unit: r.get(0)?,
                    standing: Status::new(state_of(r.get(1)?), r.get::<_, String>(2)?),
                    targets,
                    target: target.filter(|_| targets == 1),
                    counts: counts_of(counts),
                })
            })
            .and_then(Iterator::collect)
            .map_err(db_error)?;
        Ok(StatePage { items, counts })
    }

    /// The drivers of all units.
    pub fn drivers(&self) -> Result<Vec<String>> {
        self.conn
            .prepare_cached(
                "SELECT DISTINCT substr(unit, 1, instr(unit, '/') - 1) FROM placements ORDER BY 1",
            )
            .and_then(|mut q| q.query_map([], |r| r.get(0))?.collect())
            .map_err(db_error)
    }

    /// How many of a unit's resources changed outside Buckle, on all of its
    /// targets but those where it is suspended: nothing repairs it there.
    pub fn drifted(&self, unit: &str) -> Result<u32> {
        self.conn
            .prepare_cached(
                "SELECT COUNT(*) FROM placements JOIN host_drift ON host_id = target AND module = ?2 WHERE unit = ?1 AND state != ?3",
            )
            .and_then(|mut q| q.query_row(params![unit, name_of(unit), State::Off as i64], |r| r.get(0)))
            .map_err(db_error)
    }

    /// The rollout that says how the unit stands on a target, the most
    /// pressing one: it is changing the unit, or failed to.
    pub fn told_by(&self, unit: &str) -> Result<Option<String>> {
        self.conn
            .prepare_cached(
                "SELECT rollout FROM rollout_hosts WHERE workload IN ('', ?2)
                 AND host = (SELECT target FROM placements WHERE unit = ?1 AND row_state IS NOT NULL ORDER BY state LIMIT 1)
                 ORDER BY created_at DESC, rowid DESC LIMIT 1",
            )
            .and_then(|mut q| q.query_row([unit, name_of(unit)], |r| r.get(0)).optional())
            .map_err(db_error)
    }

    /// One placement as the lists have it.
    pub fn state(&self, target: &str, unit: &str) -> Result<Option<PlacementState>> {
        let rows = self.states("WHERE target = ?1 AND unit = ?2", [target, unit])?;
        Ok(rows.into_iter().next())
    }

    /// The units called `name` on `target` as the lists have them.
    pub fn states_named(&self, target: &str, name: &str) -> Result<Vec<PlacementState>> {
        self.states(
            &format!("WHERE target = ?1 AND {CALLED} ORDER BY unit"),
            [target, name],
        )
    }

    fn states(&self, rest: &str, args: impl rusqlite::Params) -> Result<Vec<PlacementState>> {
        let mut query = self
            .conn
            .prepare_cached(&format!(
                "SELECT COALESCE((SELECT {RUNS_ON} FROM hosts WHERE host_id = target AND kind = 'stack'), target), unit, state, message, revision, rollout, applied_at FROM placements {rest}"
            ))
            .map_err(db_error)?;
        let rows = query
            .query_map(args, |r| {
                Ok((
                    PlacementState {
                        target: r.get(0)?,
                        unit: r.get(1)?,
                        standing: Status::new(state_of(r.get(2)?), r.get::<_, String>(3)?),
                        revision: r.get(4)?,
                        rollout_id: r.get(5)?,
                        applied_at: Default::default(),
                    },
                    r.get::<_, Option<String>>(6)?,
                ))
            })
            .map_err(db_error)?;
        rows.map(|row| {
            let (mut state, at) = row.map_err(db_error)?;
            state.applied_at = parse_ts_opt(at)?;
            Ok(state)
        })
        .collect()
    }
}

/// The target that a Terraform unit is on, by its row in `hosts`: the unit has
/// a row of its own there, which its placement goes by.
const RUNS_ON: &str = "json_extract(stack, '$.runner')";

/// What a list of placements is narrowed to.
#[derive(Debug, Clone, Default)]
pub struct PlacementQuery {
    pub target: Option<String>,
    /// A unit's path.
    pub unit: Option<String>,
    pub driver: Option<String>,
    /// Part of the unit's path or the target's name.
    pub text: Option<String>,
    pub state: Option<State>,
    /// By unit, in place of the most pressing first.
    pub by_unit: bool,
    /// The last one of the page before.
    pub after: Option<(State, String, String)>,
    pub limit: u32,
}

impl PlacementQuery {
    /// What it narrows to but for the state, so that every state is counted.
    /// With `whole`, the text finds units with all of their placements.
    fn filter(&self, whole: bool) -> (String, Vec<Value>) {
        let mut sql = String::from("1");
        let mut args: Vec<Value> = Vec::new();
        let mut and = |clause: &str, arg: String| {
            args.push(arg.into());
            sql += &format!(" AND {}", clause.replace('?', &format!("?{}", args.len())));
        };
        if let Some(target) = &self.target {
            and(
                &format!(
                    "(target = ? OR target IN (SELECT host_id FROM hosts WHERE kind = 'stack' AND {RUNS_ON} = ?))"
                ),
                target.clone(),
            );
        }
        if let Some(unit) = &self.unit {
            and("unit = ?", unit.clone());
        }
        if let Some(driver) = &self.driver {
            and("unit >= ? || '/' AND unit < ? || '0'", driver.clone());
        }
        if let Some(text) = &self.text {
            let found = format!(
                "(instr(lower(unit), ?) OR instr(lower(target), ?) OR target IN (SELECT host_id FROM hosts WHERE kind = 'stack' AND instr(lower({RUNS_ON}), ?)))"
            );
            let clause = match whole {
                true => format!("unit IN (SELECT unit FROM placements WHERE {found})"),
                false => found,
            };
            and(&clause, text.to_lowercase());
        }
        (sql, args)
    }
}

/// A page of placements or units, and how many of all that were asked for
/// are in each state.
#[derive(Debug, Clone, Default)]
pub struct StatePage<T> {
    pub items: Vec<T>,
    pub counts: Vec<StateCount>,
}

fn counts_of(rows: impl IntoIterator<Item = (i64, u32)>) -> Vec<StateCount> {
    rows.into_iter()
        .filter(|(_, count)| *count > 0)
        .map(|(state, count)| StateCount {
            state: state_of(state),
            count,
        })
        .collect()
}

/// The name in a unit's path.
pub(super) fn name_of(unit: &str) -> &str {
    unit.split_once('/').map_or(unit, |(_, name)| name)
}

fn state_of(rank: i64) -> State {
    const ORDER: [State; 6] = [
        State::Failed,
        State::NeedsYou,
        State::Working,
        State::Waiting,
        State::Ok,
        State::Off,
    ];
    usize::try_from(rank)
        .ok()
        .and_then(|rank| ORDER.get(rank).copied())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{HealthEventRecord, MIGRATIONS, Store};

    fn placed(target: &str, unit: &str, inputs: &str) -> PlacementRecord {
        PlacementRecord {
            target: target.into(),
            unit: unit.into(),
            inputs: inputs.into(),
            revision: "r1".into(),
            rollout: None,
            at: (!inputs.is_empty()).then(Utc::now),
        }
    }

    async fn standing(store: &Store) -> (State, String) {
        let found = store
            .read(|db| db.placements().state("home", "nomad/web"))
            .await
            .unwrap();
        let standing = found.unwrap().standing;
        (standing.state, standing.message)
    }

    /// Each thing known of a placement shows until something more pressing
    /// does, and again once that has gone.
    #[tokio::test]
    async fn a_placement_stands_as_the_most_pressing_thing_known_of_it() {
        let store = Store::in_memory().await.unwrap();
        store
            .call(|db| db.placements().put(&placed("home", "nomad/web", "")))
            .await
            .unwrap();
        assert_eq!(standing(&store).await.0, State::Waiting);
        store
            .call(|db| db.placements().put(&placed("home", "nomad/web", "digest")))
            .await
            .unwrap();
        assert_eq!(standing(&store).await.0, State::Ok);

        store
            .call(|db| {
                db.conn()
                    .execute("INSERT INTO host_drift (host_id, module, kind, key, summary, detected_at) VALUES ('home', 'web', 'nomad.job', 'web', '', '')", [])
                    .map_err(db_error)?;
                db.placements().restate("home", Some("web"))
            })
            .await
            .unwrap();
        let (state, message) = standing(&store).await;
        assert_eq!(state, State::NeedsYou);
        assert!(message.contains("1 resource"), "{message}");

        // Suspended, its drift is nobody's to repair.
        let suspended = buckle_api::PausedUnit {
            target: "home".into(),
            unit: "web".into(),
            note: String::new(),
            by: "ada".into(),
            at: Utc::now(),
            review_at: None,
        };
        let drifted = store
            .call(move |db| {
                let before = db.placements().drifted("nomad/web")?;
                db.paused().set(&suspended)?;
                db.placements().restate("home", Some("web"))?;
                let stood = db.placements().state("home", "nomad/web")?;
                assert_eq!(stood.unwrap().standing.state, State::Off);
                let while_off = db.placements().drifted("nomad/web")?;
                db.paused().remove("home", "web")?;
                db.placements().restate("home", Some("web"))?;
                Ok((before, while_off))
            })
            .await
            .unwrap();
        assert_eq!(drifted, (1, 0));

        let reading = |status: &str| HealthEventRecord {
            module: "web".into(),
            check: "http".into(),
            kind: "http".into(),
            required: true,
            scope: "drift".into(),
            status: status.into(),
            reason: None,
            rollout: None,
            revision: "r1".into(),
            at: Utc::now(),
            until: None,
        };
        let (fails, passes) = (reading("fail"), reading("pass"));
        store
            .call(move |db| db.health().record("home", false, &[fails]))
            .await
            .unwrap();
        let (state, message) = standing(&store).await;
        assert_eq!(state, State::Failed);
        assert!(message.contains("http"), "{message}");

        let applying = Status::new(State::Working, "Applying");
        store
            .call(move |db| db.placements().tell("home", "nomad/web", Some(&applying)))
            .await
            .unwrap();
        assert_eq!(standing(&store).await.0, State::Working);

        store
            .call(move |db| {
                db.placements().tell("home", "nomad/web", None)?;
                db.health().record("home", false, &[passes])?;
                db.drift().clear("home", ["web"])
            })
            .await
            .unwrap();
        assert_eq!(standing(&store).await.0, State::Ok);
    }

    /// A unit says what its most pressing placement says, and is counted on
    /// all of its targets however it was found.
    #[rstest::rstest]
    #[case::all_of_them(None)]
    #[case::by_its_name(Some("WEB"))]
    #[case::by_one_of_its_targets(Some("pi-3"))]
    #[tokio::test]
    async fn a_unit_stands_as_the_worst_of_all_its_placements(#[case] text: Option<&'static str>) {
        let store = Store::in_memory().await.unwrap();
        let found = store
            .call(move |db| {
                for target in ["pi-1", "pi-2", "pi-3"] {
                    db.placements().put(&placed(target, "host/Web", "digest"))?;
                }
                let failed = Status::new(State::Failed, "broke");
                db.placements().tell("pi-2", "host/Web", Some(&failed))?;
                db.placements().units(&PlacementQuery {
                    text: text.map(str::to_owned),
                    limit: 10,
                    ..Default::default()
                })
            })
            .await
            .unwrap();
        let [unit] = found.items.as_slice() else {
            panic!("{:?}", found.items);
        };
        assert_eq!(unit.standing, Status::new(State::Failed, "broke"));
        assert_eq!((unit.targets, unit.target.as_deref()), (3, None));
    }

    /// Going from page to page shows each placement once, the most pressing
    /// first, and counts them all on every page.
    #[rstest::rstest]
    #[case::placements(false)]
    #[case::units(true)]
    #[tokio::test]
    async fn pages_show_each_once_the_most_pressing_first(#[case] units: bool) {
        let store = Store::in_memory().await.unwrap();
        store
            .call(|db| {
                for i in 0..25 {
                    let unit = format!("nomad/app-{i:02}");
                    db.placements().put(&placed("home", &unit, "digest"))?;
                    if i % 5 == 0 {
                        let failed = Status::new(State::Failed, "broke");
                        db.placements().tell("home", &unit, Some(&failed))?;
                    }
                }
                Ok(())
            })
            .await
            .unwrap();
        let mut query = PlacementQuery {
            driver: Some("nomad".into()),
            limit: 10,
            ..Default::default()
        };
        let mut seen: Vec<(State, String)> = Vec::new();
        loop {
            let asked = query.clone();
            let (page, counts) = store
                .read(move |db| {
                    Ok(match units {
                        true => {
                            let page = db.placements().units(&asked)?;
                            let items = page.items.into_iter();
                            let items = items.map(|u| (u.standing.state, u.unit, String::new()));
                            (items.collect::<Vec<_>>(), page.counts)
                        }
                        false => {
                            let page = db.placements().list(&asked)?;
                            let items = page.items.into_iter();
                            let items = items.map(|p| (p.standing.state, p.unit, p.target));
                            (items.collect(), page.counts)
                        }
                    })
                })
                .await
                .unwrap();
            let counts: Vec<_> = counts.iter().map(|c| (c.state, c.count)).collect();
            assert_eq!(counts, [(State::Failed, 5), (State::Ok, 20)]);
            let Some(last) = page.last().cloned() else {
                break;
            };
            seen.extend(page.into_iter().map(|(state, unit, _)| (state, unit)));
            query.after = Some(last);
        }
        let mut sorted = seen.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(seen.len(), 25);
        assert_eq!(seen, sorted);
    }

    /// What a 2.x server's clusters run and its stacks last applied are
    /// known after the upgrade, so that the move to 3.0's layout can remove
    /// what it drops and leaves alone what it does not change.
    #[tokio::test]
    async fn an_upgrade_from_2_x_knows_what_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("buckle.db");
        let store = Store::open_with(&path, &MIGRATIONS[..23]).await.unwrap();
        store
            .call(|db| {
                db.conn()
                    .execute_batch(
                        r#"
INSERT INTO hosts (host_id, status, first_seen, kind, cluster, applied_revision) VALUES
    ('home', 'active', '2026-01-01T00:00:00Z', 'cluster', '{"kind":"nomad"}', 'r2'),
    ('lab', 'active', '2026-01-01T00:00:00Z', 'cluster', '{"kind":"nomad"}', NULL),
    ('pi-1', 'active', '2026-01-01T00:00:00Z', 'host', NULL, 'r2'),
    ('stack:dns', 'active', '2026-01-01T00:00:00Z', 'stack', NULL, 'r2');
INSERT INTO rollouts (id, revision, state, policy, started_at, triggered_by, detail) VALUES
    ('nil', 'r0', 'completed', '{}', '2025-12-31T00:00:00Z', 'alice', '{"phases":[{"name":"p"},{"name":"q"}]}'),
    ('one', 'r1', 'completed', '{}', '2026-01-01T00:00:00Z', 'alice', '{}'),
    ('two', 'r2', 'completed', '{}', '2026-01-02T00:00:00Z', 'alice', '{"reapply":true}');
INSERT INTO rollout_hosts (rollout, host, workload, phase, state, created_at, updated_at, detail) VALUES
    ('nil', 'home', 'web', 'p', 'healthy', '2025-12-31T00:00:00Z', '2025-12-31T00:00:00Z', '{"phase_index":0,"plan_changes":0}'),
    ('nil', 'home', 'old', 'q', 'healthy', '2025-12-31T00:00:00Z', '2025-12-31T00:00:00Z', '{"phase_index":1,"plan_changes":2}'),
    ('one', 'home', 'web', 'p', 'healthy', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '{}'),
    ('one', 'home', 'old', 'p', 'healthy', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '{}'),
    ('one', 'lab', 'web', 'p', 'healthy', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '{}'),
    ('two', 'home', 'web', 'p', 'failed', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z', '{}'),
    ('two', 'home', 'new', 'p', 'failed', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z', '{}'),
    ('two', 'home', 'held', 'p', 'planned', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z', '{"applied_at":"2026-01-02T00:00:00Z"}'),
    ('two', 'home', 'old', 'p', 'healthy', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z', '{"removal":true}'),
    ('two', 'pi-1', '', 'p', 'healthy', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z', '{}');
UPDATE rollouts SET live = 0;
INSERT INTO runs (run_id, host, rollout, revision, plan_digest, started_at, finished_at, outcome, changes) VALUES
    ('idle', 'home', 'nil', 'r0', 'a', '2025-12-31T00:00:00Z', '2025-12-31T00:00:00Z', 'succeeded', 0),
    ('busy', 'home', 'nil', 'r0', 'b', '2025-12-31T00:00:00Z', '2025-12-31T00:00:00Z', 'succeeded', 2),
    ('last', 'home', 'one', 'r1', 'c', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 'succeeded', 0);
INSERT INTO run_events (run_id, key, seq, event, at) VALUES ('idle', 'k', 1, '{}', ''), ('busy', 'k', 1, '{}', '');
INSERT INTO kv (key, value) VALUES
    ('stack.applied/dns', '{"inputs":"abc","at":"2026-01-02T00:00:00Z"}');
"#,
                    )
                    .map_err(db_error)
            })
            .await
            .unwrap();
        drop(store);

        let store = Store::open(&path).await.unwrap();
        let (found, left) = store
            .call(|db| Ok((db.placements().all()?, db.kv().get("stack.applied/dns")?)))
            .await
            .unwrap();
        let found: Vec<_> = found
            .iter()
            .map(|p| (p.target.as_str(), p.unit.as_str(), p.revision.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                ("home", "nomad/held", "r2"),
                ("home", "nomad/web", "r2"),
                // It never converged on anything as a whole.
                ("lab", "nomad/web", "r1"),
                ("stack:dns", "terraform/dns", "r2")
            ]
        );
        assert_eq!(left, None);
        let strings = |sql: &'static str| {
            let store = store.clone();
            async move {
                store
                    .call(move |db| {
                        let mut stmt = db.conn().prepare(sql).map_err(db_error)?;
                        let rows = stmt.query_map([], |r| r.get(0)).map_err(db_error)?;
                        rows.collect::<Result<Vec<Option<String>>, _>>()
                            .map_err(db_error)
                    })
                    .await
                    .unwrap()
                    .into_iter()
                    .map(Option::unwrap_or_default)
                    .collect::<Vec<_>>()
            }
        };
        assert_eq!(
            strings("SELECT json_extract(detail, '$.repair') FROM rollouts ORDER BY id").await,
            ["", "", "{}"]
        );
        assert_eq!(
            strings("SELECT inputs FROM placements WHERE inputs != ''").await,
            ["abc"]
        );
        // What changed nothing is a number, and the rest is history.
        assert_eq!(
            strings("SELECT rollout || '/' || workload FROM rollout_hosts WHERE rollout = 'nil'")
                .await,
            ["nil/old"]
        );
        assert_eq!(
            strings("SELECT CAST(json_extract(value, '$.unchanged') AS TEXT) FROM rollouts, json_each(detail, '$.phases') WHERE rollouts.id = 'nil'").await,
            ["1", "0"]
        );
        assert_eq!(
            strings("SELECT run_id FROM runs ORDER BY run_id").await,
            ["busy", "last"]
        );
        assert_eq!(strings("SELECT run_id FROM run_events").await, ["busy"]);
    }
}
