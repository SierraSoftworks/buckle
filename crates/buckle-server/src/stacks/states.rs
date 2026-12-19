//! Every stack's state, each saved one kept as an object of its own.
//!
//! An object is named `STACK/GENERATION-SERIAL-DIGEST.tfstate`, so names sort
//! by age and the newest state is the last one. A generation is one line of
//! states whose serials grow; a stack that is archived, or whose state is
//! replaced by hand, begins the next one.
//!
//! A saved state is written to the server's disk before it is acknowledged
//! and leaves the disk once the store has it. The server also remembers the
//! newest state it has seen, so an object that went missing blocks the stack
//! rather than have it plan from an older state, or from none. The store has
//! the last word the other way around: a server put back to an older
//! database takes the newer state it finds there.

use super::objects::{Disk, Objects};
use crate::config::{StacksConfig, StateStoreConfig};
use crate::store::Store;
use sha2::{Digest as _, Sha256};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// How often states the store has not confirmed are sent again.
const RETRY: Duration = Duration::from_secs(30);

/// Prefix of the newest state seen of each stack, in the `kv` table.
pub(super) const KNOWN: &str = "stack.state/";

const SUFFIX: &str = ".tfstate";
const ARCHIVED: &str = "archived";

/// How much of a state's digest its object's name carries.
const SHORT_DIGEST: usize = 12;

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

/// One saved state.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Version {
    pub generation: u32,
    /// OpenTofu counts each change of the state.
    pub serial: u64,
    /// OpenTofu's name for the line of states this one belongs to.
    pub lineage: String,
    /// SHA-256 of the object, in hex.
    pub digest: String,
}

impl Version {
    fn key(&self, stack: &str) -> String {
        format!(
            "{stack}/{:04}-{:010}-{}{SUFFIX}",
            self.generation,
            self.serial,
            &self.digest[..SHORT_DIGEST]
        )
    }
}

/// What the server knows of a stack's state without asking the store.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Known {
    /// The generation the stack is in; 0 before its first state.
    pub(super) generation: u32,
    /// Its newest state; `None` when it has none yet or was archived.
    pub(super) latest: Option<Version>,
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

/// The readable part of an encrypted state.
struct Header {
    serial: u64,
    lineage: String,
    digest: String,
}

impl Header {
    fn read(bytes: &[u8]) -> Result<Self> {
        #[derive(serde::Deserialize)]
        struct Raw {
            serial: u64,
            lineage: String,
            encrypted_data: Option<serde::de::IgnoredAny>,
        }
        let raw: Raw = serde_json::from_slice(bytes).map_err(|_| {
            StateError::blocked(
                "That is not a Terraform state.",
                &["Nothing was kept. Check the file that was given."],
            )
        })?;
        if raw.encrypted_data.is_none() {
            return Err(StateError::blocked(
                "The state is not encrypted, and Buckle keeps encrypted state only.",
                &[
                    "Import it with `buckle stack state push` on the stack's runner, which encrypts it.",
                ],
            ));
        }
        Ok(Self {
            serial: raw.serial,
            lineage: raw.lineage,
            digest: hex::encode(Sha256::digest(bytes)),
        })
    }
}

/// The states of every stack.
#[derive(Clone)]
pub struct States {
    pub(super) store: Store,
    objects: Arc<dyn Objects>,
    /// States the store has not confirmed yet.
    spool: Disk,
    /// One writer per stack at a time.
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

    async fn guard(&self, stack: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let guard = self
            .guards
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(stack.to_owned())
            .or_default()
            .clone();
        guard.lock_owned().await
    }

    /// The stack's newest state, `None` when it has none.
    pub async fn read(&self, stack: &str) -> Result<Option<(Version, Vec<u8>)>> {
        let _guard = self.guard(stack).await;
        self.latest(stack).await
    }

