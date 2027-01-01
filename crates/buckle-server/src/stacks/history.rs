//! What the server remembers of the runs of each unit with a state, so that it
//! can say how the unit stands without asking the store or looking into a state:
//! which versions its runs left, and what the unit manages now.

use super::states::{States, Version};
use super::{Lock, StateError};
use crate::store::Db;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Prefix of each unit's history in the `kv` table.
const PREFIX: &str = "stack.history/";
/// How many runs are remembered. The store keeps every version.
const KEPT: usize = 50;

/// The state a run left behind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    pub generation: u32,
    pub serial: u64,
    pub at: DateTime<Utc>,
    pub operation: String,
    pub host: String,
    pub revision: String,
    pub resources: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct History {
    /// Newest first.
    pub runs: Vec<Saved>,
    /// What the unit manages; `None` until a run has said so.
    pub resources: Option<Vec<String>>,
}

/// A unit as the server's own records have it.
#[derive(Debug, Clone, Default)]
pub struct Recorded {
    pub lock: Option<Lock>,
    pub latest: Option<Version>,
    pub history: History,
}

/// Every unit the server has a record of, by its [`key`](super::key). A record that cannot be
/// read counts as none.
pub fn recorded(db: &Db<'_>) -> buckle_core::Result<BTreeMap<String, Recorded>> {
    let mut out: BTreeMap<String, Recorded> = BTreeMap::new();
    for (stack, lock) in read(db, super::locks::PREFIX)? {
        out.entry(stack).or_default().lock = Some(lock);
    }
    for (stack, known) in read::<super::states::Known>(db, super::states::KNOWN)? {
        out.entry(stack).or_default().latest = known.latest;
    }
    for (stack, history) in read(db, PREFIX)? {
        out.entry(stack).or_default().history = history;
    }
    Ok(out)
}

fn read<T: serde::de::DeserializeOwned>(
    db: &Db<'_>,
    prefix: &str,
) -> buckle_core::Result<Vec<(String, T)>> {
    let found = db.kv().with_prefix(prefix)?;
    Ok(found
        .into_iter()
        .filter_map(|(key, json)| {
            let stack = key.strip_prefix(prefix)?.to_owned();
            match serde_json::from_str(&json) {
                Ok(value) => Some((stack, value)),
                Err(error) => {
                    tracing::warn!(key, %error, "a record of a unit cannot be read");
                    None
                }
            }
        })
        .collect())
}

fn kept(db: &Db<'_>, key: &str) -> buckle_core::Result<History> {
    let json = db.kv().get(key)?;
    Ok(json
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default())
}

fn keep(db: &Db<'_>, key: &str, history: &History) -> buckle_core::Result<()> {
    let json = serde_json::to_string(history).expect("a history serialises");
    db.kv().set(key, &json)
}

impl States {
    /// What the unit manages now, as the run that holds `lock` says.
    pub async fn manages(
        &self,
        unit: &str,
        lock: Lock,
        resources: Vec<String>,
    ) -> Result<(), StateError> {
        let (history, held) = (format!("{PREFIX}{unit}"), super::locks::record(unit));
        self.store
            .call(move |db| {
                let Some(mut lock) = super::locks::still_held(db, &held, &lock.holder)? else {
                    return Ok(());
                };
                lock.resources = Some(resources.len() as u32);
                let mut kept = kept(db, &history)?;
                kept.resources = Some(resources);
                keep(db, &history, &kept)?;
                db.kv().set(&held, &super::locks::encode(&lock))
            })
            .await?;
        Ok(())
    }

    /// Notes how the run that holds `lock` leaves the unit, before it lets go.
    pub(super) async fn note(
        &self,
        unit: &str,
        lock: &Lock,
        at: DateTime<Utc>,
    ) -> Result<(), StateError> {
        let Some(latest) = self.known(unit).await?.and_then(|k| k.latest) else {
            return Ok(());
        };
        let saved = Saved {
            generation: latest.generation,
            serial: latest.serial,
            at,
            operation: lock.operation.clone(),
            host: lock.holder.host.clone(),
            revision: lock.revision.clone(),
            resources: lock.resources,
        };
        let key = format!("{PREFIX}{unit}");
        self.store
            .call(move |db| {
                let mut history = kept(db, &key)?;
                let same = |r: &Saved| (r.generation, r.serial) == (saved.generation, saved.serial);
                if history.runs.first().is_some_and(same) {
                    return Ok(());
                }
                history.runs.insert(0, saved);
                history.runs.truncate(KEPT);
                keep(db, &key, &history)
            })
            .await?;
        Ok(())
    }

    /// Forgets a unit whose state is archived.
    pub(super) async fn forget(&self, unit: &str) -> Result<(), StateError> {
        let key = format!("{PREFIX}{unit}");
        Ok(self.store.call(move |db| db.kv().delete(&key)).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stacks::Holder;
    use crate::stacks::states::tests::{Fixture, state};
    use pretty_assertions::assert_eq;

    #[tokio::test]
    async fn the_runs_that_changed_a_state_are_remembered_until_it_is_archived() {
        let f = Fixture::new().await;
        let states = &f.states;
        let at = Utc::now();
        let recorded = async || {
            let all = states.store.call(recorded).await.unwrap();
            all.get("dns").cloned().unwrap_or_default()
        };
        let begin = async |revision: &str| {
            let holder = Holder {
                host: "pi".into(),
                run: revision.into(),
            };
            let locked = states.lock("dns", &holder, "apply", revision, at).await;
            locked.unwrap();
            holder
        };

        // Nothing was saved, so there is nothing to remember.
        let run = begin("r0").await;
        states.finish("dns", &run, at).await.unwrap();
        assert_eq!(recorded().await.history, History::default());

        let run = begin("r1").await;
        states.write("dns", 0, state("x")).await.unwrap();
        let lock = states.locked("dns").await.unwrap().unwrap();
        let made = vec!["a.b".to_owned()];
        states.manages("dns", lock, made.clone()).await.unwrap();
        states.finish("dns", &run, at).await.unwrap();
        // A run that changed nothing, and one that could not list them.
        let run = begin("r2").await;
        states.finish("dns", &run, at).await.unwrap();
        let run = begin("r3").await;
        states.write("dns", 1, state("y")).await.unwrap();
        states.finish("dns", &run, at).await.unwrap();

        let known = recorded().await;
        assert_eq!(known.lock, None);
        assert_eq!(known.latest.unwrap().serial, 2);
        let runs: Vec<_> = known
            .history
            .runs
            .iter()
            .map(|r| (r.serial, r.revision.as_str(), r.resources))
            .collect();
        assert_eq!(runs, [(2, "r3", None), (1, "r1", Some(1))]);
        assert_eq!(known.history.resources, Some(made));

        states.archive("dns").await.unwrap();
        let known = recorded().await;
        assert_eq!((known.latest, known.history), (None, History::default()));
    }
}
