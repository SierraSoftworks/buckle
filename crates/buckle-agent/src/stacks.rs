//! This host's runs of Terraform stacks, as far as the server is concerned:
//! the lock a run holds there, and the state it saves.
//!
//! OpenTofu forgets a state once its backend took it, and by then the
//! infrastructure has changed. So each state is on this host's disk before
//! OpenTofu hears that it is saved, and stays until the server has it. A run
//! that ends while the server is away, or with the agent, is finished by
//! [`Stacks::recover`] once there is a session again: its states are handed
//! over in order, and then its lock is released.
//!
//! What is written here is encrypted already.

use crate::store::write_private;
use crate::transport::{Transport, WireSecret};
use async_trait::async_trait;
use buckle_core::error::{HumanizableResult, Kind};
use buckle_core::plan::RevisionId;
use buckle_core::secrets::SecretStore;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Names the run a directory of states belongs to.
const RUN_FILE: &str = "run.json";
const SUFFIX: &str = ".tfstate";

/// How long a run that is over waits for the server to take its state.
const PATIENCE: Duration = Duration::from_secs(5 * 60);
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(30);

/// One run of one stack, as the server knows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackRun {
    pub stack: String,
    /// The revision that declares the stack.
    pub revision: RevisionId,
    pub run_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StackOperation {
    /// Reads only: it takes no lock and saves nothing.
    Plan,
    Apply,
    /// Gives the stack a state kept elsewhere until now.
    Import,
}

/// What a run tells the server about its stack as it ends.
#[derive(Debug, Clone, Default)]
pub struct Left {
    /// What the stack publishes from now on, if an apply got that far.
    pub outputs: Option<SecretStore>,
    /// The addresses of what the stack manages now, if the run changed that.
    pub resources: Option<Vec<String>>,
}

/// What [`RUN_FILE`] holds.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    run: StackRun,
    replace: bool,
}

/// This host's runs of stacks.
#[derive(Clone)]
pub struct Stacks {
    /// Holds one directory per run that may still have to be finished.
    dir: PathBuf,
    /// Where OpenTofu runs. It is not in the state directory, which only the
    /// agent may enter, nor in a temporary one, where programs (its
    /// providers) may not be allowed to run.
    workspace: PathBuf,
    transport: Arc<dyn Transport>,
    /// The runs in progress, which [`Stacks::recover`] leaves alone.
    running: Arc<Mutex<BTreeSet<String>>>,
    recovering: Arc<tokio::sync::Mutex<()>>,
}

impl Stacks {
    /// `state_dir` is the agent's.
    pub fn new(state_dir: &Path, transport: Arc<dyn Transport>) -> Self {
        Self {
            dir: state_dir.join("stacks"),
            workspace: state_dir.with_file_name("buckle-stacks"),
            transport,
            running: Default::default(),
            recovering: Default::default(),
        }
    }

    /// Begins a run: the server hands over the stack's secrets and, for
    /// anything but a plan, its lock. `user` is who asked, if somebody on
    /// this host did.
    pub async fn open(
        &self,
        run: StackRun,
        operation: StackOperation,
        replace: bool,
        user: &str,
    ) -> buckle_core::Result<(Vec<WireSecret>, Arc<RunState>)> {
        let locked = operation != StackOperation::Plan;
        let state = Arc::new(RunState {
            dir: self.dir.join(&run.run_id),
            stacks: self.clone(),
            replace,
            import: operation == StackOperation::Import,
            locked,
            sending: Default::default(),
            left: Default::default(),
            run,
        });
        if locked {
            self.running().insert(state.run.run_id.clone());
            // Before the server is asked, whose answer may get lost.
            state.record()?;
        }
        match self.transport.open_stack(&state.run, operation, user).await {
            Ok(secrets) => Ok((secrets, state)),
            Err(e) => {
                if locked {
                    self.running().remove(&state.run.run_id);
                    if e.is(Kind::User) {
                        state.forget();
                    }
                }
                Err(e)
            }
        }
    }

