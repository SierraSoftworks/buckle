//! The state of every unit whose driver keeps one, each version an object of
//! its own.
//!
//! What a state says is its driver's business. The server numbers the versions,
//! and a write names the one it replaces, so a copy that is out of date is
//! refused.
//!
//! A unit's records go by its [`key`]. An object is named
//! `KEY/GENERATION-NUMBER-DIGEST.tfstate`, so names sort by age and the newest
//! version is the last one. Archiving a unit's state ends a generation, and the
//! next state begins another.
//!
//! A version is written to the server's disk before it is acknowledged and
//! leaves the disk once the store has it. The server also remembers the newest
//! version it has seen, so an object that went missing blocks the unit rather
//! than have it plan from an older state, or from none. The store has the last
//! word the other way around: a server put back to an older database takes the
//! newer version it finds there.

use super::objects::{Disk, Objects};
use crate::config::{StacksConfig, StateStoreConfig};
use crate::store::Store;
use sha2::{Digest as _, Sha256};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// How often versions the store has not confirmed are sent again.
const RETRY: Duration = Duration::from_secs(30);

/// Prefix of the newest version seen of each unit's state, in the `kv` table.
pub(super) const KNOWN: &str = "stack.state/";

const SUFFIX: &str = ".tfstate";
const ARCHIVED: &str = "archived";

/// How much of a state's digest its object's name carries.
const SHORT_DIGEST: usize = 12;

/// What the server's records of `unit` on `target` go by. A Terraform stack has
/// its name alone: each is its own target, and its state follows it to another.
pub fn key(unit: &str, target: &str) -> String {
    match unit.strip_prefix("terraform/") {
        Some(stack) => stack.to_owned(),
        // No stack's name begins like this.
        None => format!("_units/{unit}/{target}"),
    }
}

/// What people call the unit whose records go by `key`.
pub(super) fn shown(key: &str) -> String {
    match placed(key) {
        Some((unit, target)) => format!("{unit} on {target}"),
        None => key.to_owned(),
    }
}

/// The unit's path and its target, for records that do not go by a stack.
pub(super) fn placed(key: &str) -> Option<(&str, &str)> {
    key.strip_prefix("_units/")?.rsplit_once('/')
}

/// Why a state could not be read or kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// The store does not answer; trying again may work.
    Unavailable,
    /// Something an operator has to look at.
    Blocked,
    /// The server's own database or disk.
    Internal,
}

#[derive(Debug)]
pub struct StateError {
    pub fault: Fault,
    pub error: buckle_core::Error,
}

impl StateError {
    pub(crate) fn blocked(message: impl Into<String>, advice: &'static [&'static str]) -> Self {
        Self {
            fault: Fault::Blocked,
            error: buckle_core::error::user(message.into(), advice),
        }
    }

    fn unavailable(error: buckle_core::Error) -> Self {
        Self {
            fault: Fault::Unavailable,
            error,
        }
    }
}

impl From<buckle_core::Error> for StateError {
    fn from(error: buckle_core::Error) -> Self {
        Self {
            fault: Fault::Internal,
            error,
        }
    }
}

impl std::fmt::Display for StateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

type Result<T> = std::result::Result<T, StateError>;

/// One version of a unit's state.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Version {
    pub generation: u32,
    /// Counted by the server, across generations.
    pub serial: u64,
    /// SHA-256 of the object, in hex; of one the server has only seen listed,
    /// what its name has of it.
    pub digest: String,
    /// SHA-256 of what the driver wrote, where the server has encrypted it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
}

impl Version {
    pub(super) fn object(&self, key: &str) -> String {
        format!(
            "{key}/{:04}-{:010}-{}{SUFFIX}",
            self.generation,
            self.serial,
            &self.digest[..SHORT_DIGEST]
        )
    }
}

/// What the server knows of a unit's state without asking the store.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Known {
    /// The generation the unit is in; 0 before its first state.
    pub(super) generation: u32,
    /// Its newest version; `None` when it has none yet or was archived.
    pub(super) latest: Option<Version>,
    /// The number of the last version there was.
    #[serde(default)]
    pub(super) last: u64,
}

impl Known {
    /// The number of the newest version, 0 for none.
    fn newest(&self) -> u64 {
        self.latest.as_ref().map_or(0, |v| v.serial)
    }

    /// Its newest version is now `version`.
    fn at(version: Version) -> Self {
        Self {
            generation: version.generation,
            last: version.serial,
            latest: Some(version),
        }
    }
}

