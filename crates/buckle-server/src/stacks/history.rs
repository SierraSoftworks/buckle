//! What the server remembers of each stack's runs, so that it can say how a
//! stack stands without asking the store or being able to read a state: which
//! states its runs left, and the addresses of what is in the newest.

use super::states::{States, Version};
use super::{Lock, StateError};
use crate::store::Db;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Prefix of each stack's history in the `kv` table.
const PREFIX: &str = "stack.history/";
/// How many runs are remembered. The store keeps every state.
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
    /// What the stack manages; `None` until a run has said so.
    pub resources: Option<Vec<String>>,
}

/// A stack as the server's own records have it.
#[derive(Debug, Clone, Default)]
pub struct Recorded {
    pub lock: Option<Lock>,
    pub latest: Option<Version>,
    pub history: History,
}

/// Every stack the server has a record of, by name. A record that cannot be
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
                    tracing::warn!(key, %error, "a record of a stack cannot be read");
                    None
                }
            }
        })
        .collect())
}

impl States {
    /// Notes how the run that holds `lock` leaves the stack, before it lets
    /// go: `resources` is what the stack manages now, if the run could tell.
    pub async fn note(
        &self,
        stack: &str,
        lock: &Lock,
        revision: &str,
        resources: Option<Vec<String>>,
        at: DateTime<Utc>,
    ) -> Result<(), StateError> {
        let Some(latest) = self.known(stack).await?.and_then(|k| k.latest) else {
            return Ok(());
        };
        let saved = Saved {
            generation: latest.generation,
            serial: latest.serial,
            at,
            operation: lock.operation.clone(),
            host: lock.holder.host.clone(),
            revision: revision.to_owned(),
            resources: resources.as_ref().map(|r| r.len() as u32),
        };
        let key = format!("{PREFIX}{stack}");
        self.store
            .call(move |db| {
                let mut history: History = db
                    .kv()
                    .get(&key)?
                    .and_then(|json| serde_json::from_str(&json).ok())
                    .unwrap_or_default();
                let known = history.runs.first();
                if known
                    .is_none_or(|r| (r.generation, r.serial) != (saved.generation, saved.serial))
                {
                    history.runs.insert(0, saved);
                    history.runs.truncate(KEPT);
                }
                if resources.is_some() {
                    history.resources = resources;
                }
                let json = serde_json::to_string(&history).expect("a history serialises");
                db.kv().set(&key, &json)
            })
            .await?;
        Ok(())
    }

    /// Forgets a stack whose state is archived.
    pub(super) async fn forget(&self, stack: &str) -> Result<(), StateError> {
        let key = format!("{PREFIX}{stack}");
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
        let holder = Holder {
            host: "pi".into(),
            run: "r".into(),
        };
        let at = Utc::now();
        states.lock("dns", &holder, "apply", at).await.unwrap();
        let lock = states.locked("dns").await.unwrap().unwrap();
        let recorded = async || {
            let all = states.store.call(recorded).await.unwrap();
            all.get("dns").cloned().unwrap_or_default()
        };

        // Nothing was saved, so there is nothing to remember.
        states.note("dns", &lock, "r1", None, at).await.unwrap();
        assert_eq!(recorded().await.history, History::default());

        states
            .write("dns", state(1, "a", "x"), false)
            .await
            .unwrap();
        let made = Some(vec!["a.b".to_owned()]);
        states
            .note("dns", &lock, "r1", made.clone(), at)
            .await
            .unwrap();
        // A run that changed nothing, and one that could not list them.
        states.note("dns", &lock, "r2", None, at).await.unwrap();
        states
            .write("dns", state(2, "a", "y"), false)
            .await
            .unwrap();
        states.note("dns", &lock, "r3", None, at).await.unwrap();

        let known = recorded().await;
        assert_eq!(known.lock, Some(lock));
        assert_eq!(known.latest.unwrap().serial, 2);
        let runs: Vec<_> = known
            .history
            .runs
            .iter()
            .map(|r| (r.serial, r.revision.as_str(), r.resources))
            .collect();
        assert_eq!(runs, [(2, "r3", None), (1, "r1", Some(1))]);
        assert_eq!(known.history.resources, made);

        states.archive("dns").await.unwrap();
        let known = recorded().await;
        assert_eq!((known.latest, known.history), (None, History::default()));
    }
}
