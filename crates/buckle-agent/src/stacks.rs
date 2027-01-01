//! This host's runs of Terraform stacks, as far as the server is concerned:
//! the state a run reads there and hands over.
//!
//! OpenTofu forgets a state once its backend took it, and by then the
//! infrastructure has changed. So each state is on this host's disk before
//! OpenTofu hears that it is saved, and stays until the server has it. The
//! server releases a run's lock once it hears that the run is over, so a run
//! says so only after that; one that could not is finished by
//! [`Stacks::recover`] once there is a session again.
//!
//! What is written here is encrypted already.

use crate::runs::Runs;
use crate::store::write_private;
use crate::transport::{Keep, Transport, WireSecret};
use async_trait::async_trait;
use buckle_core::error::{HumanizableResult, Kind};
use buckle_core::plan::RevisionId;
use buckle_core::secrets::SecretStore;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Names the run a directory of states belongs to.
const RUN_FILE: &str = "run.json";
const SUFFIX: &str = ".tfstate";

const FIRST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(30);

/// One run of one stack, as the server knows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackRun {
    pub stack: String,
    /// The target that the stack is on.
    #[serde(default)]
    pub target: String,
    /// The revision that declares the stack.
    pub revision: RevisionId,
    /// The server's name for an apply, one of our own for anything else.
    pub run_id: String,
}

impl StackRun {
    /// The stack as the server names its units.
    pub fn unit(&self) -> String {
        format!("terraform/{}", self.stack)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Saves nothing.
    Reads,
    /// The server holds the lock for it.
    Applies,
    /// Took the lock itself, to give the stack a state kept elsewhere so far.
    Imports,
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
    #[serde(default)]
    import: bool,
    /// The version that the oldest state here replaces; `None` in the record
    /// of an agent before 3.0, which did not count them.
    #[serde(default)]
    version: Option<u64>,
}

/// An apply that ended without its agent, now that the server has its states.
#[derive(Debug)]
pub struct Cut {
    pub run: StackRun,
    /// Why the server did not take a state of it, if it refused one.
    pub refused: Option<buckle_core::Error>,
}

/// What [`Stacks::recover`] did.
#[derive(Debug, Default)]
pub struct Recovered {
    /// The server waits to hear that these applies are over.
    pub cut: Vec<Cut>,
    /// Some run's states could not be handed over yet.
    pub again: bool,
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
    runs: Runs,
    /// The agent ends: nothing waits for the server any more.
    stop: CancellationToken,
    recovering: Arc<tokio::sync::Mutex<()>>,
}

impl Stacks {
    /// `state_dir` is the agent's, `runs` what it has in progress.
    pub fn new(
        state_dir: &Path,
        transport: Arc<dyn Transport>,
        runs: Runs,
        stop: CancellationToken,
    ) -> Self {
        Self {
            dir: state_dir.join("stacks"),
            workspace: state_dir.with_file_name("buckle-stacks"),
            transport,
            runs,
            stop,
            recovering: Default::default(),
        }
    }

    fn run(&self, run: StackRun, kind: Mode, version: Option<u64>) -> Arc<RunState> {
        Arc::new(RunState {
            dir: self.dir.join(&run.run_id),
            stacks: self.clone(),
            run,
            kind,
            version: Mutex::new(version),
            newest: Default::default(),
            sending: Default::default(),
            left: Default::default(),
        })
    }

    /// The state of a stack that is only looked at.
    pub fn reading(&self, run: StackRun) -> Arc<RunState> {
        self.run(run, Mode::Reads, None)
    }

    /// The state of a stack that is about to be applied. The server took its
    /// lock before it asked for that.
    pub fn applying(&self, run: StackRun) -> Arc<RunState> {
        self.run(run, Mode::Applies, None)
    }