/// What an object's name says, ordered by age.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Name {
    generation: u32,
    archived: bool,
    serial: u64,
    digest: String,
}

impl Name {
    fn parse(key: &str, stack: &str) -> Option<Self> {
        let name = key.strip_prefix(stack)?.strip_prefix('/')?;
        let (generation, rest) = name.split_once('-')?;
        let generation = generation.parse().ok()?;
        if rest == ARCHIVED {
            return Some(Self {
                generation,
                archived: true,
                serial: 0,
                digest: String::new(),
            });
        }
        let (serial, digest) = rest.strip_suffix(SUFFIX)?.split_once('-')?;
        Some(Self {
            generation,
            archived: false,
            serial: serial.parse().ok()?,
            digest: digest.to_owned(),
        })
    }

    fn of(known: &Known) -> Option<Self> {
        (known.generation > 0).then(|| match &known.latest {
            Some(v) => Self {
                generation: v.generation,
                archived: false,
                serial: v.serial,
                digest: v.digest[..SHORT_DIGEST].to_owned(),
            },
            None => Self {
                generation: known.generation,
                archived: true,
                serial: 0,
                digest: String::new(),
            },
        })
    }
}

/// What a driver wrote, ready for the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sealed {
    pub object: Vec<u8>,
    /// SHA-256 of what the driver wrote, unless that is the object.
    pub content: Option<String>,
}

impl Sealed {
    /// For what its driver has encrypted.
    pub fn by_driver(object: Vec<u8>) -> Self {
        Self {
            object,
            content: None,
        }
    }
}

pub(super) fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// The states of every unit that has one.
#[derive(Clone)]
pub struct States {
    pub(super) store: Store,
    objects: Arc<dyn Objects>,
    /// Versions the store has not confirmed yet.
    spool: Disk,
    /// One writer per unit at a time.
    guards: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

impl std::fmt::Debug for States {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("States")
            .field(&self.objects.describe())
            .finish()
    }
}

impl States {
    pub fn new(store: Store, objects: Arc<dyn Objects>, spool: Disk) -> Self {
        Self {
            store,
            objects,
            spool,
            guards: Default::default(),
        }
    }

    /// The states server.yaml says where to keep; `None` when it does not.
    pub fn from_config(
        config: &StacksConfig,
        store: Store,
        data_dir: &Path,
    ) -> buckle_core::Result<Option<Self>> {
        let dir = data_dir.join("stacks");
        let objects: Arc<dyn Objects> = match &config.state {
            None => return Ok(None),
            Some(StateStoreConfig::Disk {}) => Arc::new(Disk::new(dir.join("state"))),
            Some(StateStoreConfig::S3(s3)) => Arc::new(super::S3::new(s3, StacksConfig::STATE)?),
        };
        Ok(Some(Self::new(
            store,
            objects,
            Disk::new(dir.join("unsaved")),
        )))
    }

    /// Where the states are, for operators.
    pub fn describe(&self) -> String {
        self.objects.describe()
    }

