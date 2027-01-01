//! What each unit last applied on each target: one row per placement,
//! overwritten. A rollout has work for a placement only when what it gives
//! the unit differs from this.

use super::{db_error, parse_ts, ts};
use buckle_core::Result;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, params};

/// A unit as it last applied on a target. There is none from the moment an
/// apply that changes it is sent until one succeeds: until then it may be
/// anywhere between the two.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacementRecord {
    /// The target's id (`stack:NAME` for a Terraform unit).
    pub target: String,
    /// The unit's path, such as `host/web`.
    pub unit: String,
    /// The digest of what it was given; while that is unchanged there is
    /// nothing to plan. Empty when it is not known.
    pub inputs: String,
    pub revision: String,
    /// The rollout that applied it.
    pub rollout: Option<String>,
    pub at: DateTime<Utc>,
}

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
                    r.get::<_, String>(5)?,
                ))
            })
            .map_err(db_error)?;
        rows.map(|row| {
            let (mut record, at) = row.map_err(db_error)?;
            record.at = parse_ts(&at)?;
            Ok(record)
        })
        .collect()
    }

    pub fn all(&self) -> Result<Vec<PlacementRecord>> {
        self.select("", [])
    }

    /// The units on `target`, by path.
    pub fn of(&self, target: &str) -> Result<Vec<PlacementRecord>> {
        self.select("WHERE target = ?1 ORDER BY unit", [target])
    }

    pub fn put(&self, record: &PlacementRecord) -> Result<()> {
        self.conn
            .prepare_cached(&format!(
                "INSERT OR REPLACE INTO placements ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6)"
            ))
            .and_then(|mut q| {
                q.execute(params![
                    record.target,
                    record.unit,
                    record.inputs,
                    record.revision,
                    record.rollout,
                    ts(record.at)
                ])
            })
            .map_err(db_error)?;
        Ok(())
    }

    pub fn remove(&self, target: &str, unit: &str) -> Result<()> {
        self.conn
            .execute(
                "DELETE FROM placements WHERE target = ?1 AND unit = ?2",
                [target, unit],
            )
            .map_err(db_error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{MIGRATIONS, Store, db_error};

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
    ('pi-1', 'active', '2026-01-01T00:00:00Z', 'host', NULL, 'r2'),
    ('stack:dns', 'active', '2026-01-01T00:00:00Z', 'stack', NULL, 'r2');
INSERT INTO rollouts (id, revision, state, policy, started_at, triggered_by, detail) VALUES
    ('one', 'r1', 'completed', '{}', '2026-01-01T00:00:00Z', 'alice', '{}'),
    ('two', 'r2', 'completed', '{}', '2026-01-02T00:00:00Z', 'alice', '{"reapply":true}');
INSERT INTO rollout_hosts (rollout, host, workload, phase, state, created_at, updated_at, detail) VALUES
    ('one', 'home', 'web', 'p', 'healthy', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '{}'),
    ('one', 'home', 'old', 'p', 'healthy', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '{}'),
    ('two', 'home', 'web', 'p', 'failed', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z', '{}'),
    ('two', 'home', 'old', 'p', 'healthy', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z', '{"removal":true}'),
    ('two', 'pi-1', '', 'p', 'healthy', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z', '{}');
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
            .map(|p| (p.target.as_str(), p.unit.as_str(), p.inputs.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                ("home", "nomad/web", ""),
                ("stack:dns", "terraform/dns", "abc")
            ]
        );
        assert_eq!(left, None);
        let repairs: Vec<Option<String>> = store
            .call(|db| {
                let sql = "SELECT json_extract(detail, '$.repair') FROM rollouts ORDER BY id";
                let mut stmt = db.conn().prepare(sql).map_err(db_error)?;
                let rows = stmt.query_map([], |r| r.get(0)).map_err(db_error)?;
                rows.collect::<Result<_, _>>().map_err(db_error)
            })
            .await
            .unwrap();
        assert_eq!(repairs, [None, Some("{}".to_owned())]);
    }
}