    /// Takes the stack's lock to give it another state, asked for by `user`.
    /// Without `replace`, it must have none.
    pub async fn importing(
        &self,
        run: StackRun,
        replace: bool,
        user: &str,
    ) -> buckle_core::Result<Arc<RunState>> {
        let version = self.transport.lock_stack(&run, user).await?;
        let stack = run.stack.clone();
        let state = self.run(run, Mode::Imports, Some(version));
        let ready = match version > 0 && !replace {
            true => Err(buckle_core::error::user(
                format!("The stack {stack} already has a state."),
                &[
                    "To put this one in its place, pass --replace. The state it has now is kept in the state's store.",
                ],
            )),
            false => state.begin(),
        };
        match ready {
            Ok(()) => Ok(state),
            Err(e) => {
                state.unlock().await;
                Err(e)
            }
        }
    }

    /// All the secrets that a stack uses, for work that the server did not
    /// send them with.
    pub async fn secrets(&self, run: &StackRun) -> buckle_core::Result<Vec<WireSecret>> {
        self.transport.stack_secrets(run).await
    }

    /// The token of the identity that a stack declares.
    pub async fn identity(&self, run: &StackRun, apply: bool) -> buckle_core::Result<String> {
        self.transport.stack_identity(run, apply).await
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

    fn records(&self) -> Vec<Record> {
        let dirs = std::fs::read_dir(&self.dir).into_iter().flatten().flatten();
        dirs.filter_map(|dir| {
            let json = std::fs::read(dir.path().join(RUN_FILE)).ok()?;
            serde_json::from_slice(&json).ok()
        })
        .collect()
    }

    /// The runs that the server may not have all the states of.
    pub fn unfinished(&self) -> Vec<String> {
        self.records().into_iter().map(|r| r.run.run_id).collect()
    }

    /// Hands over what earlier runs left here.
    pub async fn recover(&self) -> Recovered {
        let mut recovered = Recovered::default();
        let Ok(_one) = self.recovering.try_lock() else {
            return recovered;
        };
        for Record {
            run,
            import,
            version,
        } in self.records()
        {
            if self.runs.contains(&run.run_id) {
                continue;
            }
            let kind = match import {
                true => Mode::Imports,
                false => Mode::Applies,
            };
            let state = self.run(run, kind, version);
            let refused = match state.hand_over().await {
                Ok(()) => None,
                Err(e) if e.is(Kind::User) => Some(e),
                Err(e) => {
                    tracing::warn!(buckle.stack = %state.run.stack, run = %state.run.run_id, error = %e.description(), "an earlier stack run's state could not be handed over");
                    recovered.again = true;
                    continue;
                }
            };
            tracing::info!(buckle.stack = %state.run.stack, run = %state.run.run_id, refused = refused.is_some(), "an earlier stack run is finished");
            if !import {
                let run = state.run.clone();
                recovered.cut.push(Cut { run, refused });
            }
        }
        recovered
    }
}

/// The readable part of an encrypted state.
#[derive(Debug, Clone, Deserialize)]
struct Header {
    serial: u64,
    lineage: String,
    encrypted_data: Option<serde::de::IgnoredAny>,
}

impl Header {
    fn read(state: &[u8]) -> buckle_core::Result<Self> {
        let header: Self = serde_json::from_slice(state).map_err(|e| {
            buckle_core::error::wrap_user(
                e,
                "That is not a Terraform state.",
                &["Nothing was kept. Check the file that was given."],
            )
        })?;
        match header.encrypted_data {
            Some(_) => Ok(header),
            None => Err(buckle_core::error::user(
                "The state is not encrypted, and Buckle keeps encrypted state only.",
                &["Import it with `buckle stack state push`, which encrypts it."],
            )),
        }
    }