    async fn guard(&self, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let guard = self
            .guards
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.to_owned())
            .or_default()
            .clone();
        guard.lock_owned().await
    }

    /// The unit's newest version as the store has it, `None` when it has none.
    pub async fn read(&self, key: &str) -> Result<Option<(Version, Vec<u8>)>> {
        let _guard = self.guard(key).await;
        self.latest(key).await
    }

    /// The number of the newest version, 0 for none, even where the store has
    /// lost it.
    pub async fn newest(&self, key: &str) -> Result<u64> {
        let _guard = self.guard(key).await;
        Ok(self.known_or_listed(key).await?.newest())
    }

    /// The newest object in the store, by its name.
    async fn listed(&self, key: &str) -> Result<Option<(Name, String)>> {
        let objects = self
            .objects
            .list(&format!("{key}/"))
            .await
            .map_err(StateError::unavailable)?;
        Ok(objects
            .into_iter()
            .filter_map(|o| Some((Name::parse(&o.key, key)?, o.key)))
            .max())
    }

    /// What the server knows of the unit; what the store's names say when that
    /// is nothing.
    async fn known_or_listed(&self, key: &str) -> Result<Known> {
        if let Some(known) = self.known(key).await? {
            return Ok(known);
        }
        self.send(key).await?;
        let listed = self.listed(key).await?;
        Ok(match listed {
            None => Known::default(),
            Some((name, _)) if name.archived => Known {
                generation: name.generation,
                ..Default::default()
            },
            Some((name, _)) => Known::at(Version {
                generation: name.generation,
                serial: name.serial,
                digest: name.digest,
                content: None,
            }),
        })
    }

    async fn latest(&self, key: &str) -> Result<Option<(Version, Vec<u8>)>> {
        self.send(key).await?;
        let known = self.known(key).await?.unwrap_or_default();
        let stored = self.listed(key).await?;
        let remembered = Name::of(&known);
        if stored.as_ref().map(|(name, _)| name) < remembered.as_ref() {
            return Err(self.missing(key, &known));
        }
        let Some((name, object)) = stored else {
            return Ok(None);
        };
        if name.archived {
            if known.generation != name.generation || known.latest.is_some() {
                let archived = Known {
                    generation: name.generation,
                    latest: None,
                    last: known.last.max(known.newest()),
                };
                self.remember(key, archived).await?;
            }
            return Ok(None);
        }
        let bytes = self
            .objects
            .get(&object)
            .await
            .map_err(StateError::unavailable)?
            .ok_or_else(|| self.missing(key, &known))?;
        let digest = sha256(&bytes);
        if !digest.starts_with(&name.digest) {
            return Err(StateError::blocked(
                format!(
                    "The state of {} is damaged: {object} in {} is not what was written there.",
                    shown(key),
                    self.objects.describe()
                ),
                &[
                    "Restore the object, or replace the state (a stack's with `buckle stack state push --replace`).",
                ],
            ));
        }
        if let Some(latest) = &known.latest
            && latest.digest == digest
            && latest.serial == name.serial
        {
            return Ok(Some((latest.clone(), bytes)));
        }
        let version = Version {
            generation: name.generation,
            serial: name.serial,
            digest,
            content: None,
        };
        tracing::info!(buckle.unit = %shown(key), version = version.serial, "took the newer state found in the store");
        self.remember(key, Known::at(version.clone())).await?;
        Ok(Some((version, bytes)))
    }

    fn missing(&self, key: &str, known: &Known) -> StateError {
        let unit = shown(key);
        let what = known.latest.as_ref().map_or_else(
            || format!("the record that the state of {unit} was archived"),
            |v| format!("the newest state of {unit} (version {})", v.serial),
        );
        StateError::blocked(
            format!("{} no longer has {what}.", self.objects.describe()),
            &[
                "Restore the object, or replace the state (a stack's with `buckle stack state push --replace`). Until then the unit is not planned, because everything would be created again.",
            ],
        )
    }

    /// Keeps `state` as the unit's newest version, in place of version
    /// `replaces` (0: of none). It survives a crash once this returns, and is on
    /// its way to the store.
    pub async fn write(&self, key: &str, replaces: u64, state: Sealed) -> Result<Version> {
        let _guard = self.guard(key).await;
        let known = self.known_or_listed(key).await?;
        let digest = sha256(&state.object);
        if let Some(latest) = &known.latest
            && match (&state.content, &latest.content) {
                (Some(new), Some(kept)) => new == kept,
                (None, None) => digest == latest.digest,
                _ => false,
            }
        {
            // It was sent again, by a run that did not hear of it.
            return Ok(latest.clone());
        }
        if replaces != known.newest() {
            let newest = match known.newest() {
                0 => "it has none".to_owned(),
                n => format!("its newest is version {n}"),
            };
            return Err(StateError::blocked(
                format!(
                    "The state offered for {} would replace version {replaces}, and {newest}.",
                    shown(key)
                ),
                &["Nothing was kept. Plan the unit again."],
            ));
        }
        let last = match known.last.max(known.newest()) {
            // An archive from before versions were counted across them.
            0 if known.generation > 0 => self.highest(key).await?,
            last => last,
        };
        let version = Version {
            generation: match &known.latest {
                Some(latest) => latest.generation,
                None => known.generation + 1,
            },
            serial: last + 1,
            digest,
            content: state.content,
        };
        self.spool.put(&version.object(key), state.object).await?;
        self.remember(key, Known::at(version.clone())).await?;
        if let Err(e) = self.send(key).await {
            tracing::warn!(buckle.unit = %shown(key), error = %e, "a unit's state is on the server's disk only; trying again");
        }
        Ok(version)
    }

    /// The highest number that any version in the store has.
    async fn highest(&self, key: &str) -> Result<u64> {
        let objects = self
            .objects
            .list(&format!("{key}/"))
            .await
            .map_err(StateError::unavailable)?;
        let numbers = objects
            .iter()
            .filter_map(|o| Some(Name::parse(&o.key, key)?.serial));
        Ok(numbers.max().unwrap_or_default())
    }

    /// Archives the unit's state: it has none from here on, and what it had
    /// stays in the store.
    pub async fn archive(&self, key: &str) -> Result<()> {
        let _guard = self.guard(key).await;
        let Some((version, _)) = self.latest(key).await? else {
            return Ok(());
        };
        let generation = version.generation;
        self.objects
            .put(&format!("{key}/{generation:04}-{ARCHIVED}"), Vec::new())
            .await
            .map_err(StateError::unavailable)?;
        let archived = Known {
            generation,
            latest: None,
            last: version.serial,
        };
        self.remember(key, archived).await?;
        self.forget(key).await
    }

    /// Archives the state of each unit on `target`, which is being removed, so
    /// that another of its name does not start from them. None may be locked.
    pub async fn archive_target(&self, target: &str) -> Result<()> {
        let id = target.to_owned();
        let keys = self.store.read(move |db| super::on_target(db, &id)).await?;
        for key in &keys {
            if let Some(lock) = self.locked(key).await? {
                return Err(StateError::blocked(
                    format!("{} is locked by {}.", shown(key), lock.holder.host),
                    &["Wait for its run to end, or unlock the unit on its page."],
                ));
            }
        }
        for key in &keys {
            self.archive(key).await?;
        }
        Ok(())
    }

    /// Sends what the store has not confirmed yet; an error means some of it
    /// is still on the server's disk only.
    pub async fn flush(&self, key: &str) -> Result<()> {
        let _guard = self.guard(key).await;
        self.send(key).await
    }

    async fn send(&self, key: &str) -> Result<()> {
        for object in self.spool.list(&format!("{key}/")).await? {
            let Some(bytes) = self.spool.get(&object.key).await? else {
                continue;
            };
            self.objects
                .put(&object.key, bytes)
                .await
                .map_err(StateError::unavailable)?;
            self.spool.remove(&object.key).await?;
        }
        Ok(())
    }

    pub(super) async fn known(&self, key: &str) -> Result<Option<Known>> {
        let record = format!("{KNOWN}{key}");
        let json = self.store.call(move |db| db.kv().get(&record)).await?;
        json.map(|json| super::locks::decode(&json)).transpose()
    }

    async fn remember(&self, key: &str, known: Known) -> Result<()> {
        let record = format!("{KNOWN}{key}");
        let json = serde_json::to_string(&known).expect("a state's record serialises");
        Ok(self
            .store
            .call(move |db| db.kv().set(&record, &json))
            .await?)
    }

    /// Sends what is unconfirmed until `cancel`, and frees the units whose
    /// run only waited for that.
    pub async fn run(self, cancel: CancellationToken) {
        loop {
            self.settle().await;
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(RETRY) => {}
            }
        }
    }

    /// One round of [`States::run`].
    pub async fn settle(&self) {
        let unsaved = match self.spool.list("").await {
            Ok(objects) => objects,
            Err(e) => {
                tracing::error!(error = %e, "unsaved states could not be listed");
                return;
            }
        };
        let mut units: Vec<&str> = unsaved
            .iter()
            .filter_map(|o| Some(o.key.rsplit_once('/')?.0))
            .collect();
        units.dedup();
        for key in units {
            match self.flush(key).await {
                Ok(()) => {
                    tracing::info!(buckle.unit = %shown(key), "a unit's state reached the store")
                }
                Err(e) => {
                    tracing::warn!(buckle.unit = %shown(key), error = %e, "a unit's state is still on the server's disk only")
                }
            }
        }
        if let Err(e) = self.release_finished().await {
            tracing::error!(error = %e, "the locks of finished runs could not be released");
        }
    }

    /// Whether the store has everything that was saved for the unit.
    pub(super) async fn is_saved(&self, key: &str) -> Result<bool> {
        Ok(self.spool.list(&format!("{key}/")).await?.is_empty())
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::stacks::Object;
    use async_trait::async_trait;
    use pretty_assertions::assert_eq;
    use rstest::rstest;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A store that can be out of reach.
    pub struct Flaky {
        pub inner: Disk,
        pub down: AtomicBool,
    }

    impl Flaky {
        fn check(&self) -> buckle_core::Result<()> {
            match self.down.load(Ordering::Relaxed) {
                true => Err(buckle_core::error::system("The bucket is away.", &[])),
                false => Ok(()),
            }
        }
    }

    #[async_trait]
    impl Objects for Flaky {
        async fn list(&self, prefix: &str) -> buckle_core::Result<Vec<Object>> {
            self.check()?;
            self.inner.list(prefix).await
        }
        async fn get(&self, key: &str) -> buckle_core::Result<Option<Vec<u8>>> {
            self.check()?;
            self.inner.get(key).await
        }
        async fn put(&self, key: &str, bytes: Vec<u8>) -> buckle_core::Result<()> {
            self.check()?;
            self.inner.put(key, bytes).await
        }
        fn describe(&self) -> String {
            "the bucket".into()
        }
    }

    pub struct Fixture {
        pub dir: tempfile::TempDir,
        pub bucket: Arc<Flaky>,
        pub states: States,
    }

    impl Fixture {
        pub async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let bucket = Arc::new(Flaky {
                inner: Disk::new(dir.path().join("bucket")),
                down: AtomicBool::new(false),
            });
            let states = Self::server(&dir, &bucket).await;
            Self {
                dir,
                bucket,
                states,
            }
        }

        /// A server with an empty database on the same disk and bucket.
        pub async fn server(dir: &tempfile::TempDir, bucket: &Arc<Flaky>) -> States {
            States::new(
                Store::in_memory().await.unwrap(),
                bucket.clone(),
                Disk::new(dir.path().join("unsaved")),
            )
        }

        pub fn reach(&self, up: bool) {
            self.bucket.down.store(!up, Ordering::Relaxed);
        }

        async fn serial(&self) -> Option<u64> {
            self.states
                .read("dns")
                .await
                .unwrap()
                .map(|(version, _)| version.serial)
        }
    }

    /// What a driver writes.
    pub fn state(data: &str) -> Sealed {
        Sealed::by_driver(data.into())
    }

    #[tokio::test]
    async fn the_newest_state_is_read_back_and_older_ones_stay() {
        let f = Fixture::new().await;
        assert_eq!(f.serial().await, None);
        for (replaces, data) in ["a", "b"].into_iter().enumerate() {
            let replaces = replaces as u64;
            let version = f.states.write("dns", replaces, state(data)).await.unwrap();
            assert_eq!(version.serial, replaces + 1);
        }
        let (version, object) = f.states.read("dns").await.unwrap().unwrap();
        assert_eq!((version.serial, object), (2, b"b".to_vec()));
        assert_eq!(f.bucket.inner.list("dns/").await.unwrap().len(), 2);
        assert_eq!(f.states.read("dn").await.unwrap(), None);
    }

    #[rstest]
    #[case::an_outdated_copy(1, "c", None)]
    #[case::one_of_the_future(3, "c", None)]
    #[case::the_newest(2, "c", Some(3))]
    #[case::the_same_again(1, "b", Some(2))]
    #[tokio::test]
    async fn a_write_names_the_version_it_replaces(
        #[case] replaces: u64,
        #[case] data: &str,
        #[case] becomes: Option<u64>,
    ) {
        let f = Fixture::new().await;
        for (replaces, data) in [(0, "a"), (1, "b")] {
            f.states.write("dns", replaces, state(data)).await.unwrap();
        }
        let written = f.states.write("dns", replaces, state(data)).await;
        match becomes {
            Some(serial) => assert_eq!(written.unwrap().serial, serial),
            None => assert_eq!(written.unwrap_err().fault, Fault::Blocked),
        }
        assert_eq!(f.serial().await, Some(becomes.unwrap_or(2)));
    }

    /// What the server encrypts is another object each time.
    #[tokio::test]
    async fn a_state_the_server_encrypts_is_known_by_what_is_in_it() {
        let f = Fixture::new().await;
        let sealed = |object: &str| Sealed {
            object: object.into(),
            content: Some(sha256(b"the same")),
        };
        f.states.write("dns", 0, sealed("x")).await.unwrap();
        let again = f.states.write("dns", 0, sealed("y")).await.unwrap();
        assert_eq!(again.serial, 1);
    }

    #[tokio::test]
    async fn versions_are_counted_on_after_an_archive() {
        let f = Fixture::new().await;
        f.states.write("dns", 0, state("a")).await.unwrap();
        f.states.archive("dns").await.unwrap();
        assert_eq!(f.serial().await, None);
        assert_eq!(f.states.newest("dns").await.unwrap(), 0);
        f.states.write("dns", 0, state("b")).await.unwrap();
        // Nothing was lost on the way, whoever looks.
        assert_eq!(f.bucket.inner.list("dns/").await.unwrap().len(), 3);
        for states in [&f.states, &Fixture::server(&f.dir, &f.bucket).await] {
            let (version, object) = states.read("dns").await.unwrap().unwrap();
            assert_eq!((version.serial, object), (2, b"b".to_vec()));
        }
    }

    #[tokio::test]
    async fn a_state_outlives_an_unreachable_store_and_a_restart() {
        let f = Fixture::new().await;
        f.states.write("dns", 0, state("a")).await.unwrap();
        f.reach(false);
        f.states.write("dns", 1, state("b")).await.unwrap();
        f.states.write("dns", 2, state("c")).await.unwrap();
        let e = f.states.read("dns").await.unwrap_err();
        assert_eq!(e.fault, Fault::Unavailable);

        let restarted = Fixture::server(&f.dir, &f.bucket).await;
        restarted.settle().await;
        assert!(!restarted.is_saved("dns").await.unwrap());
        f.reach(true);
        restarted.settle().await;
        assert!(restarted.is_saved("dns").await.unwrap());
        assert_eq!(f.serial().await, Some(3));
        assert_eq!(f.bucket.inner.list("dns/").await.unwrap().len(), 3);
    }

    /// Planning from an older state, or from none, would create again what
    /// exists already.
    #[rstest]
    #[case::the_newest(&["b"])]
    #[case::all_of_it(&["a", "b"])]
    #[tokio::test]
    async fn a_missing_state_blocks_the_unit(#[case] lost: &[&str]) {
        let f = Fixture::new().await;
        for (replaces, data) in [(0, "a"), (1, "b")] {
            let version = f.states.write("dns", replaces, state(data)).await.unwrap();
            if lost.contains(&data) {
                f.bucket.inner.remove(&version.object("dns")).await.unwrap();
            }
        }
        let e = f.states.read("dns").await.unwrap_err();
        assert_eq!(e.fault, Fault::Blocked);
        assert!(e.to_string().contains("no longer has"), "{e}");
        // It can still be replaced, as the number of the lost one is known.
        let newest = f.states.newest("dns").await.unwrap();
        f.states.write("dns", newest, state("c")).await.unwrap();
        assert_eq!(f.serial().await, Some(3));
    }

    #[tokio::test]
    async fn a_damaged_state_blocks_the_unit() {
        let f = Fixture::new().await;
        let version = f.states.write("dns", 0, state("a")).await.unwrap();
        let object = version.object("dns");
        f.bucket
            .inner
            .put(&object, b"changed".to_vec())
            .await
            .unwrap();
        let e = f.states.read("dns").await.unwrap_err();
        assert!(e.to_string().contains("damaged"), "{e}");
    }

    /// 2.x named a version by the number that OpenTofu gave it.
    #[tokio::test]
    async fn a_state_from_before_3_0_is_replaced_by_the_next_number() {
        let f = Fixture::new().await;
        let before = Version {
            generation: 2,
            serial: 40,
            digest: sha256(b"a"),
            content: None,
        };
        let object = before.object("dns");
        f.bucket.inner.put(&object, b"a".to_vec()).await.unwrap();
        assert_eq!(f.serial().await, Some(40));
        let next = f.states.write("dns", 40, state("b")).await.unwrap();
        assert_eq!((next.generation, next.serial), (2, 41));
        assert_eq!(f.serial().await, Some(41));
    }

    /// Of a unit whose driver is not Terraform, the target counts as well.
    #[tokio::test]
    async fn units_do_not_share_their_states() {
        let f = Fixture::new().await;
        let keys = [
            key("terraform/dns", "home"),
            key("unifi/dns", "home"),
            key("unifi/dns", "office"),
        ];
        for (i, key) in keys.iter().enumerate() {
            let data = i.to_string();
            f.states.write(key, 0, state(&data)).await.unwrap();
        }
        for (i, key) in keys.iter().enumerate() {
            let (_, object) = f.states.read(key).await.unwrap().unwrap();
            assert_eq!(object, i.to_string().into_bytes());
        }
    }
}
