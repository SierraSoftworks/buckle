//! Plan documents.
//!
//! A plan is hundreds of kilobytes, and a rollout row changes state many
//! times over one plan, so rows name their plans ([`PlanDoc`]) and the
//! documents live here, each written once and read only by what shows or
//! acts on it. [`super::retention`] removes the ones no row names any more.

use super::cache::Caches;
use super::db_error;
use buckle_api::PlanView;
use buckle_core::Result;
use buckle_core::plan::Plan;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use std::sync::Arc;

/// A plan document by id, with its text when it was made here rather than
/// read back from a row.
#[derive(Clone)]
pub struct PlanDoc {
    id: Arc<str>,
    json: Option<Arc<str>>,
}

impl PlanDoc {
    /// The document `json` (as an agent sends it); `None` when it is not JSON.
    pub fn new(json: &[u8]) -> Option<Self> {
        let json = std::str::from_utf8(json).ok()?;
        serde_json::from_str::<serde::de::IgnoredAny>(json).ok()?;
        Some(Self {
            id: hex::encode(Sha256::digest(json)).into(),
            json: Some(json.into()),
        })
    }

    /// The stored document `id`.
    pub(super) fn stored(id: String) -> Self {
        Self {
            id: id.into(),
            json: None,
        }
    }

    /// What identifies the document: equal ids are equal documents.
    pub fn id(&self) -> &str {
        &self.id
    }
}

impl PartialEq for PlanDoc {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for PlanDoc {}

impl std::fmt::Debug for PlanDoc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PlanDoc({})", self.id)
    }
}

impl Serialize for PlanDoc {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.id)
    }
}

impl<'de> Deserialize<'de> for PlanDoc {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        String::deserialize(d).map(Self::stored)
    }
}

/// Repository over `plans`.
pub struct Plans<'c> {
    conn: &'c Connection,
    caches: &'c Caches,
}

impl<'c> Plans<'c> {
    pub(super) fn new(conn: &'c Connection, caches: &'c Caches) -> Self {
        Self { conn, caches }
    }

    /// Stores `doc`, unless it is stored already.
    pub fn save(&self, doc: &PlanDoc) -> Result<()> {
        let Some(json) = &doc.json else {
            return Ok(());
        };
        let known = self
            .conn
            .prepare_cached("SELECT 1 FROM plans WHERE id = ?1")
            .and_then(|mut s| s.exists(params![doc.id()]))
            .map_err(db_error)?;
        if !known {
            self.conn
                .execute(
                    "INSERT INTO plans (id, doc) VALUES (?1, ?2)",
                    params![doc.id(), json.as_ref()],
                )
                .map_err(db_error)?;
        }
        Ok(())
    }

    /// The document's text.
    pub fn text(&self, doc: &PlanDoc) -> Result<Option<Arc<str>>> {
        if let Some(json) = &doc.json {
            return Ok(Some(json.clone()));
        }
        self.conn
            .prepare_cached("SELECT doc FROM plans WHERE id = ?1")
            .and_then(|mut s| s.query_row(params![doc.id()], |r| r.get(0)).optional())
            .map_err(db_error)
    }

    /// The plan, or `None` when the document is gone or is not a plan this
    /// server can read.
    pub fn read(&self, doc: Option<&PlanDoc>) -> Result<Option<Plan>> {
        let Some(doc) = doc else { return Ok(None) };
        let Some(json) = self.text(doc)? else {
            return Ok(None);
        };
        Ok(parse(&json))
    }

    /// The plan as the UI reads it. The most recent are kept in memory.
    pub fn view(&self, doc: &PlanDoc) -> Result<Option<Arc<PlanView>>> {
        if let Some(view) = self.caches.plan(doc.id()) {
            return Ok(Some(view));
        }
        let Some(json) = self.text(doc)? else {
            return Ok(None);
        };
        let Some(plan) = parse(&json) else {
            return Ok(None);
        };
        let view = Arc::new(crate::views::plan_view(&plan));
        self.caches.keep_plan(doc.id(), json.len(), view.clone());
        Ok(Some(view))
    }
}

fn parse(json: &str) -> Option<Plan> {
    serde_json::from_str(json)
        .map_err(|e| tracing::debug!(error = %e, "a stored plan could not be read"))
        .ok()
}

/// Removes the documents no rollout row names; how many.
pub(super) fn sweep(conn: &Connection) -> Result<usize> {
    conn.execute(
        "DELETE FROM plans WHERE id NOT IN (
            SELECT plan FROM rollout_hosts WHERE plan IS NOT NULL
            UNION
            SELECT json_extract(e.value, '$.plan') FROM rollout_hosts h, json_each(CASE WHEN json_valid(h.detail) THEN h.detail ELSE '{}' END, '$.earlier') e
            WHERE json_extract(e.value, '$.plan') IS NOT NULL)",
        [],
    )
    .map_err(db_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use crate::store::rollouts::tests::{host_row, rollout};

    #[tokio::test]
    async fn a_plan_is_stored_once_and_goes_with_its_last_row() {
        let store = Store::in_memory().await.unwrap();
        let count = |db: &crate::store::Db<'_>| -> i64 {
            db.conn()
                .query_row("SELECT COUNT(*) FROM plans", [], |r| r.get(0))
                .unwrap()
        };
        store
            .call(move |db| {
                db.rollouts()
                    .save(&rollout("ro", "r", buckle_api::RolloutState::Rolling))?;
                let plan = PlanDoc::new(br#"{"a": 1}"#);
                for host in ["pi-1", "pi-2"] {
                    let mut row = host_row("ro", host, "r");
                    row.plan = plan.clone();
                    db.rollouts().save_host(&row)?;
                    db.rollouts().save_host(&row)?;
                }
                assert_eq!(count(db), 1);
                let read = db.rollouts().host("ro", "pi-1", "")?.unwrap();
                assert_eq!(read.plan, plan);
                assert_eq!(
                    db.plans().text(&read.plan.unwrap())?.as_deref(),
                    Some(r#"{"a": 1}"#)
                );

                db.rollouts().delete_host("ro", "pi-1")?;
                assert_eq!(sweep(db.conn())?, 0, "pi-2 still names it");
                db.rollouts().delete_host("ro", "pi-2")?;
                assert_eq!(sweep(db.conn())?, 1);
                Ok(())
            })
            .await
            .unwrap();
    }

    #[rstest::rstest]
    #[case::not_json(b"not json", false)]
    #[case::null(b"null", false)]
    #[case::not_a_plan(b"{}", false)]
    #[case::plan(&serde_json::to_vec(&crate::views::tests::review_plan()).unwrap(), true)]
    #[tokio::test]
    async fn only_a_readable_plan_has_a_view(#[case] json: &[u8], #[case] readable: bool) {
        let doc = PlanDoc::new(json);
        let store = Store::in_memory().await.unwrap();
        let view = store
            .call(move |db| {
                let Some(doc) = doc else { return Ok(None) };
                db.plans().save(&doc)?;
                db.plans().view(&PlanDoc::stored(doc.id().to_owned()))
            })
            .await
            .unwrap();
        assert_eq!(view.is_some(), readable);
    }
}
