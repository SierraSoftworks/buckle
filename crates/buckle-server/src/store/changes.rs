//! What changed last: each placement, target and rollout that ever did, once,
//! numbered in the order of its latest change. The database keeps it up by
//! triggers (see the migration), so whatever writes a record is seen.

use super::db_error;
use buckle_core::Result;
use rusqlite::{Connection, params};

/// A record that changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Changed {
    Placement { target: String, unit: String },
    Target(String),
    Rollout(String),
}

/// Repository over `changes`.
pub struct ChangeFeed<'c> {
    conn: &'c Connection,
}

impl<'c> ChangeFeed<'c> {
    pub(super) fn new(conn: &'c Connection) -> Self {
        Self { conn }
    }

    /// The number of the latest change.
    pub fn latest(&self) -> Result<i64> {
        self.conn
            .query_row("SELECT COALESCE(MAX(seq), 0) FROM changes", [], |r| {
                r.get(0)
            })
            .map_err(db_error)
    }

    /// What changed after `seq`, oldest first, `limit` at most.
    pub fn since(&self, seq: i64, limit: u32) -> Result<Vec<Changed>> {
        let mut query = self
            .conn
            .prepare_cached(
                "SELECT kind, id, part FROM changes WHERE seq > ?1 ORDER BY seq LIMIT ?2",
            )
            .map_err(db_error)?;
        query
            .query_map(params![seq, limit], |r| {
                let (kind, id): (String, String) = (r.get(0)?, r.get(1)?);
                Ok(match kind.as_str() {
                    "placement" => Changed::Placement {
                        target: id,
                        unit: r.get(2)?,
                    },
                    "target" => Changed::Target(id),
                    _ => Changed::Rollout(id),
                })
            })
            .and_then(Iterator::collect)
            .map_err(db_error)
    }
}
