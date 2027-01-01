//! Who may change a unit, where its driver needs that settled: one run at a
//! time, from before its Apply is sent until it has finished and everything it
//! saved is in the store. A plugin that vanishes keeps its lock, because what it
//! did may not be in the state yet; it hands that over when it is back, or an
//! operator unlocks the unit.

use super::states::{StateError, States, shown};
use crate::store::NewAudit;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// How long the end of a run waits for the store. What it does not have by then
/// is sent later, and the unit stays locked until it is there.
const PATIENCE: std::time::Duration = std::time::Duration::from_secs(10);

/// Prefix of each unit's lock in the `kv` table.
pub(super) const PREFIX: &str = "stack.lock/";

/// Where the unit's lock is kept.
pub(crate) fn record(unit: &str) -> String {
    format!("{PREFIX}{unit}")
}

/// The target that the unit is on.
fn on(unit: &str) -> String {
    match super::states::placed(unit) {
        Some((_, target)) => target.to_owned(),
        None => buckle_core::stacks::target(unit),
    }
}

/// The locks of the outside unit at `path`, each with its target.
pub fn of_unit(db: &crate::store::Db<'_>, path: &str) -> buckle_core::Result<Vec<(String, Lock)>> {
    let prefix = record(&super::states::key(path, ""));
    let held = db.kv().with_prefix(&prefix)?;
    let locks = held.into_iter().filter_map(|(key, json)| {
        let target = key.strip_prefix(&prefix)?.to_owned();
        Some((target, serde_json::from_str(&json).ok()?))
    });
    Ok(locks.collect())
}

/// The outside units that have a state or a lock on `target`, by their keys.
pub fn on_target(db: &crate::store::Db<'_>, target: &str) -> buckle_core::Result<Vec<String>> {
    let mut keys = std::collections::BTreeSet::new();
    for prefix in [PREFIX, super::states::KNOWN] {
        for (record, _) in db.kv().with_prefix(&format!("{prefix}_units/"))? {
            let key = &record[prefix.len()..];
            if super::states::placed(key).is_some_and(|(_, on)| on == target) {
                keys.insert(key.to_owned());
            }
        }
    }
    Ok(keys.into_iter().collect())
}

type Result<T> = std::result::Result<T, StateError>;

/// The run that holds, or asks for, a unit's lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holder {
    /// The plugin's name.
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
    /// The revision it applies.
    #[serde(default)]
    pub revision: String,
    /// How much the unit manages now, if the run has said so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<u32>,
    /// The run is over; the store does not have all of its state yet.
    #[serde(default)]
    pub finished: bool,
    /// The run has saved a state.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub begun: bool,
    /// The run was lost once it had begun: an operator has to unlock the unit.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unsure: bool,
}

pub(super) fn decode<T: serde::de::DeserializeOwned>(json: &str) -> Result<T> {
    serde_json::from_str(json).map_err(|e| {
        StateError::from(buckle_core::error::wrap_system(
            e,
            "The server's record of a unit cannot be read.",
            &["A newer server may have written it; upgrade this one."],
        ))
    })
}

/// What an operator's unlocking is in the audit log.
const UNLOCK: &str = "stack.unlock";

pub(super) fn encode(lock: &Lock) -> String {
    serde_json::to_string(lock).expect("a lock serialises")
}

/// The lock at `key` if the run of `holder` still has it, to change it in the
/// same turn.
pub(super) fn still_held(
    db: &crate::store::Db<'_>,
    key: &str,
    holder: &Holder,
) -> buckle_core::Result<Option<Lock>> {
    let lock = db.kv().get(key)?;
    let lock = lock.and_then(|json| serde_json::from_str::<Lock>(&json).ok());
    Ok(lock.filter(|lock| lock.holder == *holder && !lock.finished))
}