    /// The directory runs of OpenTofu work under, which any user may enter
    /// but only the agent list or change.
    pub fn workspace(&self) -> buckle_core::Result<PathBuf> {
        let made = || -> std::io::Result<()> {
            std::fs::create_dir_all(&self.workspace)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::Permissions::from_mode(0o711);
                std::fs::set_permissions(&self.workspace, mode)?;
            }
            Ok(())
        };
        made().map_err(|e| {
            buckle_core::error::wrap_system(
                e,
                format!("Stacks cannot run under {}.", self.workspace.display()),
                &["Check that the agent may create that directory."],
            )
        })?;
        Ok(self.workspace.clone())
    }

    /// Removes what runs of an earlier agent left in the workspace.
    pub fn sweep(&self) {
        buckle_tofu::sweep(&self.workspace);
    }

    fn running(&self) -> std::sync::MutexGuard<'_, BTreeSet<String>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Finishes the runs that ended without the server hearing of it.
    pub async fn recover(&self) {
        let Ok(_one) = self.recovering.try_lock() else {
            return;
        };
        for entry in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let dir = entry.path();
            let Some(record) = std::fs::read(dir.join(RUN_FILE))
                .ok()
                .and_then(|json| serde_json::from_slice::<Record>(&json).ok())
            else {
                continue;
            };
            if self.running().contains(&record.run.run_id) {
                continue;
            }
            let (stack, run) = (record.run.stack.clone(), record.run.run_id.clone());
            let state = RunState {
                dir,
                stacks: self.clone(),
                run: record.run,
                replace: record.replace,
                import: false,
                locked: true,
                sending: Default::default(),
                left: Default::default(),
            };
            match state.hand_over().await {
                Ok(_) => {
                    tracing::info!(buckle.stack = %stack, run, "an earlier stack run's state is with the server, and its lock released")
                }
                Err(e) => {
                    tracing::warn!(buckle.stack = %stack, run, error = %e.description(), "an earlier stack run could not be finished")
                }
            }
        }
    }
}

/// The state of one run's stack.
pub struct RunState {
    stacks: Stacks,
    run: StackRun,
    /// Whether what is saved may be unrelated to the stack's state.
    replace: bool,
    import: bool,
    locked: bool,
    dir: PathBuf,
    /// Held while states are written or sent, so they go in order.
    sending: tokio::sync::Mutex<()>,
    /// Goes with the lock. A run that another agent process finishes has
    /// nothing here: outputs are not kept on disk, and the next apply
    /// publishes them.
    left: Mutex<Left>,
}

impl RunState {
    fn record(&self) -> buckle_core::Result<()> {
        let record = Record {
            run: self.run.clone(),
            replace: self.replace,
        };
        let json = serde_json::to_vec(&record).to_human_error()?;
        write_private(&self.dir.join(RUN_FILE), &json)
    }

    /// What the server hears once the run is closed.
    pub fn leave(&self, left: Left) {
        *self.left.lock().unwrap_or_else(|e| e.into_inner()) = left;
    }

    fn forget(&self) {
        if let Err(error) = std::fs::remove_dir_all(&self.dir) {
            tracing::warn!(path = %self.dir.display(), %error, "a finished stack run's record was left behind");
        }
    }

    /// The states the server does not have yet, oldest first.
    fn unsent(&self) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.to_string_lossy().ends_with(SUFFIX))
            .collect();
        files.sort();
        files
    }

    /// Sends what the server does not have. A user error is its refusal;
    /// after any other, trying again may work.
    async fn send(&self) -> buckle_core::Result<()> {
        for file in self.unsent() {
            let state = std::fs::read(&file).to_human_error()?;
            self.stacks
                .transport
                .write_stack_state(&self.run, self.replace, state)
                .await?;
            std::fs::remove_file(&file).to_human_error()?;
        }
        Ok(())
    }

    /// Sends what is left and releases the lock. Returns whether the state's
    /// store has it, too. States the server refuses are set aside.
    async fn hand_over(&self) -> buckle_core::Result<bool> {
        let _sending = self.sending.lock().await;
        if let Err(e) = self.send().await {
            if e.is(Kind::User) {
                self.set_aside(&e);
                let nothing = Left::default();
                let _ = self.stacks.transport.close_stack(&self.run, &nothing).await;
            }
            return Err(e);
        }
        let left = self.left.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let transport = &self.stacks.transport;
        let stored = transport.close_stack(&self.run, &left).await?;
        self.forget();
        Ok(stored)
    }

    fn set_aside(&self, why: &buckle_core::Error) {
        let kept = self.stacks.dir.join("refused").join(&self.run.run_id);
        let moved = std::fs::create_dir_all(kept.parent().unwrap_or(&kept))
            .and_then(|()| std::fs::rename(&self.dir, &kept));
        match moved {
            Ok(()) => {
                tracing::error!(buckle.stack = %self.run.stack, path = %kept.display(), reason = %why.description(), "the server refused a stack's state; it is kept here")
            }
            Err(error) => {
                tracing::error!(buckle.stack = %self.run.stack, path = %self.dir.display(), %error, reason = %why.description(), "the server refused a stack's state")
            }
        }
    }

    /// Ends the run. An error means that the server does not have all of the
    /// state yet; `Ok(false)` that it does, but the state's store does not.
    /// Either way the stack stays locked until that is so.
    pub async fn close(&self) -> buckle_core::Result<bool> {
        if !self.locked {
            return Ok(true);
        }
        let deadline = tokio::time::Instant::now() + PATIENCE;
        let mut pause = FIRST_PAUSE;
        let ended = loop {
            match self.hand_over().await {
                Err(e) if !e.is(Kind::User) && tokio::time::Instant::now() + pause < deadline => {
                    tracing::warn!(buckle.stack = %self.run.stack, error = %e.description(), "the server could not take a stack's state; trying again");
                    tokio::time::sleep(pause).await;
                    pause = (pause * 2).min(LONGEST_PAUSE);
                }
                ended => break ended,
            }
        };
        ended.map_err(|e| {
            let advice: &[&str] = if e.is(Kind::User) {
                &["The state is kept on the runner, under `stacks/refused` in the agent's state directory."]
            } else {
                &["The agent hands the state over once it reaches the server; the stack is locked until then."]
            };
            buckle_core::error::wrap_system(
                e,
                format!("The server does not have the state of {} yet.", self.run.stack),
                advice,
            )
        })
    }
}

