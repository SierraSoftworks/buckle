//! What the attention list last held, and the webhook outbox.
//!
//! `attention_open` holds each item the server has announced as opened and
//! not yet resolved, so a restart neither repeats nor loses an edge.
//! `webhook_outbox` holds each event per webhook until it is delivered, in
//! order; `webhook_status` remembers whether a webhook has been failing.

use super::{db_error, from_json, parse_ts, parse_ts_opt, to_json, ts};
use buckle_api::attention::{AttentionItem, IdentityRefusal};
use buckle_core::Result;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};

/// An item announced as opened.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenItem {
    pub item: AttentionItem,
    pub opened_at: DateTime<Utc>,
}

/// One event waiting for a webhook.
#[derive(Debug, Clone, PartialEq)]
pub struct OutboxRow {
    pub id: i64,
    pub hook: String,
    /// Sent as `X-Buckle-Delivery`; the same on every attempt.
    pub delivery: String,
    pub event: String,
    /// The exact body, so every attempt is signed alike.
    pub payload: String,
    pub created_at: DateTime<Utc>,
    pub attempts: u32,
    pub next_at: DateTime<Utc>,
    pub last_error: Option<String>,
}

/// A webhook's delivery health.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HookStatus {
    /// The first failure since the last success.
    pub failing_since: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub last_success: Option<DateTime<Utc>>,
    /// Events waiting for it.
    pub queued: u32,
}

/// Repository over `attention_open`, `webhook_outbox` and `webhook_status`.
pub struct Notifications<'c> {
    conn: &'c Connection,
}

impl<'c> Notifications<'c> {
    pub(super) fn new(conn: &'c Connection) -> Self {
        Self { conn }
    }

    /// Every item announced as opened and not resolved.
    pub fn open_items(&self) -> Result<Vec<OpenItem>> {
        let mut stmt = self
            .conn
            .prepare("SELECT item, opened_at FROM attention_open ORDER BY opened_at, id")
            .map_err(db_error)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(db_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_error)?;
        rows.into_iter()
            .map(|(item, at)| {
                Ok(OpenItem {
                    item: from_json(&item)?,
                    opened_at: parse_ts(&at)?,
                })
            })
            .collect()
    }

