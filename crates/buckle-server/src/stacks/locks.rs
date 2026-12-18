//! Who may write a stack's state: one run at a time, until it says that it
//! is done and everything it saved is in the store. A runner that vanishes
//! keeps its lock, because what it did may not be in the state yet; it hands
//! that over when it is back, or an operator unlocks the stack.

use super::states::{StateError, States};
use crate::store::NewAudit;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Prefix of each stack's lock in the `kv` table.
pub(super) const PREFIX: &str = "stack.lock/";

type Result<T> = std::result::Result<T, StateError>;

/// The run that holds, or asks for, a stack's lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holder {
    pub host: String,
    pub run: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lock {
    #[serde(flatten)]
    pub holder: Holder,
    /// What the run does, for operators: `apply`, `import`.
    pub operation: String,
    pub since: DateTime<Utc>,
    /// The run is over; the store does not have all of its state yet.
    #[serde(default)]
    pub finished: bool,
}

pub(super) fn decode<T: serde::de::DeserializeOwned>(json: &str) -> Result<T> {
    serde_json::from_str(json).map_err(|e| {
        StateError::from(buckle_core::error::wrap_system(
            e,
            "The server's record of a stack cannot be read.",
            &["A newer server may have written it; upgrade this one."],
        ))
    })
}

impl States {
    /// Takes the stack's lock for a run. Asking again is fine.
    pub async fn lock(
        &self,
        stack: &str,
        holder: &Holder,
        operation: &str,
        at: DateTime<Utc>,
    ) -> Result<()> {
        let lock = Lock {
            holder: holder.clone(),
            operation: operation.to_owned(),
            since: at,
            finished: false,
        };
        let key = format!("{PREFIX}{stack}");
        let json = serde_json::to_string(&lock).expect("a lock serialises");
        // One closure on the store's only connection, so nothing gets
        // between the look and the write.
        let held = self
            .store
            .call(move |db| {
                let held = db.kv().get(&key)?;
                if held.is_none() {
                    db.kv().set(&key, &json)?;
                }
                Ok(held)
            })
            .await?;
        let Some(held) = held.map(|json| decode::<Lock>(&json)).transpose()? else {
            return Ok(());
        };
        if held.holder == *holder && !held.finished {
            return Ok(());
        }
        Err(if held.finished {
            StateError::blocked(
                format!(
                    "The last {} of {stack} is over, but its state is not in {} yet.",
                    held.operation,
                    self.describe()
                ),
                &["The server keeps trying; check that it can reach the store."],
            )
        } else {
            StateError::blocked(
                format!(
                    "{stack} is locked by an {} on {} since {}.",
                    held.operation,
                    held.holder.host,
                    held.since.format("%Y-%m-%d %H:%M UTC")
                ),
                &[
                    "Wait for it to end. If the runner is gone for good, unlock the stack; what the run changed may then be missing from its state.",
                ],
            )
        })
    }

    pub async fn locked(&self, stack: &str) -> Result<Option<Lock>> {
        let key = format!("{PREFIX}{stack}");
        let json = self.store.call(move |db| db.kv().get(&key)).await?;
        json.map(|json| decode(&json)).transpose()
    }

    /// The stack's lock, if this run holds it.
    pub async fn held_by(&self, stack: &str, holder: &Holder) -> Result<Lock> {
        match self.locked(stack).await? {
            Some(lock) if lock.holder == *holder && !lock.finished => Ok(lock),
            _ => Err(StateError::blocked(
                format!("This run no longer holds the lock of {stack}."),
                &[
                    "An operator unlocked the stack. The runner keeps the state it could not save; compare it with the current one before the next apply.",
                ],
            )),
        }
    }

    /// Ends a run's hold. Returns whether the store has all it saved; the
    /// lock stays until it does.
    pub async fn unlock(&self, stack: &str, holder: &Holder) -> Result<bool> {
        let Some(mut lock) = self.locked(stack).await? else {
            return Ok(true);
        };
        if lock.holder != *holder {
            return Ok(true);
        }
        let saved = self.flush(stack).await.is_ok();
        let key = format!("{PREFIX}{stack}");
        lock.finished = true;
        let json = serde_json::to_string(&lock).expect("a lock serialises");
        self.store
            .call(move |db| match saved {
                true => db.kv().delete(&key),
                false => db.kv().set(&key, &json),
            })
            .await?;
        Ok(saved)
    }