impl States {
    /// Takes the unit's lock for a run. Asking again is fine.
    pub async fn lock(
        &self,
        unit: &str,
        holder: &Holder,
        operation: &str,
        revision: &str,
        at: DateTime<Utc>,
    ) -> Result<()> {
        let lock = Lock {
            holder: holder.clone(),
            operation: operation.to_owned(),
            since: at,
            revision: revision.to_owned(),
            resources: None,
            finished: false,
            begun: false,
            unsure: false,
        };
        let key = record(unit);
        let json = encode(&lock);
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
                    "The last {} of {} is over, but its state is not in {} yet.",
                    held.operation,
                    shown(unit),
                    self.describe()
                ),
                &["The server keeps trying; check that it can reach the store."],
            )
        } else {
            let advice: &'static [&'static str] = if held.unsure {
                &[
                    "That host lost the run after it had begun, so nothing ends it: see what it changed, then unlock the unit and retry.",
                ]
            } else {
                &[
                    "Wait for it to end. If that host is gone for good, unlock the unit; what the run changed may then be missing from its state.",
                ]
            };
            StateError::blocked(
                format!(
                    "{} is locked by an {} on {} since {}.",
                    shown(unit),
                    held.operation,
                    held.holder.host,
                    held.since.format("%Y-%m-%d %H:%M UTC")
                ),
                advice,
            )
        })
    }

    pub async fn locked(&self, unit: &str) -> Result<Option<Lock>> {
        let key = record(unit);
        let json = self.store.call(move |db| db.kv().get(&key)).await?;
        json.map(|json| decode(&json)).transpose()
    }

    /// The unit's lock, if this run holds it.
    pub async fn held_by(&self, unit: &str, holder: &Holder) -> Result<Lock> {
        match self.locked(unit).await? {
            Some(lock) if lock.holder == *holder && !lock.finished => Ok(lock),
            _ => {
                let unlocked = self.unlocked_from(unit, holder).await?;
                let advice: &[&str] = match unlocked {
                    true => &[
                        "An operator unlocked the unit. Its host keeps the state it could not save; compare it with the current one before the next apply.",
                    ],
                    false => &[
                        "The run is over, as far as the server knows, or it never had the lock. Its host keeps what it could not save.",
                    ],
                };
                Err(StateError::blocked(
                    format!("This run no longer holds the lock of {}.", shown(unit)),
                    advice,
                ))
            }
        }
    }

    /// Whether an operator took the unit's lock away from `holder`.
    async fn unlocked_from(&self, unit: &str, holder: &Holder) -> Result<bool> {
        let (unit, holder) = (unit.to_owned(), holder.clone());
        let entries = self
            .store
            .call(move |db| db.audit().for_subject(&unit, 50))
            .await?;
        Ok(entries.into_iter().any(|e| {
            let of = e.detail.and_then(|mut d| Some(d.get_mut("lock")?.take()));
            let of = of.and_then(|lock| serde_json::from_value::<Lock>(lock).ok());
            e.action == UNLOCK && of.is_some_and(|lock| lock.holder == holder)
        }))
    }

    /// Ends the run of `holder`, and remembers what it leaves. Returns whether
    /// the store has all it saved; the lock stays until it does.
    pub async fn finish(&self, unit: &str, holder: &Holder, at: DateTime<Utc>) -> Result<bool> {
        let Some(lock) = self.locked(unit).await? else {
            return Ok(true);
        };
        if lock.holder != *holder || lock.finished {
            return Ok(!lock.finished);
        }
        self.note(unit, &lock, at).await?;
        let saved = tokio::time::timeout(PATIENCE, self.flush(unit)).await;
        let saved = matches!(saved, Ok(Ok(())));
        let (key, holder) = (record(unit), holder.clone());
        self.store
            .call(move |db| {
                // An operator may have unlocked it meanwhile.
                let Some(mut lock) = still_held(db, &key, &holder)? else {
                    return Ok(());
                };
                lock.finished = true;
                match saved {
                    true => db.kv().delete(&key),
                    false => db.kv().set(&key, &encode(&lock)),
                }
            })
            .await?;
        Ok(saved)
    }

    /// The run of `holder` is about to save a state.
    pub async fn begins(&self, unit: &str, holder: &Holder) -> Result<()> {
        self.mark(unit, holder, |lock| lock.begun = true).await
    }

    /// The plugin of `holder` lost its run once that had begun: its lock stays
    /// until an operator has looked at what it did.
    pub async fn is_unsure(&self, unit: &str, holder: &Holder) -> Result<()> {
        self.mark(unit, holder, |lock| lock.unsure = true).await
    }

    async fn mark(&self, unit: &str, holder: &Holder, mark: fn(&mut Lock)) -> Result<()> {
        let (key, holder) = (record(unit), holder.clone());
        let target = on(unit);
        let marked = self.store.call(move |db| {
            let Some(mut lock) = still_held(db, &key, &holder)? else {
                return Ok(());
            };
            mark(&mut lock);
            db.kv().set(&key, &encode(&lock))?;
            db.placements().restate(&target, None)
        });
        Ok(marked.await?)
    }

    /// Whether the run that holds `lock` did something, as far as the server
    /// has heard.
    pub async fn began(&self, unit: &str, lock: &Lock) -> bool {
        if lock.begun {
            return true;
        }
        // What a run of these does is marked as it is heard of.
        if super::states::placed(unit).is_some() {
            return false;
        }
        let target = on(unit);
        // The store keeps milliseconds.
        let since = lock.since - chrono::Duration::milliseconds(1);
        let run = self
            .store
            .read(move |db| db.runs().latest_for_host(&target));
        // What cannot be known may have happened.
        run.await
            .map_or(true, |run| run.is_some_and(|run| run.started_at >= since))
    }

    /// Ends the runs of `host` that it knows nothing of: it is back, and they
    /// are not among its `runs`. One that had begun to apply leaves its unit
    /// locked. Returns the units whose locks changed.
    pub async fn finish_lost(
        &self,
        host: &str,
        runs: &std::collections::BTreeSet<String>,
        at: DateTime<Utc>,
    ) -> Result<Vec<String>> {
        let locks = self.store.call(|db| db.kv().with_prefix(PREFIX)).await?;
        let mut ended = Vec::new();
        for (key, json) in locks {
            let lock: Lock = decode(&json)?;
            if lock.holder.host != host || runs.contains(&lock.holder.run) {
                continue;
            }
            let unit = key.trim_start_matches(PREFIX).to_owned();
            if self.lose(&unit, &lock.holder, at).await? {
                ended.push(unit);
            }
        }
        Ok(ended)
    }

    /// The plugin of `holder` no longer knows what became of its run. An apply
    /// that had begun leaves the unit locked. Returns whether the lock changed.
    pub async fn lose(&self, unit: &str, holder: &Holder, at: DateTime<Utc>) -> Result<bool> {
        let Some(lock) = self.locked(unit).await?.filter(|l| l.holder == *holder) else {
            return Ok(false);
        };
        if lock.finished || lock.unsure {
            return Ok(false);
        }
        let kept = lock.operation == "apply" && self.began(unit, &lock).await;
        let then = match kept {
            true => {
                self.is_unsure(unit, holder).await?;
                "it had begun, so the unit stays locked until somebody has looked"
            }
            false => {
                self.finish(unit, holder, at).await?;
                "it had not begun, so its lock went back"
            }
        };
        let entry = NewAudit {
            at,
            actor: holder.host.clone(),
            action: "stack.run.lost".into(),
            outcome: if kept { "failed" } else { "ok" }.into(),
            subject: Some(unit.to_owned()),
            message: format!(
                "{} does not know how its {} of {} ended: {then}",
                holder.host,
                lock.operation,
                shown(unit)
            ),
            detail: Some(serde_json::json!({ "lock": lock })),
            trace_id: None,
        };
        self.store.call(move |db| db.audit().add(&entry)).await?;
        Ok(true)
    }

    /// Takes a unit's lock away from whoever holds it, on an operator's
    /// word.
    pub async fn force_unlock(
        &self,
        unit: &str,
        actor: &str,
        reason: &str,
        at: DateTime<Utc>,
    ) -> Result<Option<Lock>> {
        let Some(lock) = self.locked(unit).await? else {
            return Ok(None);
        };
        let key = record(unit);
        let entry = NewAudit {
            at,
            actor: actor.to_owned(),
            action: UNLOCK.into(),
            outcome: "ok".into(),
            subject: Some(unit.to_owned()),
            message: format!(
                "{actor} unlocked {}, held by an {} on {}: {reason}",
                shown(unit),
                lock.operation,
                lock.holder.host
            ),
            detail: Some(serde_json::json!({ "lock": lock, "reason": reason })),
            trace_id: None,
        };
        let target = on(unit);
        self.store
            .call(move |db| {
                db.kv().delete(&key)?;
                db.placements().restate(&target, None)?;
                db.audit().add(&entry)
            })
            .await?;
        Ok(Some(lock))
    }

    /// Releases the locks of runs that are over and fully saved.
    pub(super) async fn release_finished(&self) -> Result<()> {
        let locks = self.store.call(|db| db.kv().with_prefix(PREFIX)).await?;
        for (key, json) in locks {
            let unit = key.trim_start_matches(PREFIX).to_owned();
            if decode::<Lock>(&json)?.finished && self.is_saved(&unit).await? {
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

    async fn lock(states: &States, unit: &str, holder: &Holder) -> Result<()> {
        states.lock(unit, holder, "apply", "r1", Utc::now()).await
    }

    #[tokio::test]
    async fn one_run_holds_a_unit_at_a_time() {
        let states = Fixture::new().await.states;
        let (mine, other) = (holder("pi-1", "1"), holder("pi-1", "2"));
        lock(&states, "dns", &mine).await.unwrap();
        // As when its Apply is sent again.
        lock(&states, "dns", &mine).await.unwrap();
        lock(&states, "grey", &other).await.unwrap();
        let refused = lock(&states, "dns", &other).await.unwrap_err().to_string();
        assert!(refused.contains("locked by an apply on pi-1"), "{refused}");
        assert!(states.held_by("dns", &other).await.is_err());

        // Only its holder ends it.
        states.finish("dns", &other, Utc::now()).await.unwrap();
        states.held_by("dns", &mine).await.unwrap();
        assert!(states.finish("dns", &mine, Utc::now()).await.unwrap());
        lock(&states, "dns", &other).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_lock_outlives_its_run_until_the_state_is_saved() {
        let f = Fixture::new().await;
        let (mine, next) = (holder("pi-1", "1"), holder("pi-2", "2"));
        lock(&f.states, "dns", &mine).await.unwrap();
        f.states.write("dns", 0, state("a")).await.unwrap();
        f.reach(false);
        f.states.write("dns", 1, state("b")).await.unwrap();
        assert!(!f.states.finish("dns", &mine, Utc::now()).await.unwrap());
        assert!(f.states.held_by("dns", &mine).await.is_err());
        f.states.settle().await;
        lock(&f.states, "dns", &next).await.unwrap_err();

        f.reach(true);
        f.states.settle().await;
        lock(&f.states, "dns", &next).await.unwrap();
    }

    /// A plugin that is back says what it still works on. What it had begun
    /// and lost is for somebody to look at.
    #[tokio::test]
    async fn the_runs_a_plugin_lost_give_their_locks_back_unless_they_had_begun() {
        let states = Fixture::new().await.states;
        for (unit, host, run) in [
            ("begun", "pi-1", "0"),
            ("lost", "pi-1", "1"),
            ("running", "pi-1", "2"),
            ("elsewhere", "pi-2", "3"),
        ] {
            lock(&states, unit, &holder(host, run)).await.unwrap();
        }
        states.begins("begun", &holder("pi-1", "0")).await.unwrap();
        let runs = ["2".to_owned()].into();
        let ended = states.finish_lost("pi-1", &runs, Utc::now()).await.unwrap();
        assert_eq!(ended, ["begun", "lost"]);
        for (unit, held) in [
            ("begun", true),
            ("lost", false),
            ("running", true),
            ("elsewhere", true),
        ] {
            let lock = states.locked(unit).await.unwrap();
            assert_eq!(lock.is_some(), held, "{unit}");
            assert_eq!(lock.is_some_and(|l| l.unsure), unit == "begun", "{unit}");
        }
    }

    #[tokio::test]
    async fn an_operator_takes_a_lock_away_on_the_record() {
        let states = Fixture::new().await.states;
        let gone = holder("pi-1", "1");
        lock(&states, "dns", &gone).await.unwrap();
        states
            .force_unlock("dns", "ben", "the disk died", Utc::now())
            .await
            .unwrap()
            .unwrap();
        let told = async |run: &Holder| {
            let refused = states.held_by("dns", run).await.unwrap_err();
            refused.to_string().contains("An operator unlocked")
        };
        assert!(told(&gone).await);
        assert!(
            !told(&holder("pi-1", "2")).await,
            "nobody took it from that"
        );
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