    /// Whether this may take the place of `newest`, by the rules OpenTofu's
    /// own backends go by.
    fn follows(&self, newest: &Header) -> buckle_core::Result<()> {
        if self.lineage != newest.lineage {
            return Err(buckle_core::error::user(
                "The new state belongs to other infrastructure than the stack's current one.",
                &[
                    "Nothing was kept. To replace the state on purpose, use `buckle stack state push --replace`.",
                ],
            ));
        }
        if self.serial <= newest.serial {
            return Err(buckle_core::error::user(
                format!(
                    "The new state is older than the stack's current one (serial {}, not after {}).",
                    self.serial, newest.serial
                ),
                &[
                    "Nothing was kept. To go back on purpose, use `buckle stack state push --replace`.",
                ],
            ));
        }
        Ok(())
    }
}

/// The state of one run's stack.
pub struct RunState {
    stacks: Stacks,
    run: StackRun,
    kind: Mode,
    dir: PathBuf,
    /// The newest version that the server has (0: none), once that is known.
    version: Mutex<Option<u64>>,
    /// The newest state that was read or written.
    newest: Mutex<Option<Header>>,
    /// Held while states are written or sent, so they go in order.
    sending: tokio::sync::Mutex<()>,
    /// Goes last. A run that another agent process finishes has nothing
    /// here: outputs are not kept on disk, and the next apply publishes them.
    left: Mutex<Left>,
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl RunState {
    /// From here on the run may change something: if the agent ends before
    /// it does, the next one finishes it.
    pub fn begin(&self) -> buckle_core::Result<()> {
        self.record()
    }

    fn record(&self) -> buckle_core::Result<()> {
        let record = Record {
            run: self.run.clone(),
            import: self.kind == Mode::Imports,
            version: *locked(&self.version),
        };
        let json = serde_json::to_vec(&record).to_human_error()?;
        write_private(&self.dir.join(RUN_FILE), &json)
    }

    /// What the server hears once it has every state.
    pub fn leave(&self, left: Left) {
        *locked(&self.left) = left;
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
        let transport = &self.stacks.transport;
        for file in self.unsent() {
            let state = std::fs::read(&file).to_human_error()?;
            let known = *locked(&self.version);
            let replaces = match known {
                Some(version) => version,
                // That the run has the lock is checked with what it writes.
                None => transport
                    .read_state(&self.run)
                    .await?
                    .map_or(0, |(version, _)| version),
            };
            let kept = transport
                .keep(&self.run, Keep::State { replaces, state })
                .await?;
            *locked(&self.version) = Some(kept);
            self.record()?;
            std::fs::remove_file(&file).to_human_error()?;
        }
        Ok(())
    }

    /// Sends all that is left. States the server refuses are set aside.
    async fn hand_over(&self) -> buckle_core::Result<()> {
        let _sending = self.sending.lock().await;
        if let Err(e) = self.send().await {
            if e.is(Kind::User) {
                self.set_aside(&e);
                self.unlock().await;
            }
            return Err(e);
        }
        let ended = self.say_what_is_left().await;
        // A refusal is final, and the states are with the server.
        if !ended.as_ref().is_err_and(|e| !e.is(Kind::User)) {
            self.forget();
        }
        ended
    }

    async fn say_what_is_left(&self) -> buckle_core::Result<()> {
        let left = locked(&self.left).clone();
        let transport = &self.stacks.transport;
        if let Some(outputs) = left.outputs {
            transport.keep(&self.run, Keep::Outputs(outputs)).await?;
        }
        if let Some(resources) = left.resources {
            let resources = Keep::Resources(resources);
            transport.keep(&self.run, resources).await?;
        }
        if self.kind == Mode::Imports {
            transport.unlock_stack(&self.run).await?;
        }
        Ok(())
    }

    /// Gives back the lock that the run took itself. If that fails, the server
    /// does it once it hears that this agent no longer knows the run.
    async fn unlock(&self) {
        if self.kind != Mode::Imports {
            return;
        }
        if let Err(e) = self.stacks.transport.unlock_stack(&self.run).await {
            tracing::warn!(buckle.stack = %self.run.stack, error = %e.description(), "the stack's lock could not be given back yet");
        }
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

    /// Returns once the server has all that the run saved, however long that
    /// takes: until then nobody may hear that it is over. An error means that
    /// the server refused a state, or that the agent ends first.
    pub async fn finish(&self) -> buckle_core::Result<()> {
        let mut pause = FIRST_PAUSE;
        let ended = loop {
            match self.hand_over().await {
                Err(e) if !e.is(Kind::User) && !self.stacks.stop.is_cancelled() => {
                    tracing::warn!(buckle.stack = %self.run.stack, error = %e.description(), "the server could not take a stack's state; trying again");
                    tokio::select! {
                        _ = tokio::time::sleep(pause) => {}
                        _ = self.stacks.stop.cancelled() => {}
                    }
                    pause = (pause * 2).min(LONGEST_PAUSE);
                }
                ended => break ended,
            }
        };
        ended.map_err(|e| {
            let advice: &[&str] = if e.is(Kind::User) {
                &["The state is kept on the runner, under `stacks/refused` in the agent's state directory."]
            } else {
                &["The agent hands the state over once it is back; the stack is locked until then."]
            };
            buckle_core::error::wrap_system(
                e,
                format!("The server does not have the state of {} yet.", self.run.stack),
                advice,
            )
        })
    }
}

#[async_trait]
impl buckle_tofu::StateStore for RunState {
    async fn read(&self) -> buckle_core::Result<Option<Vec<u8>>> {
        if let Some(newest) = self.unsent().last() {
            return std::fs::read(newest).map(Some).to_human_error();
        }
        // An import does not build on what is there.
        if self.kind == Mode::Imports {
            return Ok(None);
        }
        let read = self.stacks.transport.read_state(&self.run).await?;
        let (version, state) = match read {
            Some((version, state)) => (version, Some(state)),
            None => (0, None),
        };
        *locked(&self.version) = Some(version);
        // OpenTofu says it better than we do where it cannot read one.
        *locked(&self.newest) = state.as_deref().and_then(|s| Header::read(s).ok());
        Ok(state)
    }

    async fn write(&self, state: Vec<u8>) -> buckle_core::Result<()> {
        if self.kind == Mode::Reads {
            return Err(buckle_core::error::system(
                "A plan tried to change the stack's state.",
                &["Please report this."],
            ));
        }
        let _sending = self.sending.lock().await;
        let header = Header::read(&state)?;
        if let Some(newest) = &*locked(&self.newest) {
            header.follows(newest)?;
        }
        let next = self
            .unsent()
            .last()
            .and_then(|p| p.file_stem()?.to_str()?.parse::<u32>().ok())
            .map_or(1, |n| n + 1);
        write_private(&self.dir.join(format!("{next:08}{SUFFIX}")), &state)?;
        *locked(&self.newest) = Some(header);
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
        mood: Mutex<Mood>,
        states: Mutex<Vec<Vec<u8>>>,
        held: Mutex<Option<String>>,
        published: Mutex<bool>,
    }

    impl Server {
        fn is(&self, mood: Mood) {
            *locked(&self.mood) = mood;
        }

        /// It has taken the lock for `run`.
        fn holds(&self, run: &StackRun) {
            *locked(&self.held) = Some(run.run_id.clone());
        }

        pub(crate) fn states(&self) -> Vec<Vec<u8>> {
            locked(&self.states).clone()
        }

        fn check(&self) -> buckle_core::Result<()> {
            match *locked(&self.mood) {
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
        async fn read_state(&self, _: &StackRun) -> buckle_core::Result<Option<(u64, Vec<u8>)>> {
            self.check()?;
            let states = self.states();
            Ok(states.last().cloned().map(|s| (states.len() as u64, s)))
        }
        async fn keep(&self, run: &StackRun, what: Keep) -> buckle_core::Result<u64> {
            self.check()?;
            if let Some(held) = &*locked(&self.held) {
                assert_eq!(held, &run.run_id);
            }
            let mut states = locked(&self.states);
            match what {
                Keep::State { replaces, state } => {
                    if states.last() != Some(&state) {
                        assert_eq!(replaces, states.len() as u64, "an outdated copy");
                        states.push(state);
                    }
                }
                Keep::Outputs(_) => *locked(&self.published) = true,
                Keep::Resources(_) => {}
            }
            Ok(states.len() as u64)
        }
        async fn lock_stack(&self, run: &StackRun, _: &str) -> buckle_core::Result<u64> {
            self.check()?;
            self.holds(run);
            Ok(self.states().len() as u64)
        }
        async fn unlock_stack(&self, _: &StackRun) -> buckle_core::Result<()> {
            self.check()?;
            *locked(&self.held) = None;
            Ok(())
        }
    }

    /// What OpenTofu would write.
    fn state(serial: u64) -> Vec<u8> {
        of_lineage(serial, "a")
    }

    fn of_lineage(serial: u64, lineage: &str) -> Vec<u8> {
        serde_json::json!({ "serial": serial, "lineage": lineage, "encrypted_data": "x" })
            .to_string()
            .into_bytes()
    }

    fn run() -> StackRun {
        StackRun {
            stack: "dns".into(),
            target: "home".into(),
            revision: RevisionId::new("r1"),
            run_id: "run-1".into(),
        }
    }

    /// An agent's runs, and the means to end it.
    fn stacks(dir: &Path, server: &Arc<Server>) -> (Stacks, CancellationToken) {
        let stop = CancellationToken::new();
        let stacks = Stacks::new(dir, server.clone(), Runs::default(), stop.clone());
        (stacks, stop)
    }

    /// An apply that has read the state and is about to change something.
    async fn begun(stacks: &Stacks, server: &Server) -> Arc<RunState> {
        server.holds(&run());
        let state = stacks.applying(run());
        state.read().await.unwrap();
        state.begin().unwrap();
        state
    }

    fn left(dir: &Path) -> usize {
        std::fs::read_dir(dir.join("stacks")).map_or(0, |d| d.count())
    }

    #[tokio::test]
    async fn a_run_leaves_its_state_with_the_server_and_nothing_here() {
        let dir = tempfile::tempdir().unwrap();
        let server = Arc::<Server>::default();
        let (stacks, _) = stacks(dir.path(), &server);
        let running = stacks.runs.begin("run-1");
        let apply = begun(&stacks, &server).await;
        apply.write(state(1)).await.unwrap();
        assert_eq!(apply.read().await.unwrap().unwrap(), state(1));
        // It is running: nobody else ends it.
        assert!(stacks.recover().await.cut.is_empty());
        apply.write(state(2)).await.unwrap();
        apply.leave(Left {
            outputs: Some(SecretStore::new()),
            resources: None,
        });
        apply.finish().await.unwrap();
        drop(running);
        assert!(*server.published.lock().unwrap());
        assert_eq!(server.states(), [state(1), state(2)]);
        assert_eq!(left(dir.path()), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_is_not_over_while_the_server_is_away() {
        let dir = tempfile::tempdir().unwrap();
        let server = Arc::<Server>::default();
        let (stacks, _) = stacks(dir.path(), &server);
        let apply = begun(&stacks, &server).await;
        server.is(Mood::Away);
        apply.write(state(1)).await.unwrap();
        apply.write(state(2)).await.unwrap();
        assert_eq!(apply.read().await.unwrap().unwrap(), state(2));
        let back = async {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            server.is(Mood::Well);
        };
        let (finished, ()) = tokio::join!(apply.finish(), back);
        finished.unwrap();
        assert_eq!(server.states(), [state(1), state(2)]);
    }

    /// Whether the agent was killed or ended while the server was away, the
    /// next one finishes the run.
    #[rstest]
    #[case::it_was_killed(false)]
    #[case::it_ended(true)]
    #[tokio::test(start_paused = true)]
    async fn the_next_agent_finishes_a_run(#[case] ends: bool) {
        let dir = tempfile::tempdir().unwrap();
        let server = Arc::<Server>::default();
        let (before, stop) = stacks(dir.path(), &server);
        let apply = begun(&before, &server).await;
        apply.write(state(1)).await.unwrap();
        server.is(Mood::Away);
        apply.write(state(2)).await.unwrap();
        if ends {
            stop.cancel();
            apply.finish().await.unwrap_err();
        }
        drop(apply);
        let (after, _) = stacks(dir.path(), &server);
        assert_eq!(after.unfinished(), ["run-1"]);
        assert!(after.recover().await.again);
        server.is(Mood::Well);
        let recovered = after.recover().await;
        let over: Vec<&str> = recovered.cut.iter().map(|c| &*c.run.run_id).collect();
        assert_eq!(over, ["run-1"]);
        assert_eq!(server.states(), [state(1), state(2)]);
        assert_eq!(left(dir.path()), 0);
    }

    #[tokio::test]
    async fn a_state_the_server_refuses_is_kept_here() {
        let dir = tempfile::tempdir().unwrap();
        let server = Arc::<Server>::default();
        let (stacks, _) = stacks(dir.path(), &server);
        let apply = begun(&stacks, &server).await;
        server.is(Mood::Refusing);
        assert!(apply.write(state(1)).await.is_err());
        assert!(apply.finish().await.is_err());
        let kept = dir.path().join("stacks/refused/run-1/00000001.tfstate");
        assert_eq!(std::fs::read(kept).unwrap(), state(1));
        // It is not offered again.
        server.is(Mood::Well);
        assert!(stacks.recover().await.cut.is_empty());
        assert!(server.states().is_empty());
    }

    #[rstest]
    #[case::older(state(1), "older")]
    #[case::of_other_infrastructure(of_lineage(3, "b"), "other infrastructure")]
    #[case::plain(br#"{"serial": 3, "lineage": "a"}"#.to_vec(), "not encrypted")]
    #[tokio::test]
    async fn an_apply_writes_only_what_follows_the_state(#[case] next: Vec<u8>, #[case] why: &str) {
        let dir = tempfile::tempdir().unwrap();
        let server = Arc::<Server>::default();
        server.states.lock().unwrap().push(state(2));
        let (stacks, _) = stacks(dir.path(), &server);
        let apply = begun(&stacks, &server).await;
        let refused = apply.write(next).await.unwrap_err();
        assert!(refused.description().contains(why), "{refused}");
        assert_eq!(server.states(), [state(2)]);
    }

    #[rstest]
    #[case::of_a_new_stack(false, false, true)]
    #[case::over_a_state(true, false, false)]
    #[case::over_a_state_on_purpose(true, true, true)]
    #[tokio::test]
    async fn an_import_replaces_a_state_only_on_purpose(
        #[case] has_one: bool,
        #[case] replace: bool,
        #[case] allowed: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let server = Arc::<Server>::default();
        if has_one {
            server.states.lock().unwrap().push(state(5));
        }
        let (stacks, _) = stacks(dir.path(), &server);
        let import = stacks.importing(run(), replace, "ben").await;
        assert_eq!(import.is_ok(), allowed);
        if let Ok(import) = import {
            assert_eq!(import.read().await.unwrap(), None);
            import.write(of_lineage(1, "b")).await.unwrap();
            import.finish().await.unwrap();
            assert_eq!(server.states().last(), Some(&of_lineage(1, "b")));
        }
        assert_eq!(*server.held.lock().unwrap(), None, "the lock is kept");
        assert_eq!(left(dir.path()), 0);
    }

    #[tokio::test]
    async fn a_plan_saves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let server = Arc::<Server>::default();
        let (stacks, _) = stacks(dir.path(), &server);
        assert!(stacks.reading(run()).write(state(1)).await.is_err());
        assert_eq!(left(dir.path()), 0);
    }
}