impl Drop for RunState {
    fn drop(&mut self) {
        self.stacks.running().remove(&self.run.run_id);
    }
}

#[async_trait]
impl buckle_tofu::StateStore for RunState {
    async fn read(&self) -> buckle_core::Result<Option<Vec<u8>>> {
        if let Some(newest) = self.unsent().last() {
            return std::fs::read(newest).map(Some).to_human_error();
        }
        // An import does not build on what is there.
        if self.import {
            return Ok(None);
        }
        self.stacks.transport.read_stack_state(&self.run).await
    }

    async fn write(&self, state: Vec<u8>) -> buckle_core::Result<()> {
        if !self.locked {
            return Err(buckle_core::error::system(
                "A plan tried to change the stack's state.",
                &["Please report this."],
            ));
        }
        let _sending = self.sending.lock().await;
        let next = self
            .unsent()
            .last()
            .and_then(|p| p.file_stem()?.to_str()?.parse::<u32>().ok())
            .map_or(1, |n| n + 1);
        write_private(&self.dir.join(format!("{next:08}{SUFFIX}")), &state)?;
        match self.send().await {
            Err(e) if !e.is(Kind::User) => {
                tracing::warn!(buckle.stack = %self.run.stack, error = %e.description(), "a stack's state is on this host only for now");
                Ok(())
            }
            sent => sent,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::transport::{Hello, RevisionSource, Session};
    use buckle_tofu::StateStore as _;
    use rstest::rstest;

    #[derive(Clone, Copy, Default, PartialEq)]
    enum Mood {
        #[default]
        Well,
        Away,
        Refusing,
    }

    /// A server that takes states, or does not.
    #[derive(Default)]
    pub(crate) struct Server {
        secrets: Vec<WireSecret>,
        mood: Mutex<Mood>,
        states: Mutex<Vec<Vec<u8>>>,
        held: Mutex<Option<StackRun>>,
        published: Mutex<bool>,
    }

    impl Server {
        fn new() -> Arc<Self> {
            Self::giving(Vec::new())
        }

        /// One that opens a stack with `secrets`.
        pub(crate) fn giving(secrets: Vec<WireSecret>) -> Arc<Self> {
            Arc::new(Self {
                secrets,
                ..Self::default()
            })
        }

        fn is(&self, mood: Mood) {
            *self.mood.lock().unwrap() = mood;
        }

        pub(crate) fn states(&self) -> Vec<Vec<u8>> {
            self.states.lock().unwrap().clone()
        }

        pub(crate) fn locked(&self) -> bool {
            self.held.lock().unwrap().is_some()
        }

        fn check(&self) -> buckle_core::Result<()> {
            match *self.mood.lock().unwrap() {
                Mood::Well => Ok(()),
                Mood::Away => Err(buckle_core::error::system("away", &[])),
                Mood::Refusing => Err(buckle_core::error::user("unlocked", &[])),
            }
        }
    }

    #[async_trait]
    impl Transport for Server {
        async fn connect(&self, _: Hello) -> buckle_core::Result<Session> {
            unreachable!()
        }
        async fn fetch_revision(
            &self,
            _: &RevisionId,
            _: Option<&str>,
        ) -> buckle_core::Result<RevisionSource> {
            unreachable!()
        }
        async fn fetch_secrets(
            &self,
            _: &RevisionId,
            _: &[String],
        ) -> buckle_core::Result<Vec<WireSecret>> {
            unreachable!()
        }
        async fn open_stack(
            &self,
            run: &StackRun,
            operation: StackOperation,
            _: &str,
        ) -> buckle_core::Result<Vec<WireSecret>> {
            self.check()?;
            if operation != StackOperation::Plan {
                *self.held.lock().unwrap() = Some(run.clone());
            }
            Ok(self.secrets.clone())
        }
        async fn read_stack_state(&self, _: &StackRun) -> buckle_core::Result<Option<Vec<u8>>> {
            self.check()?;
            Ok(self.states().pop())
        }
        async fn write_stack_state(
            &self,
            run: &StackRun,
            _: bool,
            state: Vec<u8>,
        ) -> buckle_core::Result<bool> {
            self.check()?;
            assert_eq!(self.held.lock().unwrap().as_ref(), Some(run));
            self.states.lock().unwrap().push(state);
            Ok(true)
        }
        async fn close_stack(&self, _: &StackRun, left: &Left) -> buckle_core::Result<bool> {
            self.check()?;
            *self.held.lock().unwrap() = None;
            *self.published.lock().unwrap() = left.outputs.is_some();
            Ok(true)
        }
    }

    fn run() -> StackRun {
        StackRun {
            stack: "dns".into(),
            revision: RevisionId::new("r1"),
            run_id: "run-1".into(),
        }
    }

    async fn opened(stacks: &Stacks, operation: StackOperation) -> Arc<RunState> {
        stacks.open(run(), operation, false, "").await.unwrap().1
    }

    fn left(dir: &Path) -> usize {
        std::fs::read_dir(dir.join("stacks")).map_or(0, |d| d.count())
    }

    #[tokio::test]
    async fn a_run_leaves_its_state_with_the_server_and_nothing_here() {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::new();
        let stacks = Stacks::new(dir.path(), server.clone());
        let state = opened(&stacks, StackOperation::Apply).await;
        assert_eq!(state.read().await.unwrap(), None);
        state.write(b"1".to_vec()).await.unwrap();
        assert_eq!(state.read().await.unwrap().unwrap(), b"1");
        // It is running: nobody else ends it.
        stacks.recover().await;
        assert!(server.locked());
        state.leave(Left {
            outputs: Some(SecretStore::new()),
            resources: None,
        });
        assert!(state.close().await.unwrap());
        assert!(*server.published.lock().unwrap());
        assert_eq!(server.states(), [b"1"]);
        assert!(!server.locked());
        assert_eq!(left(dir.path()), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_waits_for_a_server_that_is_away() {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::new();
        let state = opened(
            &Stacks::new(dir.path(), server.clone()),
            StackOperation::Apply,
        )
        .await;
        server.is(Mood::Away);
        state.write(b"1".to_vec()).await.unwrap();
        state.write(b"2".to_vec()).await.unwrap();
        assert_eq!(state.read().await.unwrap().unwrap(), b"2");
        let back = async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            server.is(Mood::Well);
        };
        let (closed, ()) = tokio::join!(state.close(), back);
        assert!(closed.unwrap());
        assert_eq!(server.states(), [b"1", b"2"]);
    }

    /// Whether the agent stopped in the middle or the server stayed away for
    /// too long, the next session finishes the run.
    #[rstest]
    #[case::the_agent_died(false)]
    #[case::the_server_stayed_away(true)]
    #[tokio::test(start_paused = true)]
    async fn an_unfinished_run_is_finished_later(#[case] closes: bool) {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::new();
        let state = opened(
            &Stacks::new(dir.path(), server.clone()),
            StackOperation::Apply,
        )
        .await;
        server.is(Mood::Away);
        state.write(b"1".to_vec()).await.unwrap();
        if closes {
            state.close().await.unwrap_err();
        }
        drop(state);
        server.is(Mood::Well);
        Stacks::new(dir.path(), server.clone()).recover().await;
        assert_eq!(server.states(), [b"1"]);
        assert!(!server.locked());
        assert_eq!(left(dir.path()), 0);
    }

    #[tokio::test]
    async fn a_state_the_server_refuses_is_kept_here() {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::new();
        let stacks = Stacks::new(dir.path(), server.clone());
        let state = opened(&stacks, StackOperation::Apply).await;
        server.is(Mood::Refusing);
        assert!(state.write(b"1".to_vec()).await.is_err());
        assert!(state.close().await.is_err());
        let kept = dir.path().join("stacks/refused/run-1/00000001.tfstate");
        assert_eq!(std::fs::read(kept).unwrap(), b"1");
        // It is not offered again.
        drop(state);
        server.is(Mood::Well);
        stacks.recover().await;
        assert!(server.states().is_empty());
    }

    #[tokio::test]
    async fn a_plan_saves_nothing_and_a_refused_run_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::new();
        let stacks = Stacks::new(dir.path(), server.clone());
        let state = opened(&stacks, StackOperation::Plan).await;
        assert!(state.write(b"1".to_vec()).await.is_err());
        assert!(!server.locked());
        server.is(Mood::Refusing);
        let refused = stacks.open(run(), StackOperation::Apply, false, "").await;
        assert!(refused.is_err());
        assert_eq!(left(dir.path()), 0);
    }
}