    /// Takes a stack's lock away from whoever holds it, on an operator's
    /// word.
    pub async fn force_unlock(
        &self,
        stack: &str,
        actor: &str,
        reason: &str,
        at: DateTime<Utc>,
    ) -> Result<Option<Lock>> {
        let Some(lock) = self.locked(stack).await? else {
            return Ok(None);
        };
        let key = format!("{PREFIX}{stack}");
        let entry = NewAudit {
            at,
            actor: actor.to_owned(),
            action: "stack.unlock".into(),
            outcome: "ok".into(),
            subject: Some(stack.to_owned()),
            message: format!(
                "{actor} unlocked {stack}, held by an {} on {}: {reason}",
                lock.operation, lock.holder.host
            ),
            detail: Some(serde_json::json!({ "lock": lock, "reason": reason })),
            trace_id: None,
        };
        self.store
            .call(move |db| {
                db.kv().delete(&key)?;
                db.audit().add(&entry)
            })
            .await?;
        Ok(Some(lock))
    }

    /// Releases the locks of runs that are over and fully saved.
    pub(super) async fn release_finished(&self) -> Result<()> {
        let locks = self.store.call(|db| db.kv().with_prefix(PREFIX)).await?;
        for (key, json) in locks {
            let stack = key.trim_start_matches(PREFIX).to_owned();
            if decode::<Lock>(&json)?.finished && self.is_saved(&stack).await? {
                self.store
                    .call(move |db| match db.kv().get(&key)? {
                        Some(now) if now == json => db.kv().delete(&key),
                        _ => Ok(()),
                    })
                    .await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::states::tests::{Fixture, state};
    use super::*;

    fn holder(host: &str, run: &str) -> Holder {
        Holder {
            host: host.into(),
            run: run.into(),
        }
    }

    #[tokio::test]
    async fn one_run_holds_a_stack_at_a_time() {
        let states = Fixture::new().await.states;
        let (mine, other) = (holder("pi-1", "1"), holder("pi-1", "2"));
        states
            .lock("dns", &mine, "apply", Utc::now())
            .await
            .unwrap();
        states
            .lock("dns", &mine, "apply", Utc::now())
            .await
            .unwrap();
        states
            .lock("grey", &other, "apply", Utc::now())
            .await
            .unwrap();
        let e = states.lock("dns", &other, "apply", Utc::now()).await;
        assert!(
            e.unwrap_err()
                .to_string()
                .contains("locked by an apply on pi-1")
        );
        assert!(states.held_by("dns", &other).await.is_err());

        // Only its holder ends it.
        states.unlock("dns", &other).await.unwrap();
        states.held_by("dns", &mine).await.unwrap();
        assert!(states.unlock("dns", &mine).await.unwrap());
        states
            .lock("dns", &other, "apply", Utc::now())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_lock_outlives_its_run_until_the_state_is_saved() {
        let f = Fixture::new().await;
        let (mine, next) = (holder("pi-1", "1"), holder("pi-2", "2"));
        f.states
            .lock("dns", &mine, "apply", Utc::now())
            .await
            .unwrap();
        f.reach(false);
        f.states
            .write("dns", state(1, "a", "x"), false)
            .await
            .unwrap_err();
        f.reach(true);
        f.states
            .write("dns", state(1, "a", "x"), false)
            .await
            .unwrap();
        f.reach(false);
        f.states
            .write("dns", state(2, "a", "x"), false)
            .await
            .unwrap();
        assert!(!f.states.unlock("dns", &mine).await.unwrap());
        assert!(f.states.held_by("dns", &mine).await.is_err());
        f.states.settle().await;
        f.states
            .lock("dns", &next, "apply", Utc::now())
            .await
            .unwrap_err();

        f.reach(true);
        f.states.settle().await;
        f.states
            .lock("dns", &next, "apply", Utc::now())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn an_operator_takes_a_lock_away_on_the_record() {
        let states = Fixture::new().await.states;
        let gone = holder("pi-1", "1");
        states
            .lock("dns", &gone, "apply", Utc::now())
            .await
            .unwrap();
        states
            .force_unlock("dns", "ben", "the disk died", Utc::now())
            .await
            .unwrap()
            .unwrap();
        assert!(states.held_by("dns", &gone).await.is_err());
        let page = states
            .store
            .call(|db| {
                db.audit().page(&crate::store::AuditFilter {
                    limit: 5,
                    ..Default::default()
                })
            })
            .await
            .unwrap();
        let entry = &page.items[0];
        assert_eq!(
            (entry.actor.as_str(), entry.action.as_str()),
            ("ben", "stack.unlock")
        );
        assert!(entry.message.contains("the disk died"));
    }
}