    /// Records `item` as open (or its latest wording, when already open).
    pub fn upsert_open(&self, item: &AttentionItem, opened_at: DateTime<Utc>) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO attention_open (id, item, opened_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(id) DO UPDATE SET item = excluded.item",
                params![item.id, to_json(item)?, ts(opened_at)],
            )
            .map_err(db_error)?;
        Ok(())
    }

    pub fn resolve(&self, id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM attention_open WHERE id = ?1", params![id])
            .map_err(db_error)?;
        Ok(())
    }

    /// Queues `payload` for `hook`, due now.
    pub fn enqueue(
        &self,
        hook: &str,
        delivery: &str,
        event: &str,
        payload: &str,
        at: DateTime<Utc>,
    ) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO webhook_outbox (hook, delivery, event, payload, created_at, next_at) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                params![hook, delivery, event, payload, ts(at)],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// The oldest event waiting for `hook`: deliveries go out in order.
    pub fn head(&self, hook: &str) -> Result<Option<OutboxRow>> {
        self.conn
            .query_row(
                "SELECT id, hook, delivery, event, payload, created_at, attempts, next_at, last_error FROM webhook_outbox WHERE hook = ?1 ORDER BY id LIMIT 1",
                params![hook],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, u32>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, Option<String>>(8)?,
                    ))
                },
            )
            .optional()
            .map_err(db_error)?
            .map(
                |(id, hook, delivery, event, payload, created, attempts, next, last_error)| {
                    Ok(OutboxRow {
                        id,
                        hook,
                        delivery,
                        event,
                        payload,
                        created_at: parse_ts(&created)?,
                        attempts,
                        next_at: parse_ts(&next)?,
                        last_error,
                    })
                },
            )
            .transpose()
    }

    /// Removes an event: delivered, or given up on.
    pub fn remove(&self, id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM webhook_outbox WHERE id = ?1", params![id])
            .map_err(db_error)?;
        Ok(())
    }

    /// Records a failed attempt and when to try again.
    pub fn retry_at(&self, id: i64, next_at: DateTime<Utc>, error: &str) -> Result<()> {
        self.conn
            .execute(
                "UPDATE webhook_outbox SET attempts = attempts + 1, next_at = ?2, last_error = ?3 WHERE id = ?1",
                params![id, ts(next_at), error],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// Drops the events of webhooks no longer configured.
    pub fn forget_hooks_except(&self, hooks: &[String]) -> Result<usize> {
        let keep = to_json(&hooks)?;
        let n = self
            .conn
            .execute(
                "DELETE FROM webhook_outbox WHERE hook NOT IN (SELECT value FROM json_each(?1))",
                params![keep],
            )
            .map_err(db_error)?;
        self.conn
            .execute(
                "DELETE FROM webhook_status WHERE hook NOT IN (SELECT value FROM json_each(?1))",
                params![keep],
            )
            .map_err(db_error)?;
        Ok(n)
    }

    /// A delivery to `hook` succeeded.
    pub fn hook_ok(&self, hook: &str, at: DateTime<Utc>) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO webhook_status (hook, failing_since, last_error, last_success) VALUES (?1, NULL, NULL, ?2)
                 ON CONFLICT(hook) DO UPDATE SET failing_since = NULL, last_error = NULL, last_success = excluded.last_success",
                params![hook, ts(at)],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// A delivery to `hook` failed; it has been failing since the first
    /// failure after its last success.
    pub fn hook_failed(&self, hook: &str, at: DateTime<Utc>, error: &str) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO webhook_status (hook, failing_since, last_error) VALUES (?1, ?2, ?3)
                 ON CONFLICT(hook) DO UPDATE SET failing_since = COALESCE(failing_since, excluded.failing_since), last_error = excluded.last_error",
                params![hook, ts(at), error],
            )
            .map_err(db_error)?;
        Ok(())
    }

    pub fn hook_status(&self, hook: &str) -> Result<HookStatus> {
        let row = self
            .conn
            .query_row(
                "SELECT failing_since, last_error, last_success FROM webhook_status WHERE hook = ?1",
                params![hook],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(db_error)?;
        let queued: u32 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM webhook_outbox WHERE hook = ?1",
                params![hook],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        let (failing_since, last_error, last_success) = row.unwrap_or_default();
        Ok(HookStatus {
            failing_since: parse_ts_opt(failing_since)?,
            last_error,
            last_success: parse_ts_opt(last_success)?,
            queued,
        })
    }

    /// The identities refused since `since` and not issued after all, the
    /// latest refusal per host, target and purpose, from the audit log
    /// (`identity.denied`, `identity.issued`).
    pub fn identity_refusals(&self, since: DateTime<Utc>) -> Result<Vec<IdentityRefusal>> {
        // Refusals are few and what is issued is not, so the log is searched
        // for what followed each refusal.
        let mut stmt = self.conn.prepare(REFUSALS).map_err(db_error)?;
        let rows = stmt
            .query_map(params![ts(since)], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })
            .map_err(db_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_error)?;
        rows.into_iter()
            .map(|(host, target, purpose, message, at)| {
                Ok(IdentityRefusal {
                    reason: match message.split_once(": ") {
                        Some((_, reason)) => reason.to_owned(),
                        None => message,
                    },
                    host,
                    target,
                    purpose,
                    at: parse_ts(&at)?,
                })
            })
            .collect()
    }
}