    async fn latest(&self, stack: &str) -> Result<Option<(Version, Vec<u8>)>> {
        self.send(stack).await?;
        let known = self.known(stack).await?.unwrap_or_default();
        let stored = self
            .objects
            .list(&format!("{stack}/"))
            .await
            .map_err(StateError::unavailable)?
            .into_iter()
            .filter_map(|o| Some((Name::parse(&o.key, stack)?, o.key)))
            .max();
        let remembered = Name::of(&known);
        if stored.as_ref().map(|(name, _)| name) < remembered.as_ref() {
            return Err(self.missing(stack, &known));
        }
        let Some((name, key)) = stored else {
            return Ok(None);
        };
        if name.archived {
            let archived = Known {
                generation: name.generation,
                latest: None,
            };
            if archived != known {
                self.remember(stack, archived).await?;
            }
            return Ok(None);
        }
        let bytes = self
            .objects
            .get(&key)
            .await
            .map_err(StateError::unavailable)?
            .ok_or_else(|| self.missing(stack, &known))?;
        let header = Header::read(&bytes)
            .ok()
            .filter(|h| h.digest.starts_with(&name.digest) && h.serial == name.serial);
        let Some(header) = header else {
            return Err(StateError::blocked(
                format!(
                    "The state of {stack} is damaged: {key} in {} is not what was written there.",
                    self.objects.describe()
                ),
                &[
                    "Restore the object, or replace the state with `buckle stack state push --replace`.",
                ],
            ));
        };
        let version = Version {
            generation: name.generation,
            serial: name.serial,
            lineage: header.lineage,
            digest: header.digest,
        };
        if known.latest.as_ref() != Some(&version) {
            tracing::info!(buckle.stack = %stack, generation = version.generation, serial = version.serial, "took the newer stack state found in the store");
            let known = Known {
                generation: version.generation,
                latest: Some(version.clone()),
            };
            self.remember(stack, known).await?;
        }
        Ok(Some((version, bytes)))
    }

    fn missing(&self, stack: &str, known: &Known) -> StateError {
        let what = known.latest.as_ref().map_or_else(
            || format!("the record that {stack} was archived"),
            |v| format!("the newest state of {stack} (serial {})", v.serial),
        );
        StateError::blocked(
            format!("{} no longer has {what}.", self.objects.describe()),
            &[
                "Restore the object, or replace the state with `buckle stack state push --replace`. Until then the stack is not planned, because OpenTofu would create everything again.",
            ],
        )
    }

    /// Keeps `bytes` as the stack's newest state. It survives a crash once
    /// this returns, and is on its way to the store. With `replace`, it may
    /// be of another line than the states before it.
    pub async fn write(&self, stack: &str, bytes: Vec<u8>, replace: bool) -> Result<Version> {
        let _guard = self.guard(stack).await;
        let header = Header::read(&bytes)?;
        let known = match self.known(stack).await? {
            Some(known) => known,
            None if replace => Known {
                generation: self.newest_generation(stack).await?,
                latest: None,
            },
            None => {
                self.latest(stack).await?;
                self.known(stack).await?.unwrap_or_default()
            }
        };
        let generation = match &known.latest {
            Some(latest) if !replace => {
                if latest.digest == header.digest {
                    return Ok(latest.clone());
                }
                if latest.lineage != header.lineage {
                    return Err(StateError::blocked(
                        format!(
                            "The state offered for {stack} belongs to other infrastructure than its current one."
                        ),
                        &[
                            "Nothing was kept. To replace the state on purpose, use `buckle stack state push --replace`.",
                        ],
                    ));
                }
                if header.serial <= latest.serial {
                    return Err(StateError::blocked(
                        format!(
                            "The state offered for {stack} is older than its current one (serial {}, not after {}).",
                            header.serial, latest.serial
                        ),
                        &[
                            "Nothing was kept. To go back on purpose, use `buckle stack state push --replace`.",
                        ],
                    ));
                }
                latest.generation
            }
            _ => known.generation + 1,
        };
        let version = Version {
            generation,
            serial: header.serial,
            lineage: header.lineage,
            digest: header.digest,
        };
        self.spool.put(&version.key(stack), bytes).await?;
        let known = Known {
            generation,
            latest: Some(version.clone()),
        };
        self.remember(stack, known).await?;
        if let Err(e) = self.send(stack).await {
            tracing::warn!(buckle.stack = %stack, error = %e, "a stack's state is on the server's disk only; trying again");
        }
        Ok(version)
    }