const REFUSALS: &str = "SELECT d.actor, COALESCE(d.subject, ''), COALESCE(json_extract(d.detail, '$.purpose'), ''), d.message, d.at
 FROM audit_log d INDEXED BY audit_log_denied WHERE d.action = 'identity.denied' AND d.at >= ?1
 AND NOT EXISTS (SELECT 1 FROM audit_log l WHERE l.subject IS d.subject AND l.id > d.id
     AND l.action IN ('identity.issued', 'identity.denied') AND l.actor = d.actor
     AND json_extract(l.detail, '$.purpose') IS json_extract(d.detail, '$.purpose'))
 ORDER BY d.at, d.id";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{NewAudit, Store};
    use buckle_api::attention::{AttentionKind, AttentionSubject, AttentionTone, SubjectKind};
    use chrono::Duration;

    fn now() -> DateTime<Utc> {
        use chrono::SubsecRound;
        Utc::now().trunc_subsecs(6)
    }

    fn item(id: &str, summary: &str) -> AttentionItem {
        AttentionItem {
            id: id.into(),
            kind: AttentionKind::Offline,
            tone: AttentionTone::Warn,
            subject: AttentionSubject::new(SubjectKind::Host, "pi-1"),
            summary: summary.into(),
            since: None,
            opened_at: None,
        }
    }

    #[tokio::test]
    async fn open_items_keep_their_first_opening_and_latest_wording() {
        let store = Store::in_memory().await.unwrap();
        let t0 = now();
        let open = store
            .call(move |db| {
                let n = db.notifications();
                n.upsert_open(&item("a", "one"), t0)?;
                n.upsert_open(&item("a", "two"), t0 + Duration::minutes(1))?;
                n.upsert_open(&item("b", "b"), t0)?;
                n.resolve("b")?;
                n.open_items()
            })
            .await
            .unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(
            (open[0].item.summary.as_str(), open[0].opened_at),
            ("two", t0)
        );
    }

    #[tokio::test]
    async fn the_outbox_is_ordered_per_hook_and_tracks_failures() {
        let store = Store::in_memory().await.unwrap();
        let t0 = now();
        let (head, status, after) = store
            .call(move |db| {
                let n = db.notifications();
                n.enqueue("a", "d1", "attention.opened", "{}", t0)?;
                n.enqueue("b", "d2", "attention.opened", "{}", t0)?;
                n.enqueue("a", "d3", "attention.resolved", "{}", t0)?;
                let head = n.head("a")?.unwrap();
                n.retry_at(head.id, t0 + Duration::seconds(30), "boom")?;
                n.hook_failed("a", t0, "boom")?;
                n.hook_failed("a", t0 + Duration::seconds(30), "again")?;
                let status = n.hook_status("a")?;
                n.remove(head.id)?;
                n.hook_ok("a", t0 + Duration::minutes(1))?;
                n.forget_hooks_except(&["a".into()])?;
                Ok((
                    head,
                    status,
                    (n.head("a")?, n.head("b")?, n.hook_status("a")?),
                ))
            })
            .await
            .unwrap();
        assert_eq!(head.delivery, "d1");
        assert_eq!(status.failing_since, Some(t0));
        assert_eq!(status.last_error.as_deref(), Some("again"));
        assert_eq!(status.queued, 2);
        assert_eq!(after.0.unwrap().delivery, "d3");
        assert!(
            after.1.is_none(),
            "an unconfigured hook's events are dropped"
        );
        assert_eq!(after.2.failing_since, None);
    }

    #[tokio::test]
    async fn a_refusal_stands_until_the_identity_is_issued() {
        let store = Store::in_memory().await.unwrap();
        let t0 = now();
        let entry = move |action: &str, target: &str, purpose: &str, second| NewAudit {
            at: t0 + Duration::seconds(second),
            actor: "pi-1".into(),
            action: format!("identity.{action}"),
            outcome: String::new(),
            subject: Some(target.into()),
            message: format!("{action} {target}: at {second}"),
            detail: Some(serde_json::json!({ "purpose": purpose })),
            trace_id: None,
        };
        let list = store
            .call(move |db| {
                for e in [
                    entry("denied", "long ago", "deploy", -2 * 24 * 60 * 60),
                    entry("denied", "issued since", "deploy", 0),
                    entry("issued", "issued since", "deploy", 1),
                    entry("issued", "refused twice", "deploy", 0),
                    entry("denied", "refused twice", "deploy", 1),
                    entry("denied", "refused twice", "deploy", 2),
                    entry("issued", "refused twice", "acl", 3),
                ] {
                    db.audit().add(&e)?;
                }
                db.notifications().identity_refusals(t0 - Duration::days(1))
            })
            .await
            .unwrap();
        let got: Vec<_> = list
            .iter()
            .map(|r| (r.target.as_str(), r.purpose.as_str(), r.reason.as_str()))
            .collect();
        assert_eq!(got, vec![("refused twice", "deploy", "at 2")]);
    }

    /// The attention list is worked out every few seconds, and the audit log
    /// only grows.
    #[tokio::test]
    async fn refusals_are_found_without_reading_the_whole_audit_log() {
        let store = Store::in_memory().await.unwrap();
        let plan = store
            .call(|db| crate::store::query_plan(db, REFUSALS, params!["2026-01-01"]))
            .await
            .unwrap();
        assert!(
            plan.iter().all(|step| !step.starts_with("SCAN")),
            "{plan:#?}"
        );
    }
}