    /// The generation the store's newest object is of, 0 for none.
    async fn newest_generation(&self, stack: &str) -> Result<u32> {
        let stored = self
            .objects
            .list(&format!("{stack}/"))
            .await
            .map_err(StateError::unavailable)?;
        Ok(stored
            .iter()
            .filter_map(|o| Some(Name::parse(&o.key, stack)?.generation))
            .max()
            .unwrap_or_default())
    }

    /// Ends the stack's line of states: it has none from here on, and what
    /// it had stays in the store.
    pub async fn archive(&self, stack: &str) -> Result<()> {
        let _guard = self.guard(stack).await;
        let Some((version, _)) = self.latest(stack).await? else {
            return Ok(());
        };
        let generation = version.generation;
        self.objects
            .put(&format!("{stack}/{generation:04}-{ARCHIVED}"), Vec::new())
            .await
            .map_err(StateError::unavailable)?;
        let archived = Known {
            generation,
            latest: None,
        };
        self.remember(stack, archived).await?;
        self.forget(stack).await
    }

    /// Sends what the store has not confirmed yet; an error means some of it
    /// is still on the server's disk only.
    pub async fn flush(&self, stack: &str) -> Result<()> {
        let _guard = self.guard(stack).await;
        self.send(stack).await
    }

    async fn send(&self, stack: &str) -> Result<()> {
        for object in self.spool.list(&format!("{stack}/")).await? {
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

    pub(super) async fn known(&self, stack: &str) -> Result<Option<Known>> {
        let key = format!("{KNOWN}{stack}");
        let json = self.store.call(move |db| db.kv().get(&key)).await?;
        json.map(|json| super::locks::decode(&json)).transpose()
    }

    async fn remember(&self, stack: &str, known: Known) -> Result<()> {
        let key = format!("{KNOWN}{stack}");
        let json = serde_json::to_string(&known).expect("a state's record serialises");
        Ok(self.store.call(move |db| db.kv().set(&key, &json)).await?)
    }

    /// Sends what is unconfirmed until `cancel`, and frees the stacks whose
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
                tracing::error!(error = %e, "unsaved stack states could not be listed");
                return;
            }
        };
        let mut stacks: Vec<&str> = unsaved
            .iter()
            .filter_map(|o| Some(o.key.split_once('/')?.0))
            .collect();
        stacks.dedup();
        for stack in stacks {
            match self.flush(stack).await {
                Ok(()) => {
                    tracing::info!(buckle.stack = %stack, "a stack's state reached the store")
                }
                Err(e) => {
                    tracing::warn!(buckle.stack = %stack, error = %e, "a stack's state is still on the server's disk only")
                }
            }
        }
        if let Err(e) = self.release_finished().await {
            tracing::error!(error = %e, "the locks of finished stack runs could not be released");
        }
    }

    /// Whether the store has everything that was saved for the stack.
    pub(super) async fn is_saved(&self, stack: &str) -> Result<bool> {
        Ok(self.spool.list(&format!("{stack}/")).await?.is_empty())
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

    pub fn state(serial: u64, lineage: &str, data: &str) -> Vec<u8> {
        serde_json::json!({
            "serial": serial, "lineage": lineage, "meta": {}, "encrypted_data": data,
        })
        .to_string()
        .into_bytes()
    }

    #[tokio::test]
    async fn the_newest_state_is_read_back_and_older_ones_stay() {
        let f = Fixture::new().await;
        assert_eq!(f.serial().await, None);
        for serial in [9, 10] {
            let bytes = state(serial, "a", "x");
            f.states.write("dns", bytes, false).await.unwrap();
        }
        let (version, bytes) = f.states.read("dns").await.unwrap().unwrap();
        assert_eq!((version.serial, bytes), (10, state(10, "a", "x")));
        assert_eq!(f.bucket.inner.list("dns/").await.unwrap().len(), 2);
        assert_eq!(f.states.read("dn").await.unwrap(), None);
    }

    #[rstest]
    #[case::older(state(4, "a", "x"), "older")]
    #[case::same_serial(state(5, "a", "y"), "older")]
    #[case::other_infrastructure(state(6, "b", "x"), "other infrastructure")]
    #[case::plaintext(br#"{"serial": 6, "lineage": "a", "resources": []}"#.to_vec(), "not encrypted")]
    #[case::not_state(b"hello".to_vec(), "not a Terraform state")]
    #[tokio::test]
    async fn a_state_that_does_not_follow_is_refused(#[case] bytes: Vec<u8>, #[case] said: &str) {
        let f = Fixture::new().await;
        let current = state(5, "a", "x");
        f.states.write("dns", current.clone(), false).await.unwrap();
        let e = f.states.write("dns", bytes, false).await.unwrap_err();
        assert_eq!(e.fault, Fault::Blocked);
        assert!(e.to_string().contains(said), "{e}");
        // Sending the same state twice is not a second state.
        f.states.write("dns", current, false).await.unwrap();
        assert_eq!(f.serial().await, Some(5));
    }

    #[tokio::test]
    async fn a_replaced_or_archived_state_begins_a_new_line() {
        let f = Fixture::new().await;
        f.states
            .write("dns", state(40, "a", "x"), false)
            .await
            .unwrap();
        f.states
            .write("dns", state(1, "b", "x"), true)
            .await
            .unwrap();
        assert_eq!(f.serial().await, Some(1));
        f.states.archive("dns").await.unwrap();
        assert_eq!(f.serial().await, None);
        f.states
            .write("dns", state(1, "c", "x"), false)
            .await
            .unwrap();
        assert_eq!(f.serial().await, Some(1));
        // Nothing was lost on the way, whoever looks.
        assert_eq!(f.bucket.inner.list("dns/").await.unwrap().len(), 4);
        let other = Fixture::server(&f.dir, &f.bucket).await;
        let (version, _) = other.read("dns").await.unwrap().unwrap();
        assert_eq!(version.lineage, "c");
    }

    #[tokio::test]
    async fn a_state_outlives_an_unreachable_store_and_a_restart() {
        let f = Fixture::new().await;
        f.states
            .write("dns", state(1, "a", "x"), false)
            .await
            .unwrap();
        f.reach(false);
        f.states
            .write("dns", state(2, "a", "x"), false)
            .await
            .unwrap();
        f.states
            .write("dns", state(3, "a", "x"), false)
            .await
            .unwrap();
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
    #[case::the_newest(&[2])]
    #[case::all_of_it(&[1, 2])]
    #[tokio::test]
    async fn a_missing_state_blocks_the_stack(#[case] lost: &[u64]) {
        let f = Fixture::new().await;
        for serial in [1, 2] {
            let v = f.states.write("dns", state(serial, "a", "x"), false).await;
            if lost.contains(&serial) {
                f.bucket.inner.remove(&v.unwrap().key("dns")).await.unwrap();
            }
        }
        let e = f.states.read("dns").await.unwrap_err();
        assert_eq!(e.fault, Fault::Blocked);
        assert!(e.to_string().contains("no longer has"), "{e}");
        f.states
            .write("dns", state(7, "b", "x"), true)
            .await
            .unwrap();
        assert_eq!(f.serial().await, Some(7));
    }

    #[tokio::test]
    async fn a_damaged_state_blocks_the_stack() {
        let f = Fixture::new().await;
        let v = f
            .states
            .write("dns", state(1, "a", "x"), false)
            .await
            .unwrap();
        f.bucket
            .inner
            .put(&v.key("dns"), state(1, "a", "changed"))
            .await
            .unwrap();
        let e = f.states.read("dns").await.unwrap_err();
        assert!(e.to_string().contains("damaged"), "{e}");
    }
}
