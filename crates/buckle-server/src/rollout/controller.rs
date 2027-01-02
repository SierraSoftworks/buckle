//! The controller actor. One task owns all live rollout state; every input
//! (agent message, connect, disconnect, operator command, timer) is handled
//! to completion, checkpointed to the store in one transaction with its
//! audit rows, broadcast as live events, and only then are the resulting
//! messages sent to hosts.

use super::bake::{self, BakeWindow};
use super::limits::{self, Usage};
use super::link::HostLink;
use super::model::{
    GateRuntime, HostPhase, HostRuntime, PauseInfo, PhaseRuntime, PlanAttempt, RebootWait,
    RolloutAction, RolloutHostRecord, RolloutRecord, RolloutRuntime, STRAGGLERS, WaitKind, Waiting,
};
use super::stages;
use super::view;
use crate::clock::Clock;
use crate::events::EventBus;
use crate::secrets::ServerSecrets;
use crate::source::cache::RevisionCache;
use crate::store::{ApprovalRecord, NewAudit, Progress, Store, kv::keys};
use buckle_api::{
    HostStatus, LiveEvent, PhaseState, RevisionStatus, RolloutState, TargetKind, count,
};
use buckle_core::engine::Revision;
use buckle_core::model::{ApprovalPolicy, BaselinePolicy, Driver, FailurePolicy, SupersedePolicy};
use buckle_proto::v1::{
    self as pb, Apply, ApplyResult, Assign, HealthReport, HealthScope, LocalRollback, PlanResult,
    RequestPlan, RunHealth, ServerMessage, agent_message, server_message,
};
use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use placements::HostWork;
use sha2::Sha256;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::Span;

mod maintenance;
mod placements;
mod repair;
mod stacks;
pub use maintenance::NODE_OP_PREFIX;

/// Tunables that are not part of the fleet's rollout policy.
#[derive(Debug, Clone)]
pub struct ControllerOptions {
    /// How long an in-flight host may stay disconnected before it fails.
    pub disconnect_timeout: Duration,
    /// How long a host may stay applying without a result before it fails.
    pub apply_timeout: Duration,
    /// The placement that runs this server, when a cluster of the fleet
    /// does (see [`OwnPlacement`]).
    pub own: Option<OwnPlacement>,
    /// What agents are told their hosts' command lines may do.
    pub local_runs: pb::LocalRuns,
    /// This server's version, as it names itself.
    pub version: String,
}

/// The workload placement that runs this server. Applying it replaces the
/// server, so a rollout applies it last and alone, once every other target
/// has finished, and the server that comes up settles how it went: see
/// [`Controller::settle_own`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnPlacement {
    /// The cluster target.
    pub target: String,
    pub workload: String,
}

impl OwnPlacement {
    /// Reads the placement from what a scheduler tells the process it runs.
    /// Nomad passes a job's meta to its tasks (`NOMAD_META_…`), and Buckle
    /// stamps the jobs it applies with their target and workload
    /// (`buckle.target`, `buckle.module`), so a server Buckle deployed
    /// knows its placement with nothing configured. Elsewhere
    /// `BUCKLE_SERVER_TARGET` and `BUCKLE_SERVER_WORKLOAD` name it.
    pub fn detect(env: impl IntoIterator<Item = (String, String)>) -> Option<Self> {
        let (mut named, mut meta) = ((None, None), (None, None));
        for (key, value) in env {
            if value.is_empty() {
                continue;
            }
            match key.as_str() {
                "BUCKLE_SERVER_TARGET" => named.0 = Some(value),
                "BUCKLE_SERVER_WORKLOAD" => named.1 = Some(value),
                _ => {
                    // Nomad cleans a meta key for the environment and also
                    // passes it in upper case; either spelling is read.
                    let Some(rest) = key.strip_prefix("NOMAD_META_") else {
                        continue;
                    };
                    let rest: String = rest
                        .chars()
                        .map(|c| match c {
                            c if c.is_ascii_alphanumeric() => c.to_ascii_lowercase(),
                            _ => '_',
                        })
                        .collect();
                    match rest.as_str() {
                        "buckle_target" => meta.0 = Some(value),
                        "buckle_module" => meta.1 = Some(value),
                        _ => {}
                    }
                }
            }
        }
        let pair = |(target, workload): (Option<String>, Option<String>)| {
            Some(OwnPlacement {
                target: target?,
                workload: workload?,
            })
        };
        pair(named).or_else(|| pair(meta))
    }
}

/// How often an Apply is re-sent to a host that reconnects without having
/// run it before the host is failed instead.
const MAX_APPLY_RESENDS: u32 = 3;
/// How often an agent may refuse the approved Apply as stale (its fresh plan
/// differs) before the host fails: a plan that changes on every attempt
/// would otherwise cycle planned → applying → planned forever.
pub(super) const MAX_STALE_REFUSALS: u32 = 3;

impl Default for ControllerOptions {
    fn default() -> Self {
        Self {
            disconnect_timeout: Duration::from_secs(600),
            apply_timeout: Duration::from_secs(30 * 60),
            own: None,
            local_runs: pb::LocalRuns::default(),
            version: crate::VERSION.to_owned(),
        }
    }
}

/// Everything the controller needs.
pub struct ControllerDeps {
    pub store: Store,
    pub link: Arc<dyn HostLink>,
    pub clock: Arc<dyn Clock>,
    pub events: EventBus,
    pub revisions: Arc<RevisionCache>,
    pub secrets: ServerSecrets,
    /// Key for approval tokens (the server install key).
    pub approval_key: [u8; 32],
    /// Where stacks' states are kept; `None` on a server that keeps none.
    pub states: Option<crate::stacks::States>,
    pub options: ControllerOptions,
}

/// A host that just completed its Hello.
#[derive(Debug, Clone, Default)]
pub struct Connected {
    pub host: String,
    pub applied_revision: Option<String>,
    /// The revision it was last known to have applied, before it said so.
    pub known_revision: Option<String>,
    pub last_plan_digest: Option<String>,
    /// Revisions whose Apply is running on the agent, or ran with a result
    /// the server has not acknowledged yet (it follows the Welcome).
    pub unreported_apply_revisions: Vec<String>,
    /// The ids of all such runs ([`Apply::run_id`]); `None` when nobody asked
    /// the agent, or it cannot say.
    pub unreported_runs: Option<BTreeSet<String>>,
    /// A new session (Hello). `false` when the controller re-evaluates an
    /// already connected host (e.g. it was resumed): its Hello facts are
    /// stale, so nothing is re-sent on their account.
    pub new_session: bool,
    /// The boot the agent is running in (`Hello.boot_id`), when it said.
    pub boot_id: Option<String>,
    /// The host's tailnet DNS name, as the server's tailscaled verified it
    /// for the session: a name a scheduler may know its node by.
    pub dns_name: Option<String>,
}

/// Operator actions (design §10 "Paused offers four operator decisions").
#[derive(Debug, Clone)]
pub enum Command {
    /// Start a rollout of a valid revision.
    Start {
        revision: String,
        note: String,
    },
    /// Approve a phase, binding plan digests; with a `target` (a row's key),
    /// that one's plan alone.
    Approve {
        rollout: String,
        phase: String,
        digests: Vec<String>,
        target: Option<String>,
        note: String,
    },
    Pause {
        rollout: String,
        note: String,
    },
    Resume {
        rollout: String,
        note: String,
    },
    /// Apply the previous stable revision to every updated host, newest phase first.
    Rollback {
        rollout: String,
        note: String,
    },
    Abort {
        rollout: String,
        note: String,
    },
    /// Re-plan a host whose plan has not been applied yet (still to plan,
    /// planned), and re-apply one that failed, was held, skipped or missed.
    Retry {
        rollout: String,
        host: String,
        /// The placement's workload; empty for a host's (or a whole
        /// cluster's) row. The same on the other per-row commands.
        workload: String,
        note: String,
    },
    /// Re-plan and re-apply every failed host of the rollout.
    RetryFailed {
        rollout: String,
        note: String,
    },
    /// End the bake of a baking host (`host`), of every baking row of a
    /// phase (`phase`), or of every baking row, now: it counts as baked.
    Expedite {
        rollout: String,
        host: Option<String>,
        workload: String,
        phase: Option<String>,
        note: String,
    },
    /// Exclude a host from the rollout.
    Skip {
        rollout: String,
        host: String,
        workload: String,
        note: String,
    },
    /// Retry a host with failed checks waived.
    Continue {
        rollout: String,
        host: String,
        workload: String,
        waive: Vec<String>,
        note: String,
    },
    /// Apply a host held at baseline anyway.
    Force {
        rollout: String,
        host: String,
        workload: String,
        note: String,
    },
    /// Turn down a rollout awaiting approval: it ends aborted with the
    /// reason (design §10 "AwaitingApproval → Aborted: rejected").
    Reject {
        rollout: String,
        reason: String,
    },
    /// Start an action rollout: run `action` on each of `targets` (target →
    /// the revision it runs, which declares the action) through the stable
    /// revision's phases; replies with the rollout's id.
    StartAction {
        action: RolloutAction,
        targets: BTreeMap<String, String>,
        note: String,
    },
    /// Put units back to the stable revision they have drifted from; replies
    /// with the rollout's id.
    Repair {
        scope: buckle_api::RepairScope,
        note: String,
    },
    /// Run an action of `module` (a cluster's: a workload) on `target`
    /// from `revision`, its applied revision; replies with the run's id.
    RunAction {
        target: String,
        module: String,
        action: String,
        /// What the action is called, kept with its run.
        label: String,
        revision: String,
        /// Where it runs, for an action offering the choice.
        instances: Option<buckle_api::ActionInstances>,
        note: String,
    },
    /// Move cluster `target`'s lease to `host`, a connected host that may
    /// speak for it; its placements in flight are re-planned there.
    MoveLease {
        target: String,
        host: String,
        note: String,
    },
    /// Ask `target` (a cluster: its steward, for one `workload`'s placement
    /// when named) to check for drift now; replies with the session asked.
    CheckDrift {
        target: String,
        workload: Option<String>,
        note: String,
    },
    /// Hand a node operation to cluster `target`'s steward (see
    /// [`crate::node_ops`]); replies with the steward it was sent to. The
    /// caller has authorised it and waits for the steward's answer.
    NodeOperation {
        target: String,
        /// Names the request in the steward's answer.
        op_id: String,
        op: pb::NodeOp,
        /// The node: a name verified for the asking host.
        node: String,
        /// The host's other verified names (see [`crate::node_ops::names`]).
        aliases: Vec<String>,
        /// A join's pool; empty for the scheduler's default.
        pool: String,
        /// The revision whose fleet declares the cluster.
        revision: String,
        deadline: Option<Duration>,
    },
    /// Suspend `unit` on `target` (a host's module, a cluster's workload):
    /// pause it, then run its `@suspend` where it has one (a workload:
    /// stop its jobs); replies with that run's id, or nothing.
    Suspend {
        target: String,
        unit: String,
        /// Why; asked for, and shown with the suspended unit.
        note: String,
        /// When to look at it again: past it, the unit asks for attention.
        review_at: Option<DateTime<Utc>>,
    },
    /// Resume a suspended unit: run its `@resume` where it has one, and
    /// lift the pause once that succeeded; replies with that run's id, or
    /// nothing when the pause is lifted at once.
    ResumeUnit {
        target: String,
        unit: String,
        note: String,
    },
}

impl Command {
    fn action(&self) -> &'static str {
        match self {
            Command::Start { .. } => "rollout.start",
            Command::Approve { .. } => "rollout.approve",
            Command::Pause { .. } => "rollout.pause",
            Command::Resume { .. } => "rollout.resume",
            Command::Rollback { .. } => "rollout.rollback",
            Command::Abort { .. } => "rollout.abort",
            Command::Retry { .. } => "rollout.host.retry",
            Command::RetryFailed { .. } => "rollout.retry",
            Command::Expedite { host: Some(_), .. } => "rollout.host.expedite",
            Command::Expedite { phase: Some(_), .. } => "rollout.phase.expedite",
            Command::Expedite { .. } => "rollout.expedite",
            Command::Skip { .. } => "rollout.host.skip",
            Command::Continue { .. } => "rollout.host.continue",
            Command::Force { .. } => "rollout.host.force",
            Command::Reject { .. } => "rollout.reject",
            Command::RunAction { .. } => "host.action.run",
            Command::StartAction { .. } => "rollout.action.start",
            Command::Repair { .. } => "rollout.repair.start",
            Command::MoveLease { .. } => "target.steward.move",
            Command::CheckDrift { .. } => "host.drift.check",
            Command::NodeOperation { .. } => "target.node",
            Command::Suspend { .. } => "target.unit.suspend",
            Command::ResumeUnit { .. } => "target.unit.resume",
        }
    }
}

/// How a command failed, for the HTTP status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandErrorKind {
    NotFound,
    Conflict,
    Invalid,
    Internal,
}

/// A refused or failed command.
#[derive(Debug)]
pub struct CommandError {
    pub kind: CommandErrorKind,
    pub error: buckle_core::Error,
}

impl CommandError {
    pub(crate) fn not_found(msg: impl Into<String>) -> Self {
        Self {
            kind: CommandErrorKind::NotFound,
            error: buckle_core::error::user(
                msg.into(),
                &["Refresh the page; it may have changed."],
            ),
        }
    }
    pub(crate) fn conflict(msg: impl Into<String>, advice: &'static [&'static str]) -> Self {
        Self {
            kind: CommandErrorKind::Conflict,
            error: buckle_core::error::user(msg.into(), advice),
        }
    }
    pub(crate) fn invalid(msg: impl Into<String>, advice: &'static [&'static str]) -> Self {
        Self {
            kind: CommandErrorKind::Invalid,
            error: buckle_core::error::user(msg.into(), advice),
        }
    }
    pub(crate) fn internal(error: buckle_core::Error) -> Self {
        Self {
            kind: CommandErrorKind::Internal,
            error,
        }
    }
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.error)
    }
}

enum Input {
    Connected(Connected),
    Disconnected(String),
    Agent(String, agent_message::Msg),
    RevisionAdded(String),
    HostChanged(String),
    HostRemoved(String),
    HostRegistered(String),
    /// A drift check of `target` (a cluster or a stack; of one `unit` when
    /// it names one) found `units`, and whether putting each back deletes
    /// something.
    Drifted {
        target: String,
        unit: Option<String>,
        units: BTreeMap<String, bool>,
    },
    /// `host` reported on a cluster `target` it does not steward: its lane
    /// is released unless the lease is (again) its.
    StaleSteward {
        host: String,
        target: String,
    },
    /// A durable agent report (ApplyResult, LocalRollback) the gRPC layer
    /// stored as pending; `done` is told once the controller's reaction is
    /// persisted (and the pending copy removed), so the report can be acked.
    Durable {
        host: String,
        report_id: u64,
        msg: agent_message::Msg,
        done: Option<oneshot::Sender<bool>>,
    },
    Command {
        actor: String,
        command: Command,
        reply: oneshot::Sender<Result<String, CommandError>>,
    },
}

/// The way in: agents' messages, connection changes and operator commands.
#[derive(Clone)]
pub struct ControllerHandle {
    tx: mpsc::UnboundedSender<Input>,
}

impl std::fmt::Debug for ControllerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ControllerHandle(..)")
    }
}

impl ControllerHandle {
    /// Whether the controller still takes input (it stops with the server,
    /// or when its task ends).
    pub fn is_running(&self) -> bool {
        !self.tx.is_closed()
    }

    /// A host's session is established (its link is attached).
    pub fn connected(&self, c: Connected) {
        let _ = self.tx.send(Input::Connected(c));
    }

    /// A host's session ended.
    pub fn disconnected(&self, host: &str) {
        let _ = self.tx.send(Input::Disconnected(host.to_owned()));
    }

    /// A message from a host's agent.
    pub fn agent_message(&self, host: &str, msg: agent_message::Msg) {
        let _ = self.tx.send(Input::Agent(host.to_owned(), msg));
    }

    /// The source watcher stored a new revision.
    pub fn revision_added(&self, id: &str) {
        let _ = self.tx.send(Input::RevisionAdded(id.to_owned()));
    }

    /// An operator removed a target and its history. One may come back under
    /// its name before the controller gets to this.
    pub fn host_removed(&self, host: &str) {
        let _ = self.tx.send(Input::HostRemoved(host.to_owned()));
    }

    /// An operator changed a host's status or labels.
    pub fn host_changed(&self, host: &str) {
        let _ = self.tx.send(Input::HostChanged(host.to_owned()));
    }

    /// A drift check of cluster or stack `target` (of one `unit`, when it
    /// names one) found `units`; see [`buckle_core::plan::Plan::changed_units`].
    pub fn drifted(&self, target: &str, unit: Option<String>, units: BTreeMap<String, bool>) {
        let _ = self.tx.send(Input::Drifted {
            target: target.to_owned(),
            unit,
            units,
        });
    }

    /// `host` sent a watch report about a cluster it does not steward.
    pub fn stale_steward(&self, host: &str, target: &str) {
        let _ = self.tx.send(Input::StaleSteward {
            host: host.to_owned(),
            target: target.to_owned(),
        });
    }

    /// A durable agent report the gRPC layer stored as pending (see
    /// [`pending_report_key`]). The returned receiver resolves to `true` once
    /// the controller has persisted its reaction and removed the pending
    /// copy: only then may the report be acknowledged to the agent. It
    /// resolves to `false` (or is dropped) when the controller stops first.
    pub fn durable_report(
        &self,
        host: &str,
        report_id: u64,
        msg: agent_message::Msg,
    ) -> oneshot::Receiver<bool> {
        let (done, rx) = oneshot::channel();
        let _ = self.tx.send(Input::Durable {
            host: host.to_owned(),
            report_id,
            msg,
            done: Some(done),
        });
        rx
    }

    /// A host row was created by registration or enrolment (possibly a
    /// forgotten host coming back): refresh whether it is excluded. Its
    /// session's Welcome tells the agent its status, so nothing is pushed.
    pub fn host_registered(&self, host: &str) {
        let _ = self.tx.send(Input::HostRegistered(host.to_owned()));
    }

    /// Runs an operator command and returns the rollout id it concerned.
    pub async fn command(&self, actor: &str, command: Command) -> Result<String, CommandError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Input::Command {
                actor: actor.to_owned(),
                command,
                reply,
            })
            .map_err(|_| CommandError::internal(stopped()))?;
        rx.await.map_err(|_| CommandError::internal(stopped()))?
    }
}

fn not_saved() -> buckle_core::Error {
    buckle_core::error::system(
        "The rollout controller accepted the change but could not save it yet.",
        &[
            "The controller keeps retrying and the change takes effect once it is saved; check the server logs for the database error.",
        ],
    )
}

fn stopped() -> buckle_core::Error {
    buckle_core::error::system(
        "The rollout controller is not running.",
        &["The server is shutting down or the controller crashed; check the server logs."],
    )
}

/// The kv key under which the gRPC layer keeps a durable report until the
/// controller has persisted its reaction to it.
pub fn pending_report_key(host: &str, report_id: u64, run: &str) -> String {
    let prefix = keys::PENDING_REPORT_PREFIX;
    match run.is_empty() {
        true => format!("{prefix}{host}/{report_id}"),
        false => format!("{prefix}{host}/{report_id}/{run}"),
    }
}

/// What tells the durable report `msg` from another of the same number, which
/// a plugin may give again after a restart.
pub fn reported_run(msg: &agent_message::Msg) -> String {
    match msg {
        agent_message::Msg::Result(r) => r.run_id.clone(),
        agent_message::Msg::Action(a) => a.action_id.clone(),
        agent_message::Msg::Rollback(r) => r.at.map(|at| at.to_string()).unwrap_or_default(),
        _ => String::new(),
    }
}

/// The kv value of a pending durable report: the agent message, encoded.
pub fn encode_pending_report(host: &str, report_id: u64, msg: &agent_message::Msg) -> String {
    use prost::Message;
    let bytes = pb::AgentMessage {
        msg: Some(msg.clone()),
    }
    .encode_to_vec();
    serde_json::json!({"host": host, "report_id": report_id, "message": hex::encode(bytes)})
        .to_string()
}

/// The key that keeps removed `unit` on `target` to be let go of.
fn let_go_key(target: &str, unit: &str) -> String {
    format!("{}{target} {unit}", keys::LET_GO_PREFIX)
}

fn decode_pending_report(value: &str) -> Option<(String, u64, agent_message::Msg)> {
    use prost::Message;
    let v: serde_json::Value = serde_json::from_str(value).ok()?;
    let host = v.get("host")?.as_str()?.to_owned();
    let report_id = v.get("report_id")?.as_u64()?;
    let bytes = hex::decode(v.get("message")?.as_str()?).ok()?;
    let msg = pb::AgentMessage::decode(bytes.as_slice()).ok()?.msg?;
    Some((host, report_id, msg))
}

/// The HMAC approval token the Apply message carries.
fn non_empty(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_owned())
}

pub fn approval_token(key: &[u8; 32], rollout: &str, phase: &str, digest: &str) -> String {
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(key) else {
        return String::new();
    };
    mac.update(format!("{rollout}|{phase}|{digest}").as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// Loads live rollouts from the store and starts the controller.
pub async fn spawn(
    deps: ControllerDeps,
    cancel: CancellationToken,
) -> buckle_core::Result<(ControllerHandle, tokio::task::JoinHandle<()>)> {
    let (tx, rx) = mpsc::unbounded_channel();
    let mut controller = Controller::load(deps).await?;
    let handle = ControllerHandle { tx };
    let task = tokio::spawn(async move {
        controller.settle_own();
        // Durable reports the gRPC layer stored but whose reaction was not
        // saved before the server stopped (they were never acked: the ack
        // waits for that checkpoint). Replay them before any other input.
        for (host, report_id, msg) in std::mem::take(&mut controller.replay) {
            tracing::info!(buckle.host = %host, report = report_id, "replaying a durable report stored before a restart");
            controller
                .handle(Input::Durable {
                    host,
                    report_id,
                    msg,
                    done: None,
                })
                .await;
        }
        controller.drive().await;
        controller.flush().await;
        controller.run(rx, cancel).await;
    });
    Ok((handle, task))
}

struct Live {
    record: RolloutRecord,
    /// Its rows. One never leaves, nor changes what it is of.
    hosts: Vec<RolloutHostRecord>,
    /// Where each row is, by its target and then its workload.
    places: HashMap<String, HashMap<String, usize>>,
    approvals: Vec<ApprovalRecord>,
    revision: Arc<Revision>,
    span: Span,
    phase_spans: HashMap<usize, Span>,
    host_spans: HashMap<String, Span>,
    dirty: bool,
    dirty_hosts: BTreeSet<usize>,
    /// How the rollout stood when its rows last told their placements.
    told: Option<Stands>,
    /// It was laid out since the last checkpoint: what an earlier rollout was
    /// still to bring somewhere is for this one to say.
    fresh: bool,
}

/// What a row's own words depend on besides the row
/// ([`Controller::words_of`]).
#[derive(Debug, PartialEq)]
struct Stands {
    state: RolloutState,
    stragglers_open: bool,
    phases: Vec<PhaseState>,
    approvals: usize,
}

impl Live {
    /// The first row of `host` (a host has one; a cluster rolled by
    /// placements has one per workload, so this says whether the target has
    /// a row at all).
    fn find(&self, host: &str) -> Option<usize> {
        self.hosts.iter().position(|h| h.host == host)
    }

    /// The row of `host` with `workload` (empty: the host's own, or the
    /// whole cluster's).
    fn find_row(&self, host: &str, workload: &str) -> Option<usize> {
        self.places.get(host)?.get(workload).copied()
    }

    /// Adds rows after those it has.
    fn add_rows(&mut self, rows: impl IntoIterator<Item = RolloutHostRecord>) {
        for row in rows {
            let of = self.places.entry(row.host.clone()).or_default();
            of.entry(row.workload.clone()).or_insert(self.hosts.len());
            self.hosts.push(row);
        }
    }

    /// The row a report from `host` is about: the host's own, or, when the
    /// report names a `target`, that stack's or cluster's row (the placement
    /// of `workload`, or the whole target's when it names none) while `host`
    /// is its executor (a report from an executor since replaced is not its).
    fn find_target(&self, host: &str, target: &str, workload: &str) -> Option<usize> {
        if target.is_empty() {
            return self.find(host);
        }
        self.hosts.iter().position(|h| {
            h.host == target
                && h.workload == workload
                && h.runtime.kind.is_executed()
                && h.runtime.executor.as_deref() == Some(host)
        })
    }

    /// The row a key from a names list (`host`, or `cluster/workload`)
    /// stands for.
    fn find_key(&self, key: &str) -> Option<usize> {
        let (host, workload) = buckle_api::split_placement_key(key);
        self.find_row(host, workload.unwrap_or_default())
    }

    /// Every row of `host` (one for a host; one per placement for a cluster).
    fn rows_of(&self, host: &str) -> Vec<usize> {
        (0..self.hosts.len())
            .filter(|&i| self.hosts[i].host == host)
            .collect()
    }

    /// Whether `host` has a part in the rollout already. What a removed
    /// target did is not a part of one that came back under its name.
    fn takes_part(&self, host: &str) -> bool {
        self.hosts
            .iter()
            .any(|h| h.host == host && !h.runtime.former)
    }

    /// Adds `row`, in the place of what a removed target of its name left.
    fn place(&mut self, row: RolloutHostRecord) -> usize {
        let hi = match self.find_row(&row.host, &row.workload) {
            Some(hi) => {
                self.hosts[hi] = row;
                hi
            }
            None => {
                self.add_rows([row]);
                self.hosts.len() - 1
            }
        };
        self.dirty_hosts.insert(hi);
        hi
    }

    /// The revision cluster `cluster` has converged on through this rollout,
    /// once every placement row of it is healthy (or every one rolled back:
    /// the previous stable revision). `None` while they are still going, or
    /// when the cluster is rolled as one row (its result says so itself).
    fn stands(&self) -> Stands {
        let runtime = &self.record.runtime;
        Stands {
            state: self.record.state,
            stragglers_open: runtime.stragglers_open,
            phases: runtime.phases.iter().map(|p| p.state).collect(),
            approvals: self.approvals.len(),
        }
    }

    fn cluster_converged(&self, cluster: &str) -> Option<String> {
        let rows: Vec<&RolloutHostRecord> = self
            .hosts
            .iter()
            .filter(|h| h.host == cluster && h.runtime.kind == TargetKind::Workload)
            .collect();
        let first = rows.first()?;
        if rows.iter().all(|h| h.state == HostPhase::Healthy) {
            return Some(first.runtime.revision.clone());
        }
        if rows.iter().all(|h| h.state == HostPhase::RolledBack) {
            return self.record.runtime.previous_stable.clone();
        }
        None
    }

    fn phase_hosts(&self, phase: usize) -> Vec<usize> {
        (0..self.hosts.len())
            .filter(|&i| self.hosts[i].runtime.phase_index == Some(phase))
            .collect()
    }

    fn stragglers_index(&self) -> Option<usize> {
        self.record
            .runtime
            .phases
            .iter()
            .position(|p| p.virtual_stage)
    }
}

enum Out {
    /// Boxed: a `ServerMessage` is large next to the other variant.
    Msg(String, Box<ServerMessage>),
    AssignAndPlan {
        /// The session the messages travel over: the host, or a cluster's executor.
        session: String,
        /// The target the plan is for; empty for the host itself.
        target: String,
        /// The placement the plan is for; empty for the whole target.
        workload: String,
        revision: String,
        stable: bool,
        /// The units to plan (see [`Controller::row_select`]).
        units: Vec<String>,
    },
    /// Work for a cluster over its executor's session, sent behind a
    /// targeted Assign of the revision it concerns: the executor keeps
    /// nothing about the cluster between instructions.
    Targeted {
        session: String,
        target: String,
        /// The placement the message is scoped to; empty for the whole cluster.
        workload: String,
        msg: Box<ServerMessage>,
    },
    /// The cluster's lease to its steward: a targeted Assign of the applied
    /// revision (when there is one), then the Lease.
    Lease { session: String, target: String },
}

/// Whether what a row's current step needs lets it start.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Gate {
    Open,
    /// Something it needs is still on its way.
    Wait(String),
    /// Something it needs will not get there in this phase (offline,
    /// missed, or in a later phase and not running): the row misses its
    /// phase and converges in the stragglers stage.
    Hold(String),
    /// Something it needs failed: it waits for an operator.
    Blocked(String),
    /// A need outside its phase is not running, under
    /// `dependencies.across_phases: refuse`: the row fails.
    Refused(String),
}

/// One target a row waits for, as the rollout stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PredState {
    Met,
    Pending,
    /// Not coming in this phase: offline, missed, or failed within what
    /// its modules tolerate.
    Away,
    /// Outside the row's phase (a later one, or no row) and not running.
    Outside,
    Failed,
}

/// A few names in words, and how many more there are: a wait on a large
/// group stays a line.
pub(crate) fn some_of(names: &[String]) -> String {
    const SHOWN: usize = 3;
    let mut shown: Vec<String> = names.iter().take(SHOWN).cloned().collect();
    if names.len() > SHOWN {
        shown.push(format!("{} more", names.len() - SHOWN));
    }
    shown.join(", ")
}

/// How the one that holds cluster `t`'s lease is named: a plugin, unless the
/// target is of a driver that Buckle's agent brings.
fn steward_word(t: &crate::store::HostRecord) -> &'static str {
    let kind = t
        .cluster
        .as_ref()
        .map(|c| crate::targets::core_kind(&c.spec.kind));
    match kind.map(Driver::from) {
        Some(Driver::Outside(_)) => "its plugin",
        _ => "its agent",
    }
}

/// What a rollout says of cluster `t` whose steward `s` is away.
fn away_since(t: &crate::store::HostRecord, s: &crate::store::HostRecord) -> String {
    let who = format!("{} {}", steward_word(t), s.id);
    let offline = s.connection == buckle_api::Connection::Offline;
    let since =
        (offline || s.status == HostStatus::Active).then(|| s.last_seen.unwrap_or(s.first_seen));
    buckle_api::status::away(&who, since)
}

/// Why cluster `t`, which has a steward if it is `led`, cannot take work, if
/// it cannot. `away` is the one that held its lease, where that is not
/// connected now. `out` names the machines that the rollout drained.
pub(super) fn not_ready(
    t: &crate::store::HostRecord,
    led: bool,
    away: Option<&crate::store::HostRecord>,
    out: &BTreeSet<String>,
) -> Option<String> {
    if t.reachable == Some(false) {
        // What it said before its steward went away says nothing about now.
        if let Some(away) = away {
            return Some(away_since(t, away));
        }
        let error = t.reachable_error.clone();
        return Some(error.unwrap_or_else(|| "it does not answer".to_owned()));
    }
    if t.reachable.is_none() && led {
        return Some(format!("{} has yet to look at it", steward_word(t)));
    }
    let taking = t.machines.iter().flatten().filter(|m| m.available);
    let mut taking = taking.peekable();
    if t.waiting.is_none()
        && taking.peek().is_some()
        && taking.all(|m| out.contains(&m.name.to_ascii_lowercase()))
    {
        return Some("this rollout drained its last machine".to_owned());
    }
    t.waiting.clone()
}

/// Why a cluster without a steward cannot take work.
const NO_AGENT: &str = "no up-to-date agent that may serve it is connected";

/// The same for one of a driver that Buckle does not come with.
const NO_PLUGIN: &str = "no connected plugin has its driver and is selected by its `served_by`";

/// Why the clusters of a phase cannot take work, by cluster, and what is said
/// of those whose steward is away.
#[derive(Default)]
struct Unready {
    unready: BTreeMap<String, String>,
    away: BTreeMap<String, String>,
}

fn not_ready_yet(cluster: &str, why: &str) -> String {
    format!("{cluster} is not ready: {why}")
}

/// Counts a target that starts against the `parallel` of everything it
/// runs.
fn take_places(usage: &mut HashMap<String, Usage>, runs: &[String]) {
    for key in runs {
        if let Some(u) = usage.get_mut(key) {
            u.in_flight += 1;
            u.queued = u.queued.saturating_sub(1);
        }
    }
}

/// The members (active hosts and clusters, and stacks) of each fleet group a
/// `needs` of `revision` names, as the targets' latest facts place them.
fn group_members(
    revision: &Revision,
    targets: &[(crate::store::HostRecord, Arc<serde_json::Value>)],
) -> BTreeMap<String, Vec<String>> {
    use buckle_core::model::Need;
    let needed: BTreeSet<String> = revision
        .modules
        .iter()
        .flat_map(|m| m.config.needs.clone())
        .chain(
            revision
                .workloads
                .iter()
                .flat_map(|w| w.config.needs.clone()),
        )
        .chain(
            revision
                .fleet
                .fleet
                .clusters
                .values()
                .flat_map(|c| c.needs.clone()),
        )
        .chain(revision.stacks.iter().flat_map(|s| s.needs(revision)))
        .filter_map(|n| match n {
            Need::Group(g) => Some(g),
            _ => None,
        })
        .collect();
    let mut members: BTreeMap<String, Vec<String>> =
        needed.iter().map(|g| (g.clone(), Vec::new())).collect();
    if needed.is_empty() {
        return members;
    }
    for (host, facts) in targets {
        if host.status != HostStatus::Active || !host.has_machine() {
            continue;
        }
        let ctx = crate::fleet::record_context(host, facts, &revision.fleet);
        for group in ctx.groups.iter().filter(|g| needed.contains(*g)) {
            members
                .entry(group.clone())
                .or_default()
                .push(host.id.clone());
        }
    }
    for stack in &revision.stacks {
        let ctx = buckle_core::engine::stack_context(revision, &stack.config);
        for group in ctx.groups.iter().filter(|g| needed.contains(*g)) {
            members
                .entry(group.clone())
                .or_default()
                .push(buckle_core::stacks::target(&stack.config.name));
        }
    }
    members
}

/// One workload placement of a cluster, as the freeze lays it out.
struct Placement {
    workload: String,
    /// The phase its labels (and the cluster's) select; `None` when none does.
    phase: Option<usize>,
    /// The workload left the configuration since the cluster's applied
    /// revision: the placement removes what it owned.
    removal: bool,
    /// Placements of the cluster that must finish first (a removal's
    /// dependents, by the applied revision's `needs`).
    after: Vec<String>,
}

/// The outcome of looking for a cluster's executor: its steward, the host
/// agent holding its lease.
enum Pick {
    /// This host speaks for the cluster.
    Executor(String),
    /// No connected, capable host matches the cluster's `executors`.
    None,
}

/// How often the controller re-evaluates which host stewards each cluster
/// when nothing (a connect, a disconnect, a host change) prompts it.
const LEASE_INTERVAL: Duration = Duration::from_secs(30);

/// How far ahead of its end a bake has to be cut short for its agent to be
/// told (one that ends on time stops by itself).
const BAKE_STOP_MARGIN: Duration = Duration::from_secs(5);

/// A stack, as the controller goes by it.
#[derive(Debug, Clone, PartialEq)]
struct KnownStack {
    info: buckle_api::StackInfo,
    /// What it last applied; `None` before the first time.
    applied: Option<String>,
}

impl KnownStack {
    /// The stack of `record`, by its id.
    fn of(record: crate::store::HostRecord) -> (String, Self) {
        let known = Self {
            info: record.stack.unwrap_or_default(),
            applied: record.applied_revision,
        };
        (record.id, known)
    }
}

struct Controller {
    store: Store,
    link: Arc<dyn HostLink>,
    clock: Arc<dyn Clock>,
    events: EventBus,
    revisions: Arc<RevisionCache>,
    secrets: ServerSecrets,
    key: [u8; 32],
    options: ControllerOptions,
    live: Vec<Live>,
    outbox: Vec<Out>,
    audits: Vec<NewAudit>,
    /// Action runs to store with the next checkpoint, before the messages
    /// that start them are sent.
    new_runs: Vec<crate::store::RunRecord>,
    stable: Option<String>,
    stable_dirty: bool,
    excluded: HashSet<String>,
    /// The suspended units (`paused_units`), by (target, unit): a host's
    /// module, a cluster's workload.
    paused: HashSet<(String, String)>,
    /// `@resume` runs under way, by run id: who resumed the unit, and why.
    /// The pause is lifted when one succeeds.
    resuming: HashMap<String, (String, String)>,
    /// Hosts this controller has seen connect and not yet seen disconnect.
    /// A dropped session leaves the link before its disconnect reaches the
    /// controller; until then the host is not taken for offline.
    online: HashSet<String>,
    /// The boot each host's current (or last) session runs in.
    boot_ids: HashMap<String, String>,
    /// Each host's tailnet DNS name as its last session verified it, for
    /// naming its node to a cluster's steward.
    dns_names: HashMap<String, String>,
    /// Each cluster's steward and each stack's runner (kv
    /// `executor/<target>`): the host agent holding the target's lease,
    /// which watches it and runs its rows. Sticky: it stays while the host
    /// qualifies.
    executors: BTreeMap<String, String>,
    /// Clusters whose steward changed since the last checkpoint.
    executors_dirty: BTreeSet<String>,
    /// Clusters whose steward (or lack of one) is to be written to their
    /// record with the next checkpoint.
    stewards_dirty: BTreeMap<String, Option<String>>,
    /// Clusters whose Lease is (re)sent to their steward with the next
    /// checkpoint: new or moved leases, reconnects, a new applied revision.
    lease_resend: BTreeSet<String>,
    /// Leases are re-evaluated on the next drive pass (a connect, a
    /// disconnect, a host or cluster change) rather than at `leases_due`.
    leases_dirty: bool,
    /// When leases are next re-evaluated unprompted.
    leases_due: DateTime<Utc>,
    /// Since when each cluster's steward has been disconnected; past the
    /// disconnect timeout the lease moves.
    steward_away: BTreeMap<String, DateTime<Utc>>,
    /// Each cluster target's spec as last loaded (its `executors` and
    /// `hosts` selectors), for the executor pick and the stage layout.
    clusters: HashMap<String, buckle_api::ClusterSpec>,
    /// Each stack as last loaded, by target id.
    stacks: HashMap<String, KnownStack>,
    /// Why no host can run a stack, for those none can.
    no_runner: HashMap<String, String>,
    /// What each unit last applied on each target.
    applied: placements::Applied,
    /// What the last checkpoint had each placement's row say of it.
    said: HashMap<(String, String), Option<buckle_api::Status>>,
    /// What drifted and may be repaired unasked.
    drifted: repair::Drifted,
    /// What a revision's units are made of, for the one last asked about.
    unit_inputs: Option<(
        String,
        Arc<HashMap<String, buckle_core::engine::UnitInputs>>,
    )>,
    /// Stacks destroyed, and still to be forgotten (see
    /// [`Controller::retire_stack`]).
    destroyed: Vec<String>,
    /// Outside units removed, each by its target and id, whose states are still
    /// to be archived (see [`Controller::archive_removed`]).
    let_go: Vec<(String, String)>,
    /// Of [`Self::let_go`], those the next checkpoint is to keep, so that a
    /// restart before their states are archived does not lose them.
    let_go_dirty: Vec<(String, String)>,
    /// Where stacks' states are kept.
    states: Option<crate::stacks::States>,
    /// Each host's status and effective labels as last seen, so a host
    /// update that changes neither (e.g. notes) is not acted on.
    host_seen: HashMap<String, (HostStatus, BTreeMap<String, String>)>,
    /// The last checkpoint failed: retry it at this time.
    flush_retry: Option<DateTime<Utc>>,
    /// Consecutive failed checkpoints (for the retry backoff).
    flush_failures: u32,
    /// Durable reports already reacted to by this process, by (host, id).
    consumed: HashSet<(String, u64, String)>,
    /// Keys (pending reports, units let go of) to delete with the next
    /// checkpoint.
    pending_clear: Vec<String>,
    /// Waiting for the next successful checkpoint to ack their reports.
    ack_waiters: Vec<oneshot::Sender<bool>>,
    /// Pending durable reports found on load, replayed before any input.
    replay: Vec<(String, u64, agent_message::Msg)>,
    /// This run of the server: what tells it from the one that sent the
    /// apply of its own placement.
    boot: String,
    /// The store was put back to the snapshot from before an upgrade when
    /// this server started (it is an older one, back).
    restored: Option<crate::store::Restored>,
}

fn msg(m: server_message::Msg) -> ServerMessage {
    ServerMessage { msg: Some(m) }
}

/// The Terraform target that stack `record` runs on.
fn runner_target(record: &crate::store::HostRecord) -> pb::ClusterTarget {
    pb::ClusterTarget {
        kind: buckle_core::model::Driver::Terraform.to_string(),
        name: record
            .stack
            .as_ref()
            .map(|s| s.runner.clone())
            .unwrap_or_default(),
        ..Default::default()
    }
}

/// Names `target` (and the placement `workload`, when the message is scoped
/// to one) on a message bound for a cluster's executor. An empty target
/// names the host itself and leaves the message as it is.
fn stamp_target(mut m: ServerMessage, target: &str, workload: &str) -> ServerMessage {
    if target.is_empty() {
        return m;
    }
    let (t, w): (&mut String, &mut String) = match &mut m.msg {
        Some(server_message::Msg::Assign(a)) => (&mut a.target, &mut a.workload),
        Some(server_message::Msg::Plan(p)) => (&mut p.target, &mut p.workload),
        Some(server_message::Msg::Apply(a)) => (&mut a.target, &mut a.workload),
        Some(server_message::Msg::Rollback(r)) => (&mut r.target, &mut r.workload),
        Some(server_message::Msg::Health(h)) => (&mut h.target, &mut h.workload),
        Some(server_message::Msg::Action(a)) => (&mut a.target, &mut a.workload),
        _ => return m,
    };
    *t = target.to_owned();
    *w = workload.to_owned();
    m
}

/// How a report from `agent` names its row: the agent's host, or the cluster
/// `target` it executes for (`cluster/workload` for a placement).
fn report_key(agent: &str, target: &str, workload: &str) -> String {
    if target.is_empty() {
        agent.to_owned()
    } else {
        buckle_api::placement_key(target, Some(workload))
    }
}

/// What an approval of `plan` covers besides that very plan: any with the same
/// resources and actions. A stack's binds everything in it, since Terraform
/// cannot take back what new content under an old approval would do.
fn intent_digest(kind: TargetKind, plan: &PlanResult) -> Option<String> {
    (kind != TargetKind::Stack)
        .then(|| non_empty(&plan.approval_digest))
        .flatten()
}

fn timestamp(t: DateTime<Utc>) -> prost_types::Timestamp {
    prost_types::Timestamp {
        seconds: t.timestamp(),
        nanos: t.timestamp_subsec_nanos() as i32,
    }
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn check_name(r: &pb::HealthResult) -> String {
    format!("{}/{}", r.module, r.check)
}

/// A required, failing (not unknown), non-waived check.
fn is_failure(r: &pb::HealthResult, waived: &[String]) -> bool {
    r.required && !r.passed && !r.unknown && !waived.contains(&check_name(r))
}

/// A host a rollback applies the previous stable revision to: one this
/// rollout sent an Apply, unless an operator excluded (skipped) it. Never a
/// stack: undoing it may delete what it made, which is for a plan of its own
/// to show and an operator to approve.
fn rollback_target(h: &RolloutHostRecord) -> bool {
    h.runtime.applied
        && !h.runtime.former
        && h.state != HostPhase::Skipped
        && h.runtime.kind != TargetKind::Stack
}

/// Host states that wait on the agent: the disconnect clock starts for them
/// on load (after a restart) and when their session drops, so a host still
/// to plan or apply is not taken for offline, and missed, inside the
/// reconnect grace. A rebooting host is meant to be away: its reboot
/// timeout bounds the wait instead.
fn awaits_reconnect(state: HostPhase) -> bool {
    state != HostPhase::Rebooting
        && (state.in_flight()
            || matches!(
                state,
                HostPhase::RollingBack | HostPhase::PlanPending | HostPhase::Planned
            ))
}

/// Row `h`'s own minimum bake, in seconds: none (one health reading, unless what its
/// run changed sets a `bake`); a rollout from before the phase window: its
/// phase's `bake`.
fn phase_bake(phases: &[PhaseRuntime], h: &RolloutHostRecord) -> u64 {
    h.runtime
        .phase_index
        .and_then(|i| phases.get(i))
        .map(|p| p.target_bake_seconds.unwrap_or(p.bake_seconds))
        .unwrap_or(0)
}

/// When phase `p`'s window closes: its `bake` counted from the last apply
/// of a target it changed (their own bakes overlap it). `None` when nothing
/// it changed applied, an operator ended it, or the rollout predates it.
fn phase_window(live: &Live, p: usize) -> Option<DateTime<Utc>> {
    let phase = live.record.runtime.phases.get(p)?;
    if phase.target_bake_seconds.is_none() || phase.window_ended || phase.bake_seconds == 0 {
        return None;
    }
    let last = live
        .hosts
        .iter()
        .filter(|h| h.runtime.phase_index == Some(p) && h.runtime.applied)
        .filter(|h| !matches!(h.state, HostPhase::Skipped | HostPhase::Missed))
        .filter(|h| !limits::unchanged(h))
        .filter_map(|h| h.runtime.applied_at)
        .max()?;
    Some(last + chrono::Duration::seconds(phase.bake_seconds as i64))
}

/// Row `h`'s bake window before any reboot: what its step resolved to,
/// else its phase's.
fn row_bake(phases: &[PhaseRuntime], h: &RolloutHostRecord) -> u64 {
    h.runtime
        .bake
        .as_ref()
        .map_or_else(|| phase_bake(phases, h), |b| b.seconds)
}

/// Whether row `h`'s bake reads its health: it has a window, or its run
/// changed something (a target with no `bake` of its own is healthy once one
/// reading after its apply passes; its phase's window covers the rest).
fn row_reads_health(phases: &[PhaseRuntime], h: &RolloutHostRecord) -> bool {
    row_bake(phases, h) > 0 || h.runtime.bake.as_ref().is_some_and(|w| !w.unchanged)
}

/// The shortest bake after a reboot, so that services coming up get checked.
const MIN_POST_REBOOT_BAKE: u64 = 60;

fn duration_of(d: Option<&prost_types::Duration>) -> chrono::Duration {
    d.map(|d| chrono::Duration::seconds(d.seconds) + chrono::Duration::nanoseconds(d.nanos as i64))
        .unwrap_or_default()
}

fn traceparent_of(span: &Span) -> Option<String> {
    use tracing_batteries::prelude::{OpenTelemetrySpanExt, get_text_map_propagator};
    let cx = span.context();
    let mut map: HashMap<String, String> = HashMap::new();
    get_text_map_propagator(|p| p.inject_context(&cx, &mut map));
    map.remove("traceparent").filter(|s| !s.is_empty())
}

fn trace_id_of(span: &Span) -> Option<String> {
    use tracing_batteries::prelude::{OpenTelemetrySpanExt, TraceContextExt};
    let cx = span.context();
    let sc = cx.span().span_context().clone();
    sc.is_valid().then(|| sc.trace_id().to_string())
}

fn run_span(id: &str, revision: &str, traceparent: Option<&str>) -> Span {
    use tracing_batteries::prelude::{OpenTelemetrySpanExt, get_text_map_propagator};
    let span = tracing::info_span!(parent: None, "rollout.run", buckle.rollout = %id, buckle.revision = %revision);
    if let Some(tp) = traceparent {
        let mut map: HashMap<String, String> = HashMap::new();
        map.insert("traceparent".into(), tp.to_owned());
        let parent = get_text_map_propagator(|p| p.extract(&map));
        let _ = span.set_parent(parent);
    }
    span
}

/// The row of this server's own placement, now healthy, when `record` is the
/// rollout that upgraded the server from 2.x: everything else in it had
/// finished or waits for a target that is not there (the server's own row
/// starts only then), and that row was being applied when the new server
/// started. No newer server can read its revision, so none could plan it
/// again to confirm, or the rest of it later.
fn upgraded_by(
    record: &RolloutRecord,
    hosts: &mut [RolloutHostRecord],
    own: Option<&OwnPlacement>,
    now: DateTime<Utc>,
) -> Option<Vec<RolloutHostRecord>> {
    let own = own?;
    let is_own = |h: &RolloutHostRecord| h.host == own.target && h.workload == own.workload;
    let done = |h: &RolloutHostRecord| {
        matches!(
            h.state,
            HostPhase::Healthy
                | HostPhase::Skipped
                | HostPhase::Missed
                | HostPhase::PlanPending
                | HostPhase::Planned
        )
    };
    if record.is_terminal() || !hosts.iter().all(|h| is_own(h) || done(h)) {
        return None;
    }
    let row = hosts
        .iter_mut()
        .find(|h| is_own(h) && matches!(h.state, HostPhase::Applying | HostPhase::Baking))?;
    row.state = HostPhase::Healthy;
    row.runtime.applied = true;
    row.updated_at = now;
    let mut settled = vec![row.clone()];
    for row in hosts {
        if matches!(row.state, HostPhase::PlanPending | HostPhase::Planned) {
            row.state = HostPhase::Missed;
            row.updated_at = now;
            settled.push(row.clone());
        }
    }
    Some(settled)
}

impl Controller {
    async fn load(deps: ControllerDeps) -> buckle_core::Result<Self> {
        let (records, stable, excluded, stacks) = deps
            .store
            .call(|db| {
                let live = db.rollouts().live()?;
                let mut out = Vec::new();
                for r in live {
                    let hosts = db.rollouts().hosts(&r.id)?;
                    let approvals = db.approvals().for_rollout(&r.id)?;
                    out.push((r, hosts, approvals));
                }
                let all = db.hosts().list()?;
                let paused: HashSet<(String, String)> = db
                    .paused()
                    .list()?
                    .into_iter()
                    .map(|u| (u.target, u.unit))
                    .collect();
                let stacks = db.hosts().stacks()?;
                let excluded: HashSet<String> = all
                    .iter()
                    .chain(&stacks)
                    .filter(|h| h.status != HostStatus::Active)
                    .map(|h| h.id.clone())
                    .collect();
                let seen: HashMap<String, (HostStatus, BTreeMap<String, String>)> = all
                    .iter()
                    .map(|h| (h.id.clone(), (h.status, h.effective_labels())))
                    .collect();
                let pending = db.kv().with_prefix(keys::PENDING_REPORT_PREFIX)?;
                let let_go = db.kv().with_prefix(keys::LET_GO_PREFIX)?;
                let executors: BTreeMap<String, String> = db
                    .kv()
                    .with_prefix(keys::EXECUTOR_PREFIX)?
                    .into_iter()
                    .map(|(k, v)| (k[keys::EXECUTOR_PREFIX.len()..].to_owned(), v))
                    .collect();
                Ok((
                    out,
                    db.kv().get(keys::STABLE_REVISION)?,
                    (excluded, seen, (pending, let_go), executors, paused),
                    (stacks, db.placements().all()?),
                ))
            })
            .await?;
        let (stacks, applied) = stacks;
        let (excluded, host_seen, (pending, let_go), executors, paused) = excluded;
        let let_go: Vec<(String, String)> = let_go
            .into_iter()
            .filter_map(|(key, value)| {
                let unit = serde_json::from_str(&value).ok();
                if unit.is_none() {
                    tracing::warn!(key = %key, "a removed unit to archive the state of could not be decoded; ignoring it");
                }
                unit
            })
            .collect();
        let stacks = stacks.into_iter().map(KnownStack::of).collect();
        let mut replay = Vec::new();
        for (key, value) in pending {
            match decode_pending_report(&value) {
                Some(r) => replay.push(r),
                None => {
                    tracing::warn!(key = %key, "a pending durable report could not be decoded; ignoring it")
                }
            }
        }
        // Oldest first (report ids are monotonic per agent).
        replay.sort_by_key(|(_, id, _)| *id);
        let now = deps.clock.now();
        let mut live = Vec::new();
        let mut unloadable: Vec<(RolloutRecord, Vec<RolloutHostRecord>, NewAudit)> = Vec::new();
        let mut stable = stable;
        for (mut record, mut hosts, approvals) in records {
            let revision = match deps.revisions.load(&record.revision).await {
                Ok(r) => r,
                Err(e) => {
                    // It can never make progress: end it, saying why, rather
                    // than leaving it looking live for ever.
                    let old_layout = buckle_core::engine::is_old_layout(&e);
                    let why = if old_layout {
                        format!(
                            "revision {} is in the repository layout of Buckle 2, which this server does not read",
                            short(&record.revision)
                        )
                    } else {
                        tracing::error!(rollout = %record.id, error = %e, "a live rollout's revision could not be loaded; ending it");
                        format!(
                            "revision {} could not be loaded at start-up: {}",
                            short(&record.revision),
                            e.description()
                        )
                    };
                    let from = crate::store::rollouts::state_str(record.state);
                    let own = (old_layout && deps.store.restored().is_none())
                        .then(|| upgraded_by(&record, &mut hosts, deps.options.own.as_ref(), now))
                        .flatten();
                    let (action, message) = if record.state == RolloutState::Completed {
                        // Only its stragglers stage was open.
                        (
                            "rollout.stragglers.closed",
                            format!("stragglers stage closed: {why}"),
                        )
                    } else if own.is_some() {
                        record.state = RolloutState::Completed;
                        record.finished_at = Some(now);
                        stable = Some(record.revision.clone());
                        (
                            "rollout.completed",
                            format!(
                                "rollout {from} → completed: it ended by upgrading this server to {}, which is up",
                                deps.options.version
                            ),
                        )
                    } else {
                        record.state = RolloutState::Aborted;
                        record.finished_at = Some(now);
                        record.runtime.end_reason = Some(why.clone());
                        record.runtime.refused = true;
                        (
                            "rollout.aborted",
                            format!("rollout {from} → aborted: {why}"),
                        )
                    };
                    record.runtime.stragglers_open = false;
                    if record.state == RolloutState::Completed {
                        for phase in &mut record.runtime.phases {
                            phase.state = PhaseState::Done;
                        }
                    }
                    let to = crate::store::rollouts::state_str(record.state);
                    let audit = NewAudit {
                        at: now,
                        actor: "controller".into(),
                        action: action.into(),
                        outcome: "ok".into(),
                        subject: Some(record.id.clone()),
                        message,
                        detail: Some(serde_json::json!({"from": from, "to": to})),
                        trace_id: record.runtime.trace_id.clone(),
                    };
                    unloadable.push((record, own.unwrap_or_default(), audit));
                    continue;
                }
            };
            // Every session is gone after a restart: start the disconnect clock
            // for hosts that are waiting on an agent, and for hosts still to
            // plan or apply, so they are not taken for offline (and missed)
            // before their agents had a chance to reconnect.
            let mut dirty_hosts = BTreeSet::new();
            let gate_pending: HashSet<String> = record
                .runtime
                .phases
                .iter()
                .filter_map(|p| p.gate.as_ref())
                .flat_map(|g| g.pending.keys().cloned())
                .collect();
            for (i, h) in hosts.iter_mut().enumerate() {
                if (awaits_reconnect(h.state) || gate_pending.contains(&h.host))
                    && h.runtime.disconnected_at.is_none()
                {
                    h.runtime.disconnected_at = Some(now);
                    dirty_hosts.insert(i);
                }
            }
            let span = run_span(
                &record.id,
                &record.revision,
                record.runtime.traceparent.as_deref(),
            );
            let mut loaded = Live {
                record,
                hosts: Vec::new(),
                places: HashMap::new(),
                approvals,
                revision,
                span,
                phase_spans: HashMap::new(),
                host_spans: HashMap::new(),
                dirty: false,
                dirty_hosts,
                told: None,
                fresh: false,
            };
            loaded.add_rows(hosts);
            live.push(loaded);
        }
        if !unloadable.is_empty() {
            let stable = stable.clone();
            deps.store
                .transaction(move |db| {
                    for (r, own, a) in &unloadable {
                        db.rollouts().save(r)?;
                        for h in own {
                            db.rollouts().save_host(h)?;
                        }
                        db.audit().add(a)?;
                    }
                    if let Some(stable) = &stable {
                        db.kv().set(keys::STABLE_REVISION, stable)?;
                    }
                    Ok(())
                })
                .await?;
        }
        Ok(Self {
            boot: new_id(),
            restored: deps.store.restored().cloned(),
            store: deps.store,
            link: deps.link,
            clock: deps.clock,
            events: deps.events,
            revisions: deps.revisions,
            secrets: deps.secrets,
            key: deps.approval_key,
            options: deps.options,
            live,
            outbox: Vec::new(),
            new_runs: Vec::new(),
            audits: Vec::new(),
            stable,
            stable_dirty: false,
            excluded,
            paused,
            resuming: HashMap::new(),
            online: HashSet::new(),
            boot_ids: HashMap::new(),
            dns_names: HashMap::new(),
            executors,
            executors_dirty: BTreeSet::new(),
            stewards_dirty: BTreeMap::new(),
            lease_resend: BTreeSet::new(),
            leases_dirty: true,
            leases_due: now,
            steward_away: BTreeMap::new(),
            clusters: HashMap::new(),
            stacks,
            no_runner: HashMap::new(),
            applied: placements::Applied::new(applied),
            said: HashMap::new(),
            unit_inputs: None,
            destroyed: Vec::new(),
            let_go,
            let_go_dirty: Vec::new(),
            drifted: Default::default(),
            states: deps.states,
            host_seen,
            flush_retry: None,
            flush_failures: 0,
            consumed: HashSet::new(),
            pending_clear: Vec::new(),
            ack_waiters: Vec::new(),
            replay,
        })
    }

    async fn run(&mut self, mut rx: mpsc::UnboundedReceiver<Input>, cancel: CancellationToken) {
        loop {
            let deadline = self.next_deadline();
            let input = tokio::select! {
                _ = cancel.cancelled() => break,
                i = rx.recv() => match i {
                    Some(i) => Some(i),
                    None => break,
                },
                _ = async {
                    match deadline {
                        Some(d) => self.clock.sleep_until(d).await,
                        None => std::future::pending::<()>().await,
                    }
                } => None,
            };
            if let Some(input) = input {
                self.handle(input).await;
            }
            self.drive().await;
            self.flush().await;
        }
    }

    fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    fn connected(&self, host: &str) -> bool {
        self.link.is_connected(host)
    }

    fn eligible(&self, host: &str) -> bool {
        self.connected(host) && !self.excluded.contains(host)
    }

    /// The session row `hi`'s messages travel over: the host itself, or the
    /// executor picked for a cluster (`None` while it has none).
    fn row_session(&self, ri: usize, hi: usize) -> Option<String> {
        let h = &self.live[ri].hosts[hi];
        match h.runtime.kind {
            TargetKind::Host => Some(h.host.clone()),
            TargetKind::Cluster | TargetKind::Workload | TargetKind::Stack => {
                h.runtime.executor.clone()
            }
        }
    }

    /// Whether row `hi`'s session is connected and its connect has been
    /// handled here (a bake counts a host as back only once its reconnect
    /// re-asked it to report, not the instant its session appears).
    fn row_back(&self, ri: usize, hi: usize) -> bool {
        self.row_session(ri, hi)
            .is_some_and(|s| self.connected(&s) && self.online.contains(&s))
    }

    /// Whether row `hi` can be reached now.
    fn row_connected(&self, ri: usize, hi: usize) -> bool {
        self.row_session(ri, hi).is_some_and(|s| self.connected(&s))
    }

    /// Whether row `hi` may be sent work: not excluded, and its session is
    /// connected and not excluded either.
    fn row_eligible(&self, ri: usize, hi: usize) -> bool {
        !self.excluded.contains(&self.live[ri].hosts[hi].host)
            && !self.row_paused(ri, hi)
            && self.row_session(ri, hi).is_some_and(|s| self.eligible(&s))
    }

    /// Whether row `hi` is a suspended unit's: a suspended workload's
    /// placement or, in an action rollout, a target the action's module (a
    /// cluster's: workload) is suspended on. Such a row is left alone as an
    /// excluded target's is. A host's row stays in a rollout while one of
    /// its modules is suspended: its agent holds the module.
    fn row_paused(&self, ri: usize, hi: usize) -> bool {
        if self.paused.is_empty() {
            return false;
        }
        let live = &self.live[ri];
        let h = &live.hosts[hi];
        let unit = match &live.record.runtime.action {
            Some(action) => &action.module,
            None if h.runtime.kind == TargetKind::Workload => &h.workload,
            None => return false,
        };
        self.paused.contains(&(h.host.clone(), unit.clone()))
    }

    /// Whether row `hi` is open: its phase is the current one (or the
    /// stragglers stage) and everything its current step needs is done (see
    /// [`Controller::open_rows`]).
    fn stage_open(&self, ri: usize, hi: usize) -> bool {
        let live = &self.live[ri];
        let h = &live.hosts[hi];
        let ready = h.runtime.opened || !h.runtime.has_needs();
        let Some(pi) = h.runtime.phase_index else {
            return ready;
        };
        let Some(phase) = live.record.runtime.phases.get(pi) else {
            return ready;
        };
        ready && (phase.virtual_stage || pi == live.record.runtime.current_phase)
    }

    /// Row `hi` waits for something that will not be done in its phase: it
    /// counts as missing it. Under `on_failure: continue` so does one that
    /// waits for a failed target, as nothing pauses for it.
    fn held(&self, ri: usize, hi: usize) -> bool {
        let live = &self.live[ri];
        let r = &live.hosts[hi].runtime;
        !r.opened
            && r.waiting.as_ref().is_some_and(|w| match w.kind {
                WaitKind::Hold => true,
                WaitKind::Blocked => live.record.policy.on_failure == FailurePolicy::Continue,
                WaitKind::Needs | WaitKind::Limit => false,
            })
    }

    /// Records why row `hi` has not started (`None`: nothing keeps it).
    /// Returns whether that changed.
    fn set_waiting(&mut self, ri: usize, hi: usize, waiting: Option<Waiting>) -> bool {
        if self.live[ri].hosts[hi].runtime.waiting == waiting {
            return false;
        }
        self.live[ri].hosts[hi].runtime.waiting = waiting;
        self.touch_host(ri, hi);
        true
    }

    /// Whether a target still to plan or apply counts as missing its phase:
    /// excluded, or known to be unreachable and not inside a reconnect grace
    /// (after a restart every host is disconnected until its agent comes
    /// back; the disconnect clock started by [`Controller::load`] bounds the
    /// wait). A host whose session has left the link but whose disconnect
    /// has not reached the controller yet is not offline: the disconnect
    /// starts its grace when it arrives. A cluster is unreachable when it
    /// has no executor, which only counts once its stage has opened and the
    /// grace that started then has passed.
    fn offline_for_phase(&self, ri: usize, hi: usize) -> bool {
        let h = &self.live[ri].hosts[hi];
        if self.excluded.contains(&h.host) || self.row_paused(ri, hi) {
            return true;
        }
        if h.runtime.disconnected_at.is_some() {
            return false;
        }
        if h.runtime.kind.is_executed() && !self.stage_open(ri, hi) {
            return false;
        }
        match self.row_session(ri, hi) {
            None => true,
            Some(s) => !self.connected(&s) && !self.online.contains(&s),
        }
    }

    /// Whether row `hi` is done as far as its phase's completion is
    /// concerned: finished, or still to plan or apply but unreachable or
    /// waiting for something that will not be done in the phase (it will
    /// miss the phase).
    fn stage_done(&self, ri: usize, hi: usize) -> bool {
        let h = &self.live[ri].hosts[hi];
        h.state.finished()
            || (matches!(h.state, HostPhase::PlanPending | HostPhase::Planned)
                && (self.offline_for_phase(ri, hi) || self.held(ri, hi)))
    }

    /// Whether host `hi` may be sent an Apply (or a baseline check leading
    /// to one) now: the rollout is running (not paused, rolling back or
    /// finished), or the host is in the open stragglers stage, and the host
    /// is connected and not excluded.
    fn may_apply(&self, ri: usize, hi: usize) -> bool {
        let record = &self.live[ri].record;
        let open = if self.is_virtual(ri, hi) {
            record.runtime.stragglers_open
        } else {
            record.is_running() || self.released_while_paused(ri, hi)
        };
        open && self.row_eligible(ri, hi)
    }

    /// An operator released host `hi` (retry, continue) while the rollout is
    /// paused by a failure: it proceeds although nothing else starts.
    fn released_while_paused(&self, ri: usize, hi: usize) -> bool {
        let record = &self.live[ri].record;
        record.state == RolloutState::Paused
            && self.live[ri].hosts[hi].runtime.released
            && record
                .runtime
                .pause
                .as_ref()
                .is_none_or(|p| p.kind != "operator")
    }

    /// Returns a host whose baseline check or apply cannot go ahead (the
    /// rollout stopped running) to planned, so it starts again from its
    /// baseline when the rollout resumes.
    fn defer_host(&mut self, ri: usize, hi: usize, why: &str) {
        if !self.unchanged(ri, hi)
            && let Some(pi) = self.live[ri].hosts[hi].runtime.phase_index
            && let Some(p) = self.live[ri].record.runtime.phases.get_mut(pi)
        {
            p.started = p.started.saturating_sub(1);
            self.live[ri].dirty = true;
        }
        {
            let h = &mut self.live[ri].hosts[hi];
            h.runtime.request_id = None;
            h.runtime.applied = false;
            h.runtime.apply_started_at = None;
        }
        self.set_host_state(ri, hi, HostPhase::Planned, why);
    }

    // ------------------------------------------------------------ bookkeeping

    fn audit(
        &mut self,
        actor: &str,
        action: &str,
        rollout: &str,
        message: String,
        detail: serde_json::Value,
        trace_id: Option<String>,
    ) {
        self.audits.push(NewAudit {
            at: self.now(),
            actor: actor.to_owned(),
            action: action.to_owned(),
            outcome: "ok".into(),
            subject: Some(rollout.to_owned()),
            message,
            detail: Some(detail),
            trace_id,
        });
    }

    fn touch_host(&mut self, ri: usize, hi: usize) {
        let now = self.now();
        let live = &mut self.live[ri];
        live.hosts[hi].updated_at = now;
        live.dirty_hosts.insert(hi);
    }

    fn set_host_state(&mut self, ri: usize, hi: usize, state: HostPhase, why: &str) {
        let (from, host, workload, phase, rollout, trace) = {
            let live = &self.live[ri];
            let h = &live.hosts[hi];
            if h.state == state {
                return;
            }
            (
                h.state,
                view::row_key(h),
                h.workload.clone(),
                h.phase.clone(),
                live.record.id.clone(),
                live.record.runtime.trace_id.clone(),
            )
        };
        if from == HostPhase::Baking {
            self.end_agent_bake(ri, hi);
        }
        self.live[ri].hosts[hi].state = state;
        self.touch_host(ri, hi);
        self.on_row_state(ri, hi, state);
        if state == HostPhase::Healthy {
            self.placements_applied(ri, hi);
        }
        if state.finished() || state == HostPhase::Held {
            self.live[ri].host_spans.remove(&host);
            self.live[ri].hosts[hi].runtime.released = false;
        }
        let message = if why.is_empty() {
            format!("{host}: {} → {}", from.as_str(), state.as_str())
        } else {
            format!("{host}: {} → {} ({why})", from.as_str(), state.as_str())
        };
        tracing::info!(buckle.rollout = %rollout, buckle.host = %host, buckle.phase = %phase, from = from.as_str(), to = state.as_str(), "rollout host transition");
        // Ordinary progress (planned, applying, baking, ...) reaches the UI
        // as a live host event from the checkpoint; only outcomes (healthy,
        // failed, held, skipped, rolled back, missed) go to the audit log.
        let action = format!("rollout.host.{}", state.as_str());
        if buckle_api::is_progress_action("controller", &action) {
            return;
        }
        let (host, _) = buckle_api::split_placement_key(&host);
        self.audit(
            "controller",
            &action,
            &rollout,
            message,
            serde_json::json!({"host": host, "workload": workload, "phase": phase, "from": from.as_str(), "to": state.as_str()}),
            trace,
        );
    }

    fn set_rollout_state(&mut self, ri: usize, state: RolloutState, actor: &str, why: &str) {
        let live = &mut self.live[ri];
        if live.record.state == state {
            return;
        }
        // The display moving between planning, rolling and baking as waves
        // come and go is progress: live events only, not the audit log.
        let progress = |s: RolloutState| {
            matches!(
                s,
                RolloutState::Planning | RolloutState::Rolling | RolloutState::Baking
            )
        };
        if why.is_empty() && progress(live.record.state) && progress(state) {
            tracing::debug!(buckle.rollout = %live.record.id, from = ?live.record.state, to = ?state, "rollout progress");
            live.record.state = state;
            live.dirty = true;
            return;
        }
        let from = live.record.state;
        live.record.state = state;
        live.dirty = true;
        let id = live.record.id.clone();
        let trace = live.record.runtime.trace_id.clone();
        let from_s = crate::store::rollouts::state_str(from);
        let to_s = crate::store::rollouts::state_str(state);
        tracing::info!(buckle.rollout = %id, from = %from_s, to = %to_s, "rollout transition");
        let message = if why.is_empty() {
            format!("rollout {from_s} → {to_s}")
        } else {
            format!("rollout {from_s} → {to_s}: {why}")
        };
        self.audit(
            actor,
            &format!("rollout.{to_s}"),
            &id,
            message,
            serde_json::json!({"from": from_s, "to": to_s}),
            trace,
        );
    }

    fn host_span(&mut self, ri: usize, hi: usize) -> Span {
        let live = &mut self.live[ri];
        let host = view::row_key(&live.hosts[hi]);
        if let Some(s) = live.host_spans.get(&host) {
            return s.clone();
        }
        let pi = live.hosts[hi].runtime.phase_index.unwrap_or(usize::MAX);
        let phase_name = live.hosts[hi].phase.clone();
        let parent = live
            .phase_spans
            .entry(pi)
            .or_insert_with(|| {
                tracing::info_span!(parent: &live.span, "rollout.phase", buckle.phase = %phase_name)
            })
            .clone();
        let wave = live.hosts[hi].wave.unwrap_or(0);
        let span = tracing::info_span!(parent: &parent, "rollout.host", buckle.host = %host, buckle.phase = %phase_name, buckle.wave = wave);
        live.host_spans.insert(host, span.clone());
        span
    }

    /// Sends `m` to row `hi`: over its own session for a host, over its
    /// executor's with the cluster named as the target for a cluster.
    /// Nothing is sent to a cluster without an executor.
    fn send_to(&mut self, ri: usize, hi: usize, m: server_message::Msg) {
        let Some(session) = self.row_session(ri, hi) else {
            return;
        };
        let target = self.row_target(ri, hi);
        let workload = self.live[ri].hosts[hi].workload.clone();
        let mut m = stamp_target(msg(m), &target, &workload);
        // A target's checks once this rollout applied to it are of the
        // revision it applied: a placement's cluster records its applied
        // revision only once every placement converged, so until then it
        // names the revision being replaced (whose reports a bake ignores).
        if let Some(server_message::Msg::Health(h)) = &mut m.msg
            && !target.is_empty()
            && h.revision.is_empty()
            && self.live[ri].hosts[hi].runtime.applied
        {
            h.revision = self.live[ri].hosts[hi].runtime.revision.clone();
        }
        let m = Box::new(m);
        self.outbox.push(if target.is_empty() {
            Out::Msg(session, m)
        } else {
            Out::Targeted {
                session,
                target,
                workload,
                msg: m,
            }
        });
    }

    /// How names lists and messages write row `hi`: its host, or
    /// `cluster/workload` for a placement.
    fn row_key(&self, ri: usize, hi: usize) -> String {
        view::row_key(&self.live[ri].hosts[hi])
    }

    /// The `target` a row's messages carry: the cluster's or stack's id, or
    /// empty for a host (its own).
    fn row_target(&self, ri: usize, hi: usize) -> String {
        let h = &self.live[ri].hosts[hi];
        match h.runtime.kind {
            TargetKind::Host => String::new(),
            TargetKind::Cluster | TargetKind::Workload | TargetKind::Stack => h.host.clone(),
        }
    }

    // ------------------------------------------------------------ inputs

    async fn handle(&mut self, input: Input) {
        match input {
            Input::Connected(c) => self.on_connected(c).await,
            Input::Disconnected(host) => self.on_disconnected(&host),
            Input::Agent(host, m) => match m {
                agent_message::Msg::Plan(p) => self.on_plan(&host, p).await,
                agent_message::Msg::Result(r) => self.on_apply_result(&host, r),
                agent_message::Msg::Health(h) => self.on_health(&host, h),
                agent_message::Msg::Rollback(r) => self.on_local_rollback(&host, r),
                agent_message::Msg::RebootFailed(f) => self.on_reboot_failed(&host, f),
                agent_message::Msg::NodeOperation(d) => self.on_node_operation(&host, d),
                _ => {}
            },
            Input::RevisionAdded(id) => self.on_revision_added(&id).await,
            Input::HostChanged(host) => self.on_host_changed(&host).await,
            Input::HostRemoved(host) => {
                self.on_host_removed(&host);
                self.on_host_changed(&host).await;
            }
            Input::HostRegistered(host) => self.on_host_registered(&host).await,
            Input::Drifted {
                target,
                unit,
                units,
            } => self.drifted.found(target, unit.as_deref(), units),
            Input::StaleSteward { host, target } => self.on_stale_steward(&host, &target),
            Input::Durable {
                host,
                report_id,
                msg,
                done,
            } => {
                let run = reported_run(&msg);
                if self.consumed.insert((host.clone(), report_id, run.clone())) {
                    match msg {
                        agent_message::Msg::Result(r) => self.on_apply_result(&host, r),
                        agent_message::Msg::Rollback(r) => self.on_local_rollback(&host, r),
                        agent_message::Msg::Action(a) => {
                            // A host module's `@resume` that succeeded
                            // lifts its pause.
                            let resumed = a.succeeded
                                && a.target.is_empty()
                                && a.action == buckle_core::model::RESUME_ACTION;
                            let (run, module) = (a.action_id.clone(), a.module.clone());
                            self.on_action_result(&host, a);
                            let by = self.resuming.remove(&run);
                            if resumed && self.paused.contains(&(host.clone(), module.clone())) {
                                let (actor, note) =
                                    by.unwrap_or_else(|| ("controller".to_owned(), String::new()));
                                if let Err(e) = self.lift(&actor, &host, &module, &note).await {
                                    tracing::error!(host = %host, module = %module, error = %e.error.description(), "the unit's @resume succeeded but its pause could not be lifted; resume it again");
                                }
                            }
                        }
                        _ => {}
                    }
                }
                // Removed with the checkpoint that holds the reaction (again,
                // harmlessly, for a report already consumed).
                self.pending_clear
                    .push(pending_report_key(&host, report_id, &run));
                if let Some(done) = done {
                    self.ack_waiters.push(done);
                }
            }
            Input::Command {
                actor,
                command,
                reply,
            } => {
                let action = command.action();
                // A node operation is audited by the RPC that asked for it.
                let audited = !matches!(command, Command::NodeOperation { .. });
                let result = self.on_command(&actor, command).await;
                if let Err(e) = &result
                    && audited
                {
                    self.audits.push(NewAudit {
                        at: self.now(),
                        actor: actor.clone(),
                        action: action.to_owned(),
                        outcome: "refused".into(),
                        subject: None,
                        message: e.error.description().to_string(),
                        detail: None,
                        trace_id: None,
                    });
                }
                // Flush before replying so the caller observes the new state.
                self.drive().await;
                let saved = self.flush().await;
                let result = match result {
                    Ok(_) if !saved => Err(CommandError::internal(not_saved())),
                    other => other,
                };
                let _ = reply.send(result);
            }
        }
    }

    async fn on_connected(&mut self, c: Connected) {
        self.online.insert(c.host.clone());
        // Leases are re-evaluated (an in-cluster executor that appears takes
        // its cluster's), and the ones this host holds are re-sent: its
        // lanes may have ended with its last session.
        self.leases_dirty = true;
        for (cluster, steward) in &self.executors {
            if steward == &c.host {
                self.lease_resend.insert(cluster.clone());
                self.steward_away.remove(cluster);
            }
        }
        if c.new_session {
            match &c.boot_id {
                Some(boot) => self.boot_ids.insert(c.host.clone(), boot.clone()),
                None => self.boot_ids.remove(&c.host),
            };
            match &c.dns_name {
                Some(name) => self.dns_names.insert(c.host.clone(), name.clone()),
                None => self.dns_names.remove(&c.host),
            };
        }
        if c.new_session {
            self.check_applied(&c);
        }
        for ri in 0..self.live.len() {
            let rows: Vec<usize> = (0..self.live[ri].hosts.len())
                .filter(|&hi| self.row_session(ri, hi).as_deref() == Some(c.host.as_str()))
                .collect();
            for hi in rows {
                self.on_row_reachable(ri, hi, &c).await;
            }
        }
        self.end_lost_runs(&c).await;
        // A running rollout gets first call on a host that appears: only
        // then does the stable revision's stragglers stage consider it.
        for ri in 0..self.live.len() {
            self.admit_late_targets(ri, Some(&c.host)).await;
        }
        self.maybe_add_straggler(&c.host, c.applied_revision.as_deref())
            .await;
    }

    /// The session row `hi` travels over (its host, or its executor) is back:
    /// re-issues whatever the row waits on.
    async fn on_row_reachable(&mut self, ri: usize, hi: usize, c: &Connected) {
        let now = self.now();
        {
            self.live[ri].hosts[hi].runtime.disconnected_at = None;
            self.touch_host(ri, hi);
            if self.excluded.contains(&self.live[ri].hosts[hi].host) || self.row_paused(ri, hi) {
                return;
            }
            let state = self.live[ri].hosts[hi].state;
            let target = self.live[ri].hosts[hi].runtime.revision.clone();
            let active =
                self.live[ri].record.is_active() || self.live[ri].record.runtime.stragglers_open;
            if !active {
                return;
            }
            // What the Hello says about applies and revisions is about the
            // host itself; a cluster's executor says nothing about the
            // cluster, so its in-flight work is simply waited for.
            let own = self.live[ri].hosts[hi].runtime.kind == TargetKind::Host;
            if state == HostPhase::Baking && self.live[ri].hosts[hi].runtime.confirming {
                self.ask_confirmation(ri, hi);
            }
            match state {
                HostPhase::PlanPending => self.request_plan(ri, hi),
                HostPhase::Baseline if self.may_apply(ri, hi) => self.send_baseline(ri, hi),
                HostPhase::Baseline => {
                    self.defer_host(ri, hi, "reconnected while the rollout is not running")
                }
                // An action is not idempotent and is never re-sent: its
                // result is durable (the agent re-sends it), and one that
                // never ran fails by the apply timeout.
                HostPhase::Applying if self.live[ri].record.runtime.action.is_some() => {
                    tracing::debug!(host = %c.host, target = %self.live[ri].hosts[hi].host, "reconnected while running an action; waiting for its result");
                }
                HostPhase::Applying if !own && !self.apply_was_lost(ri, hi, c) => {
                    tracing::debug!(host = %c.host, target = %self.live[ri].hosts[hi].host, "the executor is back; waiting for the target's result");
                }
                HostPhase::Applying if self.apply_began(ri, hi).await => {
                    let why = format!(
                        "{} restarted and no longer knows of the apply that it had begun: see what that changed, then unlock the unit and retry",
                        c.host
                    );
                    self.keep_locked(ri, hi, &c.host).await;
                    self.live[ri].hosts[hi].runtime.error = Some(why.clone());
                    self.fail_host(ri, hi, &why);
                }
                HostPhase::Applying => {
                    // The agent skips an Apply whose session ended before it
                    // started, so the server re-sends it (same plan digest,
                    // same approval token) unless the host announces the
                    // apply as running or its result as still to come (the
                    // result says how it went, and whether it rebooted), or
                    // already shows the target revision (it finished: bake).
                    if own && (!c.new_session || c.unreported_apply_revisions.contains(&target)) {
                        tracing::debug!(host = %c.host, "the apply is running or its result is on its way");
                    } else if own && c.applied_revision.as_deref() == Some(target.as_str()) {
                        self.start_bake(ri, hi);
                    } else if own && let Some(run) = self.finished_run(ri, hi).await {
                        // The result was stored but never reached the
                        // controller (e.g. a server restart in between).
                        let why = run
                            .error
                            .unwrap_or_else(|| format!("apply {}", run.outcome));
                        self.fail_host(ri, hi, &why);
                    } else if !self.may_apply(ri, hi) {
                        // Never ran, and the rollout no longer starts work.
                        self.defer_host(
                            ri,
                            hi,
                            "the apply never ran and the rollout is not running",
                        );
                    } else if self.live[ri].hosts[hi].runtime.apply_resends >= MAX_APPLY_RESENDS {
                        let why = format!(
                            "the agent reconnected {} times without running the approved apply",
                            MAX_APPLY_RESENDS
                        );
                        self.fail_host(ri, hi, &why);
                    } else {
                        self.resend_apply(ri, hi);
                    }
                }
                HostPhase::Rebooting if c.new_session && own => {
                    let back = self.live[ri].hosts[hi]
                        .runtime
                        .reboot
                        .as_ref()
                        .is_none_or(|w| w.back_on(c.boot_id.as_deref()));
                    if back {
                        self.back_from_reboot(ri, hi);
                    } else {
                        tracing::debug!(host = %c.host, "reconnected before rebooting; still waiting for the reboot");
                    }
                }
                HostPhase::Baking if self.reads_health(ri, hi) => {
                    // Resume the bake. Past its window, a host that was away
                    // reports afresh before it counts as baked, and a check
                    // still failing is followed through settle.
                    let until = self.bake_watch_until(ri, hi).unwrap_or(now);
                    if until > now {
                        self.send_bake_request(ri, hi, until);
                    } else if c.new_session {
                        let h = &mut self.live[ri].hosts[hi];
                        h.runtime.bake_reports = 0;
                        h.runtime.bake_until = Some(now);
                        self.send_bake_request(ri, hi, now);
                    }
                }
                HostPhase::RollingBack => {
                    let prev = self.live[ri].record.runtime.previous_stable.clone();
                    if own && prev.is_some() && c.applied_revision == prev {
                        self.set_host_state(
                            ri,
                            hi,
                            HostPhase::RolledBack,
                            "reconnected on the previous stable revision",
                        );
                    } else {
                        self.send_rollback(ri, hi);
                    }
                }
                _ => {}
            }
            // A pending pre-phase gate check.
            let subject = self.row_key(ri, hi);
            let pending = self.live[ri].record.runtime.phases.iter().find_map(|p| {
                p.gate
                    .as_ref()
                    .and_then(|g| g.pending.get(&subject).cloned())
            });
            if let Some(request_id) = pending {
                let tp = traceparent_of(&self.live[ri].span).unwrap_or_default();
                self.send_to(
                    ri,
                    hi,
                    server_message::Msg::Health(RunHealth {
                        target: String::new(),
                        workload: String::new(),
                        revision: String::new(),
                        request_id,
                        scope: HealthScope::Rollout as i32,
                        modules: vec![],
                        until: None,
                        traceparent: tp,
                    }),
                );
            }
        }
    }

    fn on_disconnected(&mut self, host: &str) {
        let now = self.now();
        self.online.remove(host);
        for (cluster, steward) in &self.executors {
            if steward == host {
                self.steward_away.entry(cluster.clone()).or_insert(now);
            }
        }
        self.leases_dirty = true;
        for ri in 0..self.live.len() {
            let rows: Vec<usize> = (0..self.live[ri].hosts.len())
                .filter(|&hi| self.row_session(ri, hi).as_deref() == Some(host))
                .collect();
            for hi in rows {
                let subject = self.row_key(ri, hi);
                let gate_pending = self.live[ri].record.runtime.phases.iter().any(|p| {
                    p.gate
                        .as_ref()
                        .is_some_and(|g| g.pending.contains_key(&subject))
                });
                let state = self.live[ri].hosts[hi].state;
                if awaits_reconnect(state) || gate_pending {
                    self.live[ri].hosts[hi].runtime.disconnected_at = Some(now);
                    self.touch_host(ri, hi);
                }
            }
        }
    }

    async fn on_plan(&mut self, host: &str, plan: PlanResult) {
        let target = plan.target.clone();
        for ri in 0..self.live.len() {
            // An action rollout plans nothing: a plan (a drift check's) is
            // not its.
            if self.live[ri].record.runtime.action.is_some() {
                continue;
            }
            let Some(hi) = self.live[ri].find_target(host, &target, &plan.workload) else {
                continue;
            };
            let h = &self.live[ri].hosts[hi];
            let of_apply =
                !plan.run_id.is_empty() && h.runtime.apply_run.as_ref() == Some(&plan.run_id);
            // A plan instead of a result: the rollback could not be planned,
            // or was refused. Either way it failed.
            if h.state == HostPhase::RollingBack
                && (of_apply
                    || !plan.error.is_empty()
                        && self.live[ri].record.runtime.previous_stable.as_deref()
                            == Some(plan.revision.as_str()))
            {
                let why = match plan.error.is_empty() {
                    true => "it was refused, without a reason",
                    false => &plan.error,
                };
                self.live[ri].hosts[hi].runtime.error = Some(format!("rollback failed: {why}"));
                self.set_host_state(
                    ri,
                    hi,
                    HostPhase::Failed,
                    "rollback failed; needs attention",
                );
                continue;
            }
            // A refusal of an Apply that is not the row's any more, as one
            // from before a retry, says nothing of the plan it has now.
            if !plan.run_id.is_empty() && !of_apply {
                continue;
            }
            // One that failed early may not say of which revision: it has to show
            // all the same, or the row would wait for ever.
            let unsaid = plan.revision.is_empty() && !plan.error.is_empty();
            if h.runtime.revision != plan.revision && !unsaid {
                continue;
            }
            if h.runtime.confirming && h.state == HostPhase::Baking {
                self.on_confirmation(ri, hi, &plan);
                continue;
            }
            let unit_approval = self.unit_approval(ri, hi, &plan).await;
            let inputs = self.plan_inputs(ri, hi, &plan).await;
            let drifted = self.plan_drifted(ri, hi, &plan).await;
            let h = &self.live[ri].hosts[hi];
            // A plan that names the row's Apply refuses it, and nothing was
            // applied. With a digest it is what the target plans now: the row
            // returns to planned with it (re-approval where required).
            // Without one, the target could not be planned.
            let refused = of_apply && matches!(h.state, HostPhase::Applying | HostPhase::Baseline);
            let stale = refused && !plan.digest.is_empty();
            let mut stale_error = None;
            if stale {
                let approved = h.plan_digest.clone().unwrap_or_default();
                let refusals = h.runtime.stale_refusals + 1;
                let phase_index = h.runtime.phase_index;
                let took_slot = !self.unchanged(ri, hi);
                // The host never applied: its slot in the wave is given back,
                // as when it is deferred, so wave numbers count real waves.
                if took_slot
                    && let Some(pi) = phase_index
                    && let Some(p) = self.live[ri].record.runtime.phases.get_mut(pi)
                {
                    p.started = p.started.saturating_sub(1);
                    self.live[ri].dirty = true;
                }
                let h = &mut self.live[ri].hosts[hi];
                h.runtime.stale_refusals = refusals;
                h.runtime.applied = false;
                h.runtime.request_id = None;
                h.runtime.apply_started_at = None;
                let message = match plan.error.is_empty() {
                    true => format!(
                        "stale plan: the approved plan was {approved} but the target now plans {}",
                        plan.digest
                    ),
                    false => plan.error.clone(),
                };
                if refusals >= MAX_STALE_REFUSALS {
                    // Re-planning again would only race the host once more:
                    // it waits for an operator to force apply, retry or skip.
                    let error = format!(
                        "{message}; the plan was refused on {refusals} apply attempts \
                         and may not be deterministic: force apply, retry or skip the host"
                    );
                    h.plan_digest = Some(plan.digest.clone());
                    h.set_plan(&plan.plan_json);
                    h.runtime.approval_digest = intent_digest(h.runtime.kind, &plan);
                    h.runtime.error = Some(error.clone());
                    self.set_host_state(ri, hi, HostPhase::Held, "the plan is not deterministic");
                    continue;
                }
                h.state = HostPhase::PlanPending;
                stale_error = Some(message);
            } else if refused {
                let error = match plan.error.is_empty() {
                    true => "the apply was refused without a reason".to_owned(),
                    false => format!("planning failed: {}", plan.error),
                };
                self.live[ri].hosts[hi].runtime.applied = false;
                self.live[ri].hosts[hi].runtime.error = Some(error.clone());
                self.fail_host(ri, hi, &error);
                continue;
            } else if h.state == HostPhase::Applying && plan.error.is_empty() {
                // The agent is about to run a plan other than the stored one
                // (a force apply, or content that changed under an approved
                // intent): record what it really applies.
                let forced = h.runtime.force_plan;
                let from = h.plan_digest.clone().unwrap_or_default();
                let h = &mut self.live[ri].hosts[hi];
                h.plan_digest = Some(plan.digest.clone());
                h.set_plan(&plan.plan_json);
                h.runtime.approval_digest = intent_digest(h.runtime.kind, &plan);
                h.runtime.plan_changes = Some(plan.changes);
                h.runtime.plan_removals = Some(plan.removals);
                h.runtime.destructive = plan.destructive;
                h.runtime.deferred_modules = plan.deferred_modules.clone();
                h.runtime.unit_approval = unit_approval;
                h.runtime.take_inputs(inputs);
                h.runtime.drifted = drifted;
                self.touch_host(ri, hi);
                if !forced && !from.is_empty() && from != plan.digest {
                    let key = self.row_key(ri, hi);
                    let (host, workload) = (
                        self.live[ri].hosts[hi].host.clone(),
                        self.live[ri].hosts[hi].workload.clone(),
                    );
                    self.command_audit(
                        "controller",
                        "rollout.host.plan_content_changed",
                        ri,
                        format!(
                            "{key}: applying {} under the approval of {}: the plan's content changed, its resources and actions did not",
                            short(&plan.digest),
                            short(&from)
                        ),
                        serde_json::json!({"host": host, "workload": workload, "approved": from, "applied": plan.digest}),
                    );
                }
                continue;
            } else if !matches!(h.state, HostPhase::PlanPending | HostPhase::Planned) {
                continue;
            }
            if !plan.error.is_empty() && !stale && self.live[ri].hosts[hi].runtime.preview {
                // A cluster's, placement's or stack's preview may fail on
                // what an earlier stage provides: it waits for its stage to
                // plan for real.
                let h = &mut self.live[ri].hosts[hi];
                if h.runtime.kind.is_executed() {
                    h.runtime.error = Some(format!(
                        "the preview could not be planned: {}; plans again when its stage opens",
                        plan.error
                    ));
                    self.touch_host(ri, hi);
                    continue;
                }
            }
            if !plan.error.is_empty() && !stale {
                let error = format!("planning failed: {}", plan.error);
                self.live[ri].hosts[hi].runtime.error = Some(error.clone());
                if self.later_phase(ri, hi) {
                    // Shown now, charged to its phase's budget once that
                    // phase starts (drive_phases), so an earlier phase is
                    // not paused for it.
                    self.set_host_state(ri, hi, HostPhase::Failed, &error);
                } else {
                    self.fail_host(ri, hi, &error);
                }
                continue;
            }
            {
                let h = &mut self.live[ri].hosts[hi];
                h.plan_digest = Some(plan.digest.clone());
                h.set_plan(&plan.plan_json);
                h.runtime.approval_digest = intent_digest(h.runtime.kind, &plan);
                h.runtime.plan_changes = Some(plan.changes);
                h.runtime.plan_removals = Some(plan.removals);
                h.runtime.destructive = plan.destructive;
                h.runtime.deferred_modules = plan.deferred_modules.clone();
                h.runtime.unit_approval = unit_approval;
                h.runtime.take_inputs(inputs);
                h.runtime.drifted = drifted;
                // A new plan: what failed before no longer describes it.
                h.runtime.failed_checks.clear();
                h.runtime.failed_module = None;
                // A valid plan with modules that could not be planned: shown
                // on the host; applying it fails those modules only. A plan
                // that replaced a stale one says so, so the host view shows
                // why it went back to planned.
                let mut notes: Vec<String> = stale_error.iter().cloned().collect();
                if !plan.module_errors.is_empty() {
                    notes.push(format!(
                        "units that could not be planned: {}",
                        plan.module_errors.join("; ")
                    ));
                }
                h.runtime.error = (!notes.is_empty()).then(|| notes.join("; "));
            }
            self.record_drift(ri, hi);
            self.touch_host(ri, hi);
            let why = if stale_error.is_some() {
                "plan received; the approved plan was stale"
            } else {
                "plan received"
            };
            self.set_host_state(ri, hi, HostPhase::Planned, why);
        }
    }

    /// Whether `result` is how the Apply of row `hi` ended. It names the run;
    /// where it does not, it has to be of the revision and the plan.
    fn ends_apply(&self, ri: usize, hi: usize, result: &ApplyResult) -> bool {
        let h = &self.live[ri].hosts[hi];
        if !result.run_id.is_empty() {
            return h.runtime.apply_run.as_ref() == Some(&result.run_id);
        }
        result.revision == h.runtime.revision
            && (result.plan_digest.is_empty()
                || h.runtime.force_plan
                || h.plan_digest.as_ref() == Some(&result.plan_digest))
    }

    fn on_apply_result(&mut self, host: &str, result: ApplyResult) {
        let target = result.target.clone();
        // The cluster's applied revision moved: its steward's watch follows.
        if !target.is_empty() && result.succeeded {
            self.lease_resend.insert(target.clone());
            if let Some(stack) = self.stacks.get_mut(&target)
                && !result.applied_revision.is_empty()
            {
                stack.applied = Some(result.applied_revision.clone());
            }
        }
        for ri in 0..self.live.len() {
            if self.live[ri].record.runtime.action.is_some() {
                continue;
            }
            let Some(hi) = self.live[ri].find_target(host, &target, &result.workload) else {
                continue;
            };
            let state = self.live[ri].hosts[hi].state;
            let prev = self.live[ri].record.runtime.previous_stable.clone();
            match state {
                HostPhase::Applying if self.ends_apply(ri, hi, &result) => {
                    self.live[ri].hosts[hi].result =
                        serde_json::to_value(ResultView::from(&result)).ok();
                    // One that failed may not have come to a plan.
                    if result.succeeded && !result.plan_digest.is_empty() {
                        self.live[ri].hosts[hi].plan_digest = Some(result.plan_digest.clone());
                    }
                    self.live[ri].hosts[hi].runtime.force_plan = false;
                    // A deferred module planned differently from the preview
                    // that was approved, so the agent left it alone. The host
                    // is re-planned for approval rather than failed.
                    if !result.succeeded && !result.stale_modules.is_empty() {
                        let why = format!(
                            "deferred {} {} planned differently from the approved preview",
                            if result.stale_modules.len() == 1 {
                                "unit"
                            } else {
                                "units"
                            },
                            result.stale_modules.join(", ")
                        );
                        let h = &mut self.live[ri].hosts[hi];
                        h.runtime.stale_refusals += 1;
                        h.runtime.request_id = None;
                        h.runtime.apply_started_at = None;
                        if h.runtime.stale_refusals >= MAX_STALE_REFUSALS {
                            h.runtime.error =
                                Some(format!("{why}; force apply, retry or skip the host"));
                            self.set_host_state(ri, hi, HostPhase::Held, &why);
                        } else {
                            h.runtime.error = Some(why.clone());
                            h.plan_digest = None;
                            self.set_host_state(ri, hi, HostPhase::PlanPending, &why);
                            self.request_plan(ri, hi);
                        }
                        continue;
                    }
                    // The agent accepted and ran the approved plan.
                    self.live[ri].hosts[hi].runtime.stale_refusals = 0;
                    // The server's own placement: a deployment that was
                    // followed to its end says what this server is.
                    if result.succeeded && self.live[ri].hosts[hi].runtime.server_boot.is_some() {
                        self.live[ri].hosts[hi].runtime.server_boot = Some(self.boot.clone());
                    }
                    if result.succeeded {
                        self.live[ri].hosts[hi].runtime.error = None;
                        self.removal_applied(ri, hi);
                        let changed = self.result_changes(ri, hi, &result);
                        self.live[ri].hosts[hi].runtime.bake =
                            Some(self.bake_window(ri, hi, changed));
                    }
                    if let Some(reboot) = &result.reboot {
                        self.await_reboot(ri, hi, reboot);
                    }
                    if result.succeeded {
                        if self.live[ri].hosts[hi].runtime.reboot.is_some() {
                            self.on_reboot_announced(ri, hi);
                        } else {
                            self.start_bake(ri, hi);
                        }
                    } else {
                        {
                            let h = &mut self.live[ri].hosts[hi];
                            h.runtime.failed_module = (!result.failed_module.is_empty())
                                .then(|| result.failed_module.clone());
                            h.runtime.failed_checks = result.failed_checks.clone();
                            h.runtime.error_detail = result_error_detail(&result);
                            let detail = if result.error.is_empty() {
                                "apply failed".to_owned()
                            } else {
                                result.error.clone()
                            };
                            // Blocked steps: failed for the rollout, but
                            // nothing was rolled back; an operator must look.
                            h.runtime.needs_attention = result.needs_attention;
                            h.runtime.error = Some(if result.needs_attention {
                                format!("needs attention: steps stayed blocked: {detail}")
                            } else {
                                detail
                            });
                        }
                        let why = self.live[ri].hosts[hi]
                            .runtime
                            .error
                            .clone()
                            .unwrap_or_default();
                        self.fail_host(ri, hi, &why);
                    }
                }
                // Only the result of the rollback's own run counts, or, where
                // it names none, of applying the previous stable revision: a
                // forward result that failed and left the host on that
                // revision (applied_revision) is not it.
                HostPhase::RollingBack
                    if match result.run_id.is_empty() {
                        false => self.ends_apply(ri, hi, &result),
                        true => prev.as_deref() == Some(result.revision.as_str()),
                    } =>
                {
                    if result.succeeded {
                        self.set_host_state(
                            ri,
                            hi,
                            HostPhase::RolledBack,
                            "previous stable revision applied",
                        );
                    } else {
                        self.live[ri].hosts[hi].runtime.error =
                            Some(format!("rollback failed: {}", result.error));
                        self.set_host_state(
                            ri,
                            hi,
                            HostPhase::Failed,
                            "rollback failed; needs attention",
                        );
                    }
                }
                _ => {}
            }
        }
    }

    fn on_health(&mut self, agent: &str, report: HealthReport) {
        let scope = HealthScope::try_from(report.scope).unwrap_or(HealthScope::Unspecified);
        let now = self.now();
        let target = report.target.clone();
        // The row the report is about: the agent's host, or the cluster (or
        // placement) it names as its executor.
        let key = report_key(agent, &target, &report.workload);
        let host: &str = &key;
        tracing::debug!(buckle.host = %agent, target = %target, workload = %report.workload, scope = ?scope, request = %report.request_id, revision = %report.revision, results = report.results.len(), "health report");
        for ri in 0..self.live.len() {
            let row = self.live[ri].find_target(agent, &target, &report.workload);
            // Pre-phase gate answers.
            let gate_phase = self.live[ri].record.runtime.phases.iter().position(|p| {
                p.gate
                    .as_ref()
                    .and_then(|g| g.pending.get(host))
                    .is_some_and(|id| {
                        scope == HealthScope::Rollout
                            && (report.request_id.is_empty() || *id == report.request_id)
                    })
            });
            if let Some(pi) = gate_phase {
                let failures: Vec<String> = match row {
                    Some(hi) => self.failures_of(ri, hi, &report.results),
                    None => report
                        .results
                        .iter()
                        .filter(|r| is_failure(r, &[]))
                        .map(check_name)
                        .collect(),
                };
                let phase_name = self.live[ri].record.runtime.phases[pi].name.clone();
                if failures.is_empty() {
                    if let Some(g) = self.live[ri].record.runtime.phases[pi].gate.as_mut() {
                        g.pending.remove(host);
                        g.passed.push(host.to_owned());
                    }
                    self.live[ri].dirty = true;
                } else {
                    let why = format!(
                        "pre-phase gate after '{phase_name}': failing {}",
                        failures.join(", ")
                    );
                    if let Some(hi) = row {
                        self.live[ri].hosts[hi].health =
                            serde_json::to_value(HealthView::from(&report)).ok();
                        self.live[ri].hosts[hi].runtime.failed_checks = failures.clone();
                    }
                    self.fail_gate(ri, pi, host, &why);
                }
                continue;
            }
            let Some(hi) = row else {
                continue;
            };
            let state = self.live[ri].hosts[hi].state;
            match (scope, state) {
                (HealthScope::Baseline, HostPhase::Baseline)
                    if self.live[ri].hosts[hi].runtime.request_id.as_deref()
                        == Some(report.request_id.as_str())
                        || report.request_id.is_empty() =>
                {
                    self.live[ri].hosts[hi].health =
                        serde_json::to_value(HealthView::from(&report)).ok();
                    let failing = self.failures_of(ri, hi, &report.results);
                    // Checks an approval accepted as already failing are the
                    // target's starting state, not a reason to hold it: they
                    // are waived for the run, so only regressions count.
                    let (expected, failures): (Vec<String>, Vec<String>) =
                        failing.iter().cloned().partition(|c| {
                            self.live[ri].hosts[hi]
                                .runtime
                                .accepted_baseline
                                .contains(c)
                        });
                    self.live[ri].hosts[hi].runtime.baseline_failing = failing;
                    if failures.is_empty() {
                        if !expected.is_empty() {
                            let h = &mut self.live[ri].hosts[hi];
                            tracing::info!(buckle.host = %h.host, checks = ?expected, "applying past an approved failing baseline");
                            for c in expected {
                                if !h.runtime.waived_checks.contains(&c) {
                                    h.runtime.waived_checks.push(c);
                                }
                            }
                        }
                        self.send_apply(ri, hi);
                    } else {
                        self.live[ri].hosts[hi].runtime.failed_checks = failures.clone();
                        let why = format!("baseline failing: {}", failures.join(", "));
                        match self.live[ri].record.policy.health.baseline {
                            BaselinePolicy::Hold => {
                                self.live[ri].hosts[hi].runtime.error = Some(why.clone());
                                self.live[ri].hosts[hi].runtime.held_at_baseline = true;
                                self.set_host_state(ri, hi, HostPhase::Held, &why);
                            }
                            BaselinePolicy::Skip => {
                                self.live[ri].hosts[hi].runtime.error = Some(why.clone());
                                self.set_host_state(ri, hi, HostPhase::Skipped, &why);
                            }
                            BaselinePolicy::Ignore => self.send_apply(ri, hi),
                        }
                    }
                }
                // A reading taken while the plan waits for approval: what
                // already fails, for its approver to see (and accept).
                (HealthScope::Baseline, HostPhase::Planned)
                    if self.live[ri].hosts[hi].runtime.request_id.as_deref()
                        == Some(report.request_id.as_str()) =>
                {
                    let failing = self.failures_of(ri, hi, &report.results);
                    let h = &mut self.live[ri].hosts[hi];
                    h.health = serde_json::to_value(HealthView::from(&report)).ok();
                    h.runtime.request_id = None;
                    h.runtime.baseline_failing = failing;
                    self.touch_host(ri, hi);
                }
                // A bake report belongs to this rollout's bake of the host:
                // its revision and request (when the agent names them).
                (HealthScope::Bake, HostPhase::Baking)
                    if (report.revision.is_empty()
                        || report.revision == self.live[ri].hosts[hi].runtime.revision)
                        && (report.request_id.is_empty()
                            || self.live[ri].hosts[hi]
                                .runtime
                                .bake_requests
                                .contains(&report.request_id)) =>
                {
                    self.live[ri].hosts[hi].health =
                        serde_json::to_value(HealthView::from(&report)).ok();
                    let failures = self.failures_of(ri, hi, &report.results);
                    let h = &mut self.live[ri].hosts[hi];
                    h.runtime.bake_reports = h.runtime.bake_reports.saturating_add(1);
                    for r in &report.results {
                        let name = check_name(r);
                        if failures.contains(&name) {
                            h.runtime.failing_since.entry(name).or_insert(now);
                        } else if r.passed && h.runtime.failing_since.remove(&name).is_some() {
                            h.runtime.flaps.push(name);
                        }
                    }
                    self.touch_host(ri, hi);
                }
                _ => {}
            }
        }
    }

    fn on_local_rollback(&mut self, host: &str, lr: LocalRollback) {
        for ri in 0..self.live.len() {
            if self.live[ri].record.runtime.action.is_some() {
                continue;
            }
            let Some(hi) = self.live[ri].find(host) else {
                continue;
            };
            let h = &self.live[ri].hosts[hi];
            if !(h.runtime.applied || h.state.in_flight())
                || h.runtime.revision != lr.from_revision && !lr.from_revision.is_empty()
            {
                continue;
            }
            let what = if lr.modules.is_empty() {
                format!(
                    "rolled itself back from {} to {}",
                    short(&lr.from_revision),
                    short(&lr.to_revision)
                )
            } else {
                format!(
                    "rolled unit(s) {} back to {}",
                    lr.modules.join(", "),
                    short(&lr.to_revision)
                )
            };
            // Design §10: a rollback that itself fails leaves the host in
            // needs attention with both results recorded.
            let why = if lr.succeeded {
                format!("{what}: {}", lr.reason)
            } else {
                format!(
                    "needs attention: {what}: {}; the rollback itself failed: {}",
                    lr.reason,
                    if lr.rollback_error.is_empty() {
                        "no detail"
                    } else {
                        lr.rollback_error.as_str()
                    }
                )
            };
            {
                let h = &mut self.live[ri].hosts[hi];
                h.runtime.error = Some(why.clone());
                h.runtime.needs_attention = !lr.succeeded;
                if !lr.modules.is_empty() {
                    h.runtime.failed_module = lr.modules.first().cloned();
                }
                h.runtime.failed_checks = lr
                    .evidence
                    .iter()
                    .filter(|r| !r.passed)
                    .map(check_name)
                    .collect();
                h.result = serde_json::to_value(RollbackView::from(&lr)).ok();
            }
            self.set_host_state(ri, hi, HostPhase::Failed, &why);
            let is_virtual = self.is_virtual(ri, hi);
            if !is_virtual {
                self.pause(
                    ri,
                    "local_rollback",
                    format!("{host} {why}"),
                    Some(host.to_owned()),
                );
            }
        }
    }

    async fn on_revision_added(&mut self, id: &str) {
        let id_owned = id.to_owned();
        let record = match self
            .store
            .call(move |db| db.revisions().get(&id_owned))
            .await
        {
            Ok(Some(r)) => r,
            _ => return,
        };
        if record.status != RevisionStatus::Valid {
            return;
        }
        let revision = match self.revisions.load(id).await {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(revision = %id, error = %e, "a new revision could not be loaded");
                return;
            }
        };
        if revision.fleet.rollout.trigger == buckle_core::model::RolloutTrigger::Auto
            && let Err(e) = self.start(id, "controller", "").await
        {
            tracing::warn!(revision = %id, error = %e, "automatic rollout did not start");
        }
    }

    async fn on_host_registered(&mut self, host: &str) {
        let h = host.to_owned();
        let Some(record) = self
            .store
            .call(move |db| db.hosts().target(&h))
            .await
            .ok()
            .flatten()
        else {
            return;
        };
        if record.status == HostStatus::Active {
            self.excluded.remove(host);
        } else {
            self.excluded.insert(host.to_owned());
        }
        // Registration precedes the Hello's labels in the store, so a late
        // host is admitted to a running rollout when it connects, not here.
        self.host_seen
            .insert(host.to_owned(), (record.status, record.effective_labels()));
    }

    fn on_host_removed(&mut self, host: &str) {
        self.excluded.insert(host.to_owned());
        self.host_seen.remove(host);
        self.paused.retain(|(t, _)| t != host);
        self.applied.forget(host);
        self.said.retain(|(t, _), _| t != host);
        self.forget_host(host);
    }

    async fn on_host_changed(&mut self, host: &str) {
        self.leases_dirty = true;
        let h = host.to_owned();
        let record = self
            .store
            .call(move |db| db.hosts().target(&h))
            .await
            .ok()
            .flatten();
        match &record {
            Some(r) if r.status == HostStatus::Active => {
                self.excluded.remove(host);
            }
            _ => {
                self.excluded.insert(host.to_owned());
            }
        }
        if record.is_none() {
            return;
        }
        if let Some(r) = &record
            && r.kind == TargetKind::Stack
        {
            let (id, known) = KnownStack::of(r.clone());
            self.stacks.insert(id, known);
            return;
        }
        // A cluster target has no agent to push to: its spec is noted for
        // the executor pick, and an active one may join a running rollout
        // or the stragglers stage, as a host that connects does.
        if let Some(r) = &record
            && crate::targets::is_cluster(r)
        {
            if let Some(c) = &r.cluster {
                self.clusters.insert(host.to_owned(), c.spec.clone());
            }
            let seen = (r.status, r.effective_labels());
            if self.host_seen.get(host) == Some(&seen) {
                return;
            }
            self.host_seen.insert(host.to_owned(), seen);
            if r.status == HostStatus::Active {
                for ri in 0..self.live.len() {
                    self.admit_late_targets(ri, Some(host)).await;
                }
                self.maybe_add_straggler(host, r.applied_revision.as_deref())
                    .await;
            }
            return;
        }
        // Only a change the agent and the rollout care about (status or
        // effective labels; not notes) is pushed and re-sends in-flight work.
        let seen = record
            .as_ref()
            .map(|r| (r.status, r.effective_labels()))
            .expect("checked above");
        if self.host_seen.get(host) == Some(&seen) {
            return;
        }
        self.host_seen.insert(host.to_owned(), seen);
        if let Some(r) = &record
            && self.connected(host)
        {
            self.push_host_update(r).await;
        }
        if let Some(r) = record
            && r.status == HostStatus::Active
        {
            for ri in 0..self.live.len() {
                self.admit_late_targets(ri, Some(host)).await;
            }
            if self.connected(host) {
                self.on_connected(Connected {
                    host: host.to_owned(),
                    applied_revision: r.applied_revision.clone(),
                    known_revision: r.applied_revision.clone(),
                    last_plan_digest: r.last_plan_digest.clone(),
                    ..Default::default()
                })
                .await;
            }
        }
    }

    /// A removed host leaves every live rollout it has not finished:
    /// skipped (it no longer exists, so it is neither waited for nor counted
    /// as a failure) and dropped from pending gates.
    fn forget_host(&mut self, host: &str) {
        self.clusters.remove(host);
        // A removed cluster's lease ends; a removed host's leases move.
        if self.executors.contains_key(host) {
            self.set_steward(host, None, "controller", "the cluster was removed");
        }
        self.leases_dirty = true;
        for ri in 0..self.live.len() {
            let mut gated = false;
            for p in &mut self.live[ri].record.runtime.phases {
                if let Some(g) = p.gate.as_mut() {
                    let before = g.pending.len();
                    g.pending
                        .retain(|k, _| buckle_api::split_placement_key(k).0 != host);
                    gated |= g.pending.len() != before;
                }
            }
            let untargeted = &mut self.live[ri].record.runtime.untargeted;
            let before = untargeted.len();
            untargeted.retain(|t| buckle_api::split_placement_key(t).0 != host);
            gated |= untargeted.len() != before;
            self.live[ri].dirty |= gated;
            for hi in self.live[ri].rows_of(host) {
                self.live[ri].hosts[hi].runtime.former = true;
                self.live[ri].dirty_hosts.insert(hi);
                let state = self.live[ri].hosts[hi].state;
                if matches!(
                    state,
                    HostPhase::Healthy | HostPhase::Skipped | HostPhase::RolledBack
                ) {
                    continue;
                }
                {
                    let h = &mut self.live[ri].hosts[hi];
                    h.runtime.error = Some("the host was removed".into());
                    h.runtime.disconnected_at = None;
                    h.runtime.request_id = None;
                }
                self.set_host_state(ri, hi, HostPhase::Skipped, "the host was removed");
                self.unpause_if_cleared(ri, "controller");
            }
        }
    }

    /// Tells a connected agent what changed about its host record (status,
    /// effective labels and, when active, the stable revision's secrets), as
    /// Welcome would on the next session (design §08 "Registration").
    async fn push_host_update(&self, record: &crate::store::HostRecord) {
        let mut paused_modules: Vec<String> = self
            .paused
            .iter()
            .filter(|(t, _)| t == &record.id)
            .map(|(_, unit)| unit.clone())
            .collect();
        paused_modules.sort();
        let mut update = pb::HostUpdate {
            status: crate::store::hosts_status_str(record.status).to_owned(),
            labels: record.labels.clone().into_iter().collect(),
            paused_modules,
            local_runs: Some(self.options.local_runs),
            ..Default::default()
        };
        if let Some(stable) = self.stable.clone() {
            update.stable_revision = stable.clone();
            let id = stable.clone();
            update.stable_tree_digest = self
                .store
                .call(move |db| Ok(db.revisions().get(&id)?.and_then(|r| r.tarball_digest)))
                .await
                .ok()
                .flatten()
                .unwrap_or_default();
            if record.status == HostStatus::Active
                && record.has_machine()
                && let Ok(rev) = self.revisions.load(&stable).await
            {
                let h = record.id.clone();
                let facts = self
                    .store
                    .read(move |db| db.hosts().facts_or_null(&h))
                    .await
                    .unwrap_or_default();
                let ctx = crate::fleet::record_context(record, &facts, &rev.fleet);
                let trusted = crate::fleet::trust_context(record, &rev.fleet);
                update.secrets = Some(self.secrets.for_host(&rev, &ctx, &trusted).await);
            }
        }
        self.link
            .send(&record.id, msg(server_message::Msg::HostUpdate(update)));
    }

    /// Tells each connected host what is stable now: a unit that fails goes
    /// back to it.
    async fn tell_stable(&mut self) {
        for host in self.online.clone() {
            let found = self.store.read(move |db| db.hosts().get(&host)).await;
            if let Ok(Some(record)) = found {
                self.push_host_update(&record).await;
            }
        }
    }

    // ------------------------------------------------------------ commands

    fn find_rollout(&self, id: &str) -> Result<usize, CommandError> {
        self.live
            .iter()
            .position(|l| l.record.id == id)
            .ok_or_else(|| CommandError::not_found(format!("No active rollout '{id}'.")))
    }

    fn find_host(&self, ri: usize, host: &str, workload: &str) -> Result<usize, CommandError> {
        self.live[ri].find_row(host, workload).ok_or_else(|| {
            CommandError::not_found(format!(
                "Host '{}' is not part of this rollout.",
                buckle_api::placement_key(host, Some(workload))
            ))
        })
    }

    fn command_audit(
        &mut self,
        actor: &str,
        action: &str,
        ri: usize,
        message: String,
        detail: serde_json::Value,
    ) {
        let id = self.live[ri].record.id.clone();
        let trace = self.live[ri].record.runtime.trace_id.clone();
        self.audit(actor, action, &id, message, detail, trace);
    }

    /// Starts an operator's action on `target` (see [`Command::RunAction`]):
    /// refused while the target is applying in a rollout, paused, offline
    /// (a cluster: without a connected executor) or running another action.
    #[allow(clippy::too_many_arguments)]
    async fn run_action(
        &mut self,
        actor: &str,
        target: String,
        module: String,
        action: String,
        name: String,
        revision: String,
        instances: Option<buckle_api::ActionInstances>,
        note: String,
        // Suspend and Resume running the unit's own hook: they have
        // checked what the unit is doing in a rollout themselves.
        hook: bool,
    ) -> Result<String, CommandError> {
        if !hook && buckle_core::model::reserved_action(&action) {
            return Err(CommandError::invalid(
                format!("'{action}' runs only when '{module}' is suspended or resumed."),
                &["Suspend or resume the unit instead."],
            ));
        }
        if !hook && self.paused.contains(&(target.clone(), module.clone())) {
            return Err(CommandError::conflict(
                format!(
                    "'{module}' is suspended on {target}: its actions wait until it is resumed."
                ),
                &["Resume it first."],
            ));
        }
        let applying = !hook
            && self.live.iter().any(|l| {
                l.hosts.iter().any(|h| {
                    h.host == target && (h.state.in_flight() || h.state == HostPhase::RollingBack)
                })
            });
        if applying {
            return Err(CommandError::conflict(
                format!("{target} is applying in a rollout."),
                &["Run the action once the rollout has finished with it."],
            ));
        }
        let t = target.clone();
        let (record, running) = self
            .store
            .call(move |db| Ok((db.hosts().target(&t)?, db.runs().running_action(&t)?)))
            .await
            .map_err(CommandError::internal)?;
        let record =
            record.ok_or_else(|| CommandError::not_found(format!("No target '{target}'.")))?;
        if record.status != HostStatus::Active {
            return Err(CommandError::conflict(
                format!(
                    "{target} is {:?}; actions run on active targets only.",
                    record.status
                ),
                &["Resume (or approve) it first."],
            ));
        }
        if let Some(running) = running {
            return Err(CommandError::conflict(
                format!("{running} is still running on {target}."),
                &["Wait for it to finish; its run is on the target's page."],
            ));
        }
        let session = match record.kind {
            TargetKind::Stack => {
                return Err(CommandError::invalid(
                    format!("{target} is a stack, which has no actions."),
                    &["Plan and apply it through a rollout."],
                ));
            }
            TargetKind::Host if self.eligible(&target) => target.clone(),
            TargetKind::Host => {
                return Err(CommandError::conflict(
                    format!("{target} is offline."),
                    &["Run the action once its agent reconnects."],
                ));
            }
            TargetKind::Cluster | TargetKind::Workload => self
                .executors
                .get(&target)
                .filter(|e| self.eligible(e))
                .cloned()
                .ok_or_else(|| {
                    CommandError::conflict(
                        format!("No executor of {target} is connected."),
                        &["Run the action once a rollout has picked an executor that is online."],
                    )
                })?,
        };
        let now = self.now();
        let run_id = crate::store::RunRecord::new_id();
        let label = format!("{module}/{action}");
        let span = tracing::info_span!("action.run", buckle.host = %target, buckle.module = %module, buckle.action = %action, buckle.run = %run_id);
        let run = crate::store::RunRecord {
            id: run_id.clone(),
            host: target.clone(),
            rollout: None,
            revision: revision.clone(),
            plan_digest: String::new(),
            started_at: now,
            finished_at: now,
            outcome: crate::store::RUNNING.to_owned(),
            changes: 0,
            removals: 0,
            error: None,
            trace_id: trace_id_of(&span),
            outcome_json: None,
            action: Some(label.clone()),
            local: None,
        };
        let by = actor.to_owned();
        self.store
            .call(move |db| {
                let id = db.runs().add(&run)?;
                db.runs().set_origin(&id, &by, &name)
            })
            .await
            .map_err(CommandError::internal)?;
        let workload = module.clone();
        let m = msg(server_message::Msg::Action(pb::RunAction {
            action_id: run_id.clone(),
            module,
            action,
            revision,
            traceparent: traceparent_of(&span).unwrap_or_default(),
            target: String::new(),
            workload: String::new(),
            instances: instances.map(|i| i.as_str().to_owned()).unwrap_or_default(),
        }));
        self.outbox.push(match record.kind {
            TargetKind::Host => Out::Msg(session, Box::new(m)),
            _ => Out::Targeted {
                session,
                msg: Box::new(stamp_target(m, &target, &workload)),
                target: target.clone(),
                workload,
            },
        });
        let noun = match record.kind {
            TargetKind::Host => "host",
            _ => "target",
        };
        let place = match instances {
            Some(buckle_api::ActionInstances::All) => " (every instance)",
            Some(buckle_api::ActionInstances::Any) => " (one instance)",
            None => "",
        };
        let message = if note.is_empty() {
            format!("{actor} ran {label} on {target}{place}")
        } else {
            format!("{actor} ran {label} on {target}{place}: {note}")
        };
        let mut detail = serde_json::json!({"module": label.split('/').next(), "action": label, "note": note, "run": run_id});
        if let Some(i) = instances {
            detail["instances"] = serde_json::json!(i.as_str());
        }
        self.audit(
            actor,
            &format!("{noun}.action.run"),
            &target,
            message,
            detail,
            trace_id_of(&span),
        );
        Ok(run_id)
    }

    /// What `unit` is on `target`: the target's record, the revision it
    /// runs, and what suspending or resuming the unit runs there.
    async fn unit(
        &self,
        target: &str,
        unit: &str,
    ) -> Result<(crate::store::HostRecord, String, crate::actions::UnitHooks), CommandError> {
        let t = target.to_owned();
        let (record, facts) = self
            .store
            .call(move |db| Ok((db.hosts().target(&t)?, db.hosts().facts_or_null(&t)?)))
            .await
            .map_err(CommandError::internal)?;
        let record =
            record.ok_or_else(|| CommandError::not_found(format!("No target '{target}'.")))?;
        let Some(applied) = record.applied_revision.clone() else {
            return Err(CommandError::conflict(
                format!("{target} has not applied a revision yet: it runs nothing to suspend."),
                &["Suspend it once a rollout has reached the target."],
            ));
        };
        let rev = self
            .revisions
            .load(&applied)
            .await
            .map_err(CommandError::internal)?;
        let hooks = crate::actions::unit(&rev, &record, &facts, unit).ok_or_else(|| {
            CommandError::not_found(format!(
                "{target} runs no '{unit}' at revision {}.",
                short(&applied)
            ))
        })?;
        Ok((record, applied, hooks))
    }

    /// Tells `record`'s agent (a cluster's steward) which of its units are
    /// suspended now.
    async fn tell_paused(&mut self, record: &crate::store::HostRecord) {
        match record.kind {
            TargetKind::Host => self.push_host_update(record).await,
            // A stack has no units to suspend.
            TargetKind::Stack => {}
            TargetKind::Cluster | TargetKind::Workload => {
                if let Some(steward) = self.executors.get(&record.id).cloned()
                    && self.connected(&steward)
                {
                    self.send_lease(&steward, &record.id).await;
                }
            }
        }
    }

    /// Suspends `unit` on `target` (see [`Command::Suspend`]). The pause is
    /// kept by the unit's agent (a workload's: the cluster's steward), so
    /// that one has to be connected and new enough to keep it; and the
    /// pause is in place before `@suspend` runs, so that nothing puts back
    /// what the hook stops. Suspending a suspended unit runs the hook again
    /// and takes the new note.
    async fn suspend(
        &mut self,
        actor: &str,
        target: String,
        unit: String,
        note: String,
        review_at: Option<DateTime<Utc>>,
    ) -> Result<String, CommandError> {
        let note = note.trim().to_owned();
        if note.is_empty() {
            return Err(CommandError::invalid(
                "Say why it is suspended.",
                &["The note is shown with the suspended unit and kept in the audit log."],
            ));
        }
        let (record, applied, hooks) = self.unit(&target, &unit).await?;
        if record.status != HostStatus::Active {
            return Err(CommandError::conflict(
                format!(
                    "{target} is {:?}; a unit is suspended on active targets only.",
                    record.status
                ),
                &["A target that is not active is left alone as a whole."],
            ));
        }
        let changing = self.live.iter().any(|l| {
            l.hosts.iter().any(|h| {
                h.host == target
                    && (h.state.in_flight() || h.state == HostPhase::RollingBack)
                    && match (&l.record.runtime.action, h.runtime.kind) {
                        (Some(action), _) => action.module == unit,
                        (None, TargetKind::Workload) => h.workload == unit,
                        (None, _) => true,
                    }
            })
        });
        if changing {
            return Err(CommandError::conflict(
                format!("'{unit}' on {target} is changing in a rollout."),
                &["Suspend it once the rollout has finished with it, or pause the rollout first."],
            ));
        }
        let session = match record.kind {
            TargetKind::Host => Some(target.clone()),
            TargetKind::Cluster | TargetKind::Workload | TargetKind::Stack => {
                self.executors.get(&target).cloned()
            }
        };
        if !session.is_some_and(|s| self.eligible(&s)) {
            return Err(CommandError::conflict(
                format!(
                    "{target} is out of reach: {}.",
                    match record.kind {
                        TargetKind::Host => "its agent is offline",
                        _ => "no steward of it is connected",
                    }
                ),
                &[
                    "Suspend it once the agent is back: the agent keeps the pause.",
                    "To keep rollouts off a whole host meanwhile, pause the host.",
                ],
            ));
        }
        let key = (target.clone(), unit.clone());
        let was = self.paused.contains(&key);
        let row = buckle_api::PausedUnit {
            target: target.clone(),
            unit: unit.clone(),
            note: note.clone(),
            by: actor.to_owned(),
            at: self.now(),
            review_at,
        };
        self.store
            .call(move |db| db.paused().set(&row))
            .await
            .map_err(CommandError::internal)?;
        self.paused.insert(key.clone());
        self.tell_paused(&record).await;
        let run = if hooks.suspend {
            let started = self
                .run_action(
                    actor,
                    target.clone(),
                    unit.clone(),
                    buckle_core::model::SUSPEND_ACTION.to_owned(),
                    "Suspend".to_owned(),
                    applied,
                    None,
                    note.clone(),
                    true,
                )
                .await;
            match started {
                Ok(run) => run,
                Err(e) => {
                    // Nothing was stopped: the unit is as it was.
                    if !was {
                        let (t, u) = key.clone();
                        let undone = self.store.call(move |db| db.paused().remove(&t, &u)).await;
                        if undone.is_ok() {
                            self.paused.remove(&key);
                            self.tell_paused(&record).await;
                        }
                    }
                    return Err(e);
                }
            }
        } else {
            String::new()
        };
        let mut detail = serde_json::json!({"unit": unit, "note": note});
        if let Some(at) = review_at {
            detail["review_at"] = serde_json::json!(at);
        }
        if !run.is_empty() {
            detail["run"] = serde_json::json!(run);
        }
        self.audit(
            actor,
            "target.unit.suspend",
            &target,
            format!("{actor} suspended {unit} on {target}: {note}"),
            detail,
            None,
        );
        Ok(run)
    }

    /// Resumes `unit` on `target` (see [`Command::ResumeUnit`]). A host's
    /// module declaring `@resume` stays suspended while that runs, and is
    /// let go when it succeeded (see [`Controller::lift`]); anything else
    /// is let go at once.
    async fn resume_unit(
        &mut self,
        actor: &str,
        target: String,
        unit: String,
        note: String,
    ) -> Result<String, CommandError> {
        let note = note.trim().to_owned();
        if note.is_empty() {
            return Err(CommandError::invalid(
                "Say why it is resumed.",
                &["The note is kept in the audit log."],
            ));
        }
        if !self.paused.contains(&(target.clone(), unit.clone())) {
            return Err(CommandError::conflict(
                format!("'{unit}' is not suspended on {target}."),
                &["Nothing to resume."],
            ));
        }
        // A unit the target no longer runs has nothing to run: let it go.
        let hook = match self.unit(&target, &unit).await {
            Ok((_, applied, hooks)) if hooks.resume => Some(applied),
            _ => None,
        };
        let Some(applied) = hook else {
            self.lift(actor, &target, &unit, &note).await?;
            return Ok(String::new());
        };
        let run = self
            .run_action(
                actor,
                target,
                unit,
                buckle_core::model::RESUME_ACTION.to_owned(),
                "Resume".to_owned(),
                applied,
                None,
                note.clone(),
                true,
            )
            .await?;
        self.resuming.insert(run.clone(), (actor.to_owned(), note));
        Ok(run)
    }

    /// Lifts `unit`'s pause on `target` and lets it converge: a host's
    /// agent catches the module up with a drift pass; a workload's
    /// placement goes back to the stragglers stage of the stable revision.
    async fn lift(
        &mut self,
        actor: &str,
        target: &str,
        unit: &str,
        note: &str,
    ) -> Result<(), CommandError> {
        let (t, u) = (target.to_owned(), unit.to_owned());
        let record = self
            .store
            .call(move |db| {
                db.paused().remove(&t, &u)?;
                Ok((db.hosts().target(&t)?, db.hosts().facts_or_null(&t)?))
            })
            .await
            .map_err(CommandError::internal)?;
        self.paused.remove(&(target.to_owned(), unit.to_owned()));
        let message = if note.is_empty() {
            format!("{actor} resumed {unit} on {target}")
        } else {
            format!("{actor} resumed {unit} on {target}: {note}")
        };
        self.audit(
            actor,
            "target.unit.resume",
            target,
            message,
            serde_json::json!({"unit": unit, "note": note}),
            None,
        );
        let (Some(record), facts) = record else {
            return Ok(());
        };
        self.tell_paused(&record).await;
        if record.kind != TargetKind::Host {
            self.revive_placement(&record, &facts, unit).await;
        }
        if let Some(host) = crate::views::load_summary(&self.store, &self.revisions, target).await {
            self.events.target_changed(host);
        }
        Ok(())
    }

    /// A resumed workload's placement on cluster `record` converges where
    /// a target that missed its phase does: one waiting for its plan gets
    /// it, and in the rollout whose stragglers stage is open, one that
    /// finished (what `@suspend` stopped is to start again) or missed its
    /// phase rejoins that stage, as does one the rollout never had.
    async fn revive_placement(
        &mut self,
        record: &crate::store::HostRecord,
        facts: &Arc<serde_json::Value>,
        unit: &str,
    ) {
        // Suspending it stopped its jobs: it is not as it last applied.
        let path = self.unit_path(TargetKind::Workload, &record.id, unit);
        self.applied.unsettle(&record.id, &path);
        for ri in 0..self.live.len() {
            if self.live[ri].record.runtime.action.is_some() {
                continue;
            }
            let stragglers = self.live[ri]
                .stragglers_index()
                .filter(|_| self.live[ri].record.runtime.stragglers_open);
            let row = self.live[ri].find_row(&record.id, unit);
            match (row, stragglers) {
                (Some(hi), _) if self.live[ri].hosts[hi].state == HostPhase::PlanPending => {
                    self.request_plan(ri, hi);
                }
                (Some(hi), Some(si))
                    if matches!(
                        self.live[ri].hosts[hi].state,
                        HostPhase::Healthy | HostPhase::Missed
                    ) =>
                {
                    self.keep_applied_plan(ri, hi);
                    {
                        let h = &mut self.live[ri].hosts[hi];
                        h.runtime.failing_since.clear();
                        h.runtime.request_id = None;
                        h.runtime.bake_until = None;
                        h.runtime.bake = None;
                    }
                    self.move_to_stragglers(ri, hi, si);
                }
                (None, Some(si)) => {
                    self.add_cluster_stragglers(ri, record, facts, si, false)
                        .await;
                }
                _ => {}
            }
        }
    }

    /// The names of the units that are on `target`, of its driver.
    fn names_on(&self, target: &str) -> Vec<String> {
        let driver = self.cluster_driver(target);
        let named = self.applied.units(target);
        let named = named.filter_map(|path| path.split_once('/'));
        let named = named.filter(|(of, _)| *of == driver.as_str());
        named.map(|(_, unit)| unit.to_owned()).collect()
    }

    /// Asks `target` to check for drift now (see [`Command::CheckDrift`]):
    /// a host over its own session, a cluster over its steward's. Refused
    /// with nothing applied to check, or without a connected agent that
    /// understands the request.
    async fn check_drift(
        &mut self,
        actor: &str,
        target: String,
        workload: Option<String>,
        note: String,
    ) -> Result<String, CommandError> {
        let t = target.clone();
        let record = self
            .store
            .call(move |db| db.hosts().target(&t))
            .await
            .map_err(CommandError::internal)?
            .ok_or_else(|| CommandError::not_found(format!("No target '{target}'.")))?;
        let workload = workload.filter(|w| !w.is_empty());
        if workload.is_some() && !record.kind.on_cluster() {
            return Err(CommandError::invalid(
                format!(
                    "{target} is a {}; only a cluster has workload placements.",
                    record.kind
                ),
                &["Check the whole target instead."],
            ));
        }
        if record.applied_revision.is_none() {
            return Err(CommandError::conflict(
                format!("Nothing is applied to {target} yet, so there is no drift to check."),
                &["Check again once a rollout has applied a revision to it."],
            ));
        }
        let (session, noun) = match record.kind {
            TargetKind::Host => (Some(target.clone()), "host"),
            _ => (self.executors.get(&target).cloned(), "target"),
        };
        let session = session.filter(|s| self.eligible(s)).ok_or_else(|| {
            CommandError::conflict(
                match record.kind {
                    TargetKind::Host => format!("{target} is offline."),
                    TargetKind::Stack => format!("No runner of {target} is connected."),
                    _ => format!("No steward of {target} is connected."),
                },
                &["Check again once its agent reconnects."],
            )
        })?;
        // An outside driver compares one unit at a time.
        let apart = matches!(self.cluster_driver(&target), Driver::Outside(_));
        let units: Vec<String> = match &workload {
            None if apart => self.names_on(&target),
            one => vec![one.clone().unwrap_or_default()],
        };
        for workload in units {
            let m = msg(server_message::Msg::CheckDrift(pb::CheckDrift {
                target: match record.kind {
                    TargetKind::Host => String::new(),
                    _ => target.clone(),
                },
                workload,
            }));
            self.outbox.push(Out::Msg(session.clone(), Box::new(m)));
        }
        let scope = match &workload {
            Some(w) => format!("{w} on {target}"),
            None => target.clone(),
        };
        let message = if note.is_empty() {
            format!("{actor} asked {scope} to check for drift")
        } else {
            format!("{actor} asked {scope} to check for drift: {note}")
        };
        self.audit(
            actor,
            &format!("{noun}.drift.check"),
            &target,
            message,
            serde_json::json!({"workload": workload, "session": session, "note": note}),
            None,
        );
        Ok(session)
    }

    /// Sends a node operation to `target`'s steward (see
    /// [`Command::NodeOperation`]). Refused for anything but a cluster, and
    /// without a connected steward that understands the request.
    #[allow(clippy::too_many_arguments)]
    async fn node_operation(
        &mut self,
        target: String,
        op_id: String,
        op: pb::NodeOp,
        node: String,
        aliases: Vec<String>,
        pool: String,
        revision: String,
        deadline: Option<Duration>,
    ) -> Result<String, CommandError> {
        let t = target.clone();
        let record = self
            .store
            .call(move |db| db.hosts().target(&t))
            .await
            .map_err(CommandError::internal)?
            .filter(|r| r.kind == TargetKind::Cluster)
            .ok_or_else(|| CommandError::not_found(format!("No cluster '{target}'.")))?;
        let Some(spec) = record.cluster.as_ref().map(|c| c.spec.clone()) else {
            return Err(CommandError::not_found(format!("No cluster '{target}'.")));
        };
        let session = self
            .executors
            .get(&target)
            .filter(|s| self.eligible(s))
            .cloned()
            .ok_or_else(|| {
                CommandError::conflict(
                    format!("No steward of {target} is connected."),
                    &["The node asks again on its next run, once a steward's agent is back."],
                )
            })?;
        let fleet = self.revisions.load(&revision).await.ok();
        let cluster =
            self.cluster_target(&target, &record, &spec, fleet.as_ref().map(|r| &r.fleet));
        let m = msg(server_message::Msg::NodeOperation(pb::RunNodeOperation {
            op_id,
            target,
            cluster: Some(cluster),
            op: op as i32,
            node,
            aliases,
            pool,
            revision,
            deadline: deadline.and_then(|d| d.try_into().ok()),
        }));
        self.outbox.push(Out::Msg(session.clone(), Box::new(m)));
        Ok(session)
    }

    /// Refuses, with `advice`, while a rollout is under way or queued.
    fn nothing_under_way(&self, advice: &'static [&'static str]) -> Result<(), CommandError> {
        let busy = self
            .live
            .iter()
            .find(|l| l.record.is_active() || l.record.state == RolloutState::Detected);
        let Some(live) = busy else { return Ok(()) };
        let id = &live.record.id;
        let name = buckle_api::rollout_name(id).unwrap_or_else(|| id.clone());
        Err(CommandError {
            kind: CommandErrorKind::Conflict,
            error: buckle_core::error::user(format!("Rollout {name} is under way."), advice),
        })
    }

    /// Adds rollout `record` of `revision`, still to be frozen, and returns
    /// its index.
    fn open_rollout(&mut self, mut record: RolloutRecord, revision: Arc<Revision>) -> usize {
        let span = run_span(&record.id, &record.revision, None);
        record.runtime.trace_id = trace_id_of(&span);
        record.runtime.traceparent = traceparent_of(&span);
        self.live.push(Live {
            record,
            hosts: Vec::new(),
            places: HashMap::new(),
            approvals: Vec::new(),
            revision,
            span,
            phase_spans: HashMap::new(),
            host_spans: HashMap::new(),
            dirty: true,
            dirty_hosts: BTreeSet::new(),
            told: None,
            fresh: false,
        });
        self.live.len() - 1
    }

    /// Starts an action rollout (see [`Command::StartAction`]): refused
    /// while another rollout is under way or queued, and without a stable
    /// revision (whose phases it follows).
    async fn start_action(
        &mut self,
        actor: &str,
        action: RolloutAction,
        targets: BTreeMap<String, String>,
        note: &str,
    ) -> Result<String, CommandError> {
        self.nothing_under_way(&["Run the action once it has finished, or abort it."])?;
        if targets.is_empty() {
            return Err(CommandError::invalid(
                format!("No target offers {}.", action.label),
                &["Check the selector, and that the targets run a revision declaring the action."],
            ));
        }
        let stable = self.stable.clone().ok_or_else(|| {
            CommandError::conflict(
                "There is no stable revision yet: an action rollout follows its phases.",
                &["Roll out a revision first."],
            )
        })?;
        let rev = self
            .revisions
            .load(&stable)
            .await
            .map_err(CommandError::internal)?;
        let now = self.now();
        let id = self.new_rollout_id().await?;
        let n = targets.len();
        let mut policy = rev.fleet.rollout.clone();
        if action.auto_approve {
            for p in &mut policy.phases {
                p.approval = buckle_core::model::ApprovalPolicy::Auto;
            }
        }
        let record = RolloutRecord {
            id: id.clone(),
            revision: stable.clone(),
            state: RolloutState::Detected,
            policy,
            started_at: now,
            finished_at: None,
            triggered_by: actor.to_owned(),
            runtime: RolloutRuntime {
                note: note.to_owned(),
                revision_message: format!("{} ({})", action.label, action.key()),
                action: Some(action.clone()),
                ..Default::default()
            },
        };
        let ri = self.open_rollout(record, rev);
        let message = if note.is_empty() {
            format!(
                "rollout of {} on {n} targets created by {actor}",
                action.key()
            )
        } else {
            format!(
                "rollout of {} on {n} targets created by {actor}: {note}",
                action.key()
            )
        };
        self.command_audit(
            actor,
            "rollout.detected",
            ri,
            message,
            serde_json::json!({
                "module": action.module,
                "action": action.key(),
                "selector": action.selector,
                "targets": targets.keys().collect::<Vec<_>>(),
                "note": note,
            }),
        );
        self.freeze(ri, Some(targets))
            .await
            .map_err(CommandError::internal)?;
        Ok(id)
    }

    /// An action rollout's row is ready as soon as it is frozen (or
    /// re-planned): its "plan" is the action, one digest for every target.
    fn action_planned(&mut self, ri: usize, hi: usize) {
        let Some(action) = self.live[ri].record.runtime.action.clone() else {
            return;
        };
        if !matches!(
            self.live[ri].hosts[hi].state,
            HostPhase::PlanPending | HostPhase::Planned
        ) {
            return;
        }
        {
            let h = &mut self.live[ri].hosts[hi];
            h.plan_digest = Some(action.digest());
            h.clear_plan();
            h.runtime.plan_changes = Some(1);
            h.runtime.plan_removals = Some(0);
            h.runtime.destructive = action.confirm;
            h.runtime.preview = false;
        }
        self.touch_host(ri, hi);
        self.set_host_state(ri, hi, HostPhase::Planned, "ready to run the action");
    }

    /// Sends row `hi` its action, its run stored (running) with the
    /// checkpoint before the message goes.
    fn send_action(&mut self, ri: usize, hi: usize, action: &RolloutAction) {
        let now = self.now();
        let span = self.host_span(ri, hi);
        let run_id = crate::store::RunRecord::new_id();
        let (target, workload, revision, rollout) = {
            let live = &self.live[ri];
            let h = &live.hosts[hi];
            (
                h.host.clone(),
                h.workload.clone(),
                h.runtime.revision.clone(),
                live.record.id.clone(),
            )
        };
        self.new_runs.push(crate::store::RunRecord {
            id: run_id.clone(),
            host: target,
            rollout: Some(rollout),
            revision: revision.clone(),
            plan_digest: action.digest(),
            started_at: now,
            finished_at: now,
            outcome: crate::store::RUNNING.to_owned(),
            changes: 0,
            removals: 0,
            error: None,
            trace_id: trace_id_of(&span),
            outcome_json: None,
            action: Some(action.key()),
            local: None,
        });
        {
            let h = &mut self.live[ri].hosts[hi];
            h.runtime.applied = true;
            h.runtime.apply_started_at = Some(now);
            h.runtime.apply_resends = 0;
            h.runtime.reboot = None;
            h.runtime.bake = None;
            h.runtime.action_run = Some(run_id.clone());
        }
        self.set_host_state(ri, hi, HostPhase::Applying, "action sent");
        self.touch_host(ri, hi);
        self.send_to(
            ri,
            hi,
            server_message::Msg::Action(pb::RunAction {
                action_id: run_id,
                module: action.module.clone(),
                action: action.action.clone(),
                revision,
                traceparent: traceparent_of(&span).unwrap_or_default(),
                target: String::new(),
                workload,
                instances: action
                    .instances
                    .map(|i| i.as_str().to_owned())
                    .unwrap_or_default(),
            }),
        );
    }

    /// The result of an action an action rollout sent: on success the row
    /// bakes (after its reboot, when the action asked for one), else it
    /// fails against its phase's budget.
    fn on_action_result(&mut self, host: &str, a: pb::ActionResult) {
        for ri in 0..self.live.len() {
            if self.live[ri].record.runtime.action.is_none() {
                continue;
            }
            // An executor predating placements echoes no workload: its run
            // id names the placement.
            let Some(hi) = self.live[ri]
                .find_target(host, &a.target, &a.workload)
                .or_else(|| {
                    self.live[ri].hosts.iter().position(|h| {
                        !a.target.is_empty()
                            && h.host == a.target
                            && h.runtime.executor.as_deref() == Some(host)
                            && h.runtime.action_run.as_deref() == Some(a.action_id.as_str())
                    })
                })
            else {
                continue;
            };
            let h = &self.live[ri].hosts[hi];
            if h.state != HostPhase::Applying
                || h.runtime.action_run.as_deref() != Some(a.action_id.as_str())
            {
                continue;
            }
            let outcome: Option<serde_json::Value> = serde_json::from_slice(&a.outcome_json).ok();
            self.live[ri].hosts[hi].result = serde_json::to_value(ResultView {
                revision: a.revision.clone(),
                plan_digest: a.plan_digest.clone(),
                succeeded: a.succeeded,
                changes: a.changes,
                removals: 0,
                applied_revision: String::new(),
                failed_module: if a.succeeded {
                    String::new()
                } else {
                    a.module.clone()
                },
                rolled_back_modules: Vec::new(),
                not_started_modules: Vec::new(),
                error: a.error.clone(),
                failed_checks: Vec::new(),
                outcome,
            })
            .ok();
            if a.succeeded {
                // The action's module (or workload) bakes as its run changed it.
                let changed = self.live[ri]
                    .record
                    .runtime
                    .action
                    .as_ref()
                    .map(|x| BTreeSet::from([x.module.clone()]));
                self.live[ri].hosts[hi].runtime.bake = Some(self.bake_window(ri, hi, changed));
                if let Some(reboot) = &a.reboot {
                    self.await_reboot(ri, hi, reboot);
                }
                if self.live[ri].hosts[hi].runtime.reboot.is_some() {
                    self.on_reboot_announced(ri, hi);
                } else {
                    self.start_bake(ri, hi);
                }
                continue;
            }
            let why = if a.error.is_empty() {
                "the action failed".to_owned()
            } else {
                a.error.clone()
            };
            {
                let h = &mut self.live[ri].hosts[hi];
                h.runtime.failed_module = Some(a.module.clone());
                h.runtime.error_detail = a.error_detail.as_ref().map(error_view);
                h.runtime.error = Some(why.clone());
            }
            self.fail_host(ri, hi, &why);
        }
    }

    async fn on_command(&mut self, actor: &str, command: Command) -> Result<String, CommandError> {
        match command {
            Command::RunAction {
                target,
                module,
                action,
                label,
                revision,
                instances,
                note,
            } => {
                self.run_action(
                    actor, target, module, action, label, revision, instances, note, false,
                )
                .await
            }
            Command::Suspend {
                target,
                unit,
                note,
                review_at,
            } => self.suspend(actor, target, unit, note, review_at).await,
            Command::ResumeUnit { target, unit, note } => {
                self.resume_unit(actor, target, unit, note).await
            }
            Command::Start { revision, note } => self.start(&revision, actor, &note).await,
            Command::MoveLease { target, host, note } => {
                self.move_lease_to(actor, &target, &host, &note).await
            }
            Command::CheckDrift {
                target,
                workload,
                note,
            } => self.check_drift(actor, target, workload, note).await,
            Command::NodeOperation {
                target,
                op_id,
                op,
                node,
                aliases,
                pool,
                revision,
                deadline,
            } => {
                self.node_operation(target, op_id, op, node, aliases, pool, revision, deadline)
                    .await
            }
            Command::StartAction {
                action,
                targets,
                note,
            } => self.start_action(actor, action, targets, &note).await,
            Command::Repair { scope, note } => self.repair(actor, scope, &note).await,
            Command::Approve {
                rollout,
                phase,
                digests,
                target,
                note,
            } => {
                self.approve(actor, &rollout, &phase, digests, target, &note)
                    .await
            }
            Command::Pause { rollout, note } => {
                let ri = self.find_rollout(&rollout)?;
                let pause = self.live[ri].record.runtime.pause.as_mut();
                let goes_on = pause.filter(|p| p.until_ready);
                if let Some(pause) = goes_on {
                    // It would have gone on by itself.
                    pause.until_ready = false;
                    pause.kind = "operator".to_owned();
                    pause.reason = format!("paused by {actor}");
                    self.live[ri].dirty = true;
                } else if !self.live[ri].record.is_running() {
                    return Err(CommandError::conflict(
                        "Only a running rollout can be paused.",
                        &["Check the rollout's state; it may already be paused or finished."],
                    ));
                }
                self.command_audit(
                    actor,
                    "rollout.pause",
                    ri,
                    format!("{actor} paused the rollout. {note}"),
                    serde_json::json!({"note": note}),
                );
                self.pause(ri, "operator", format!("paused by {actor}"), None);
                Ok(rollout)
            }
            Command::Resume { rollout, note } => {
                let ri = self.find_rollout(&rollout)?;
                if self.live[ri].record.state != RolloutState::Paused {
                    return Err(CommandError::conflict(
                        "Only a paused rollout can be resumed.",
                        &["Check the rollout's state."],
                    ));
                }
                // Accept the failures that caused the pause, in the current
                // phase and in earlier ones (a pre-phase gate can fail a host
                // of an earlier phase).
                let current = self.live[ri].record.runtime.current_phase;
                for p in 0..self.live[ri].record.runtime.phases.len() {
                    if p > current || self.live[ri].record.runtime.phases[p].virtual_stage {
                        continue;
                    }
                    let (failures, budget) = self.phase_failures(ri, p);
                    if failures > budget {
                        self.live[ri].record.runtime.phases[p].accepted_failures +=
                            failures - budget;
                        self.live[ri].dirty = true;
                    }
                }
                let now = self.now();
                for h in &mut self.live[ri].hosts {
                    // Its cluster gets its time again.
                    h.runtime.unready_since = h.runtime.unready_since.map(|_| now);
                }
                self.command_audit(
                    actor,
                    "rollout.resume",
                    ri,
                    format!("{actor} resumed the rollout. {note}"),
                    serde_json::json!({"note": note}),
                );
                self.unpause(ri, actor);
                // Nothing joins while the rollout is paused.
                self.admit_late_targets(ri, None).await;
                Ok(rollout)
            }
            Command::Rollback { rollout, note } => {
                let ri = self.find_rollout(&rollout)?;
                if self.live[ri].record.runtime.action.is_some() {
                    return Err(CommandError::conflict(
                        "An action rollout cannot be rolled back.",
                        &["Pause or abort it; run another action to undo what it did."],
                    ));
                }
                if !self.live[ri].record.is_active()
                    || self.live[ri].record.state == RolloutState::RollingBack
                {
                    return Err(CommandError::conflict(
                        "This rollout cannot be rolled back in its current state.",
                        &["Only a running or paused rollout can be rolled back."],
                    ));
                }
                let record = &self.live[ri].record;
                if record.runtime.repair.is_some()
                    || (record.runtime.previous_stable.is_none()
                        && self.stable.as_deref() == Some(record.revision.as_str()))
                {
                    return Err(CommandError::conflict(
                        "This rollout cannot be rolled back: it is of the revision the fleet was already on.",
                        &["Pause or abort it, or start a rollout of an older revision."],
                    ));
                }
                if self.live[ri].record.runtime.previous_stable.is_none() {
                    return Err(CommandError::conflict(
                        "There is no previous stable revision to roll back to.",
                        &[
                            "This was the fleet's first rollout; abort it instead, or start a rollout of an older revision.",
                        ],
                    ));
                }
                self.command_audit(
                    actor,
                    "rollout.rollback",
                    ri,
                    format!("{actor} started a rollback. {note}"),
                    serde_json::json!({"note": note}),
                );
                self.begin_rollback(ri, actor);
                Ok(rollout)
            }
            Command::Reject { rollout, reason } => {
                let ri = self.find_rollout(&rollout)?;
                let reason = reason.trim().to_owned();
                if reason.is_empty() {
                    return Err(CommandError::invalid(
                        "Say why the rollout is rejected.",
                        &["The reason is recorded in the audit log."],
                    ));
                }
                if self.live[ri].record.state != RolloutState::AwaitingApproval {
                    return Err(CommandError::conflict(
                        format!(
                            "Rollout '{rollout}' is not awaiting approval, so there is nothing to reject."
                        ),
                        &["Abort it instead."],
                    ));
                }
                let phase = self.live[ri]
                    .record
                    .runtime
                    .phases
                    .get(self.live[ri].record.runtime.current_phase)
                    .map(|p| p.name.clone());
                self.command_audit(
                    actor,
                    "rollout.reject",
                    ri,
                    format!("{actor} rejected the rollout: {reason}"),
                    serde_json::json!({"reason": reason, "phase": phase}),
                );
                self.finish(
                    ri,
                    RolloutState::Aborted,
                    actor,
                    &format!("rejected by {actor}: {reason}"),
                );
                Ok(rollout)
            }
            Command::Abort { rollout, note } => {
                let ri = self.find_rollout(&rollout)?;
                if self.live[ri].record.is_terminal() {
                    return Err(CommandError::conflict(
                        "This rollout has already finished.",
                        &[],
                    ));
                }
                self.command_audit(
                    actor,
                    "rollout.abort",
                    ri,
                    format!("{actor} aborted the rollout. {note}"),
                    serde_json::json!({"note": note}),
                );
                self.finish(
                    ri,
                    RolloutState::Aborted,
                    actor,
                    &format!("aborted by {actor}"),
                );
                Ok(rollout)
            }
            Command::Retry {
                rollout,
                host,
                workload,
                note,
            } => {
                let ri = self.find_rollout(&rollout)?;
                let hi = self.find_host(ri, &host, &workload)?;
                let host = buckle_api::placement_key(&host, Some(&workload));
                if !matches!(
                    self.live[ri].hosts[hi].state,
                    HostPhase::Failed
                        | HostPhase::Held
                        | HostPhase::Skipped
                        | HostPhase::Missed
                        | HostPhase::PlanPending
                        | HostPhase::Planned
                ) {
                    return Err(CommandError::conflict(
                        format!(
                            "Host '{host}' is past its plan (applying, baking or done), so it cannot be re-planned now."
                        ),
                        &["Wait for its apply and bake to finish; a failed host can be retried."],
                    ));
                }
                self.command_audit(
                    actor,
                    "rollout.host.retry",
                    ri,
                    format!("{actor} retried {host}. {note}"),
                    serde_json::json!({"host": self.live[ri].hosts[hi].host, "workload": workload, "note": note}),
                );
                self.replan(ri, hi, actor);
                Ok(rollout)
            }
            Command::RetryFailed { rollout, note } => {
                let ri = self.find_rollout(&rollout)?;
                let record = &self.live[ri].record;
                if (record.is_terminal() && !record.runtime.stragglers_open)
                    || record.state == RolloutState::RollingBack
                {
                    return Err(CommandError::conflict(
                        "This rollout cannot retry its hosts in its current state.",
                        &["Only a running or paused rollout retries its failed hosts."],
                    ));
                }
                let failed: Vec<usize> = (0..self.live[ri].hosts.len())
                    .filter(|&i| self.live[ri].hosts[i].state == HostPhase::Failed)
                    .collect();
                if failed.is_empty() {
                    return Err(CommandError::conflict(
                        "No host in this rollout has failed, so there is nothing to retry.",
                        &[],
                    ));
                }
                let names: Vec<String> = failed
                    .iter()
                    .map(|&i| self.live[ri].hosts[i].host.clone())
                    .collect();
                self.command_audit(
                    actor,
                    "rollout.retry",
                    ri,
                    format!(
                        "{actor} retried {}: {}. {note}",
                        count(names.len() as u32, "failed target", "failed targets"),
                        names.join(", ")
                    ),
                    serde_json::json!({"hosts": names, "note": note}),
                );
                for hi in failed {
                    self.replan(ri, hi, actor);
                }
                Ok(rollout)
            }
            Command::Expedite {
                rollout,
                host,
                workload,
                phase,
                note,
            } => self.expedite(actor, rollout, host, workload, phase, note),
            Command::Continue {
                rollout,
                host,
                workload,
                waive,
                note,
            } => {
                let ri = self.find_rollout(&rollout)?;
                let hi = self.find_host(ri, &host, &workload)?;
                let host = buckle_api::placement_key(&host, Some(&workload));
                let h = &self.live[ri].hosts[hi];
                if h.state != HostPhase::Failed || h.runtime.failed_checks.is_empty() {
                    return Err(CommandError::conflict(
                        format!("Host '{host}' has no failed health checks to waive."),
                        &[
                            "Continue is offered only for health failures; use retry or skip for task errors.",
                        ],
                    ));
                }
                if waive.is_empty() {
                    return Err(CommandError::invalid(
                        "Name at least one check (unit/check) to waive.",
                        &["Pass the failed checks shown on the host."],
                    ));
                }
                let unknown: Vec<&String> = waive
                    .iter()
                    .filter(|w| !h.runtime.failed_checks.contains(w))
                    .collect();
                if !unknown.is_empty() {
                    return Err(CommandError::invalid(
                        format!(
                            "Host '{host}' did not fail {}; only its failed checks ({}) can be waived.",
                            unknown
                                .iter()
                                .map(|w| w.as_str())
                                .collect::<Vec<_>>()
                                .join(", "),
                            h.runtime.failed_checks.join(", ")
                        ),
                        &["Pass the failed checks shown on the host."],
                    ));
                }
                {
                    let h = &mut self.live[ri].hosts[hi];
                    for w in &waive {
                        if !h.runtime.waived_checks.contains(w) {
                            h.runtime.waived_checks.push(w.clone());
                        }
                    }
                }
                self.command_audit(
                    actor,
                    "rollout.host.continue",
                    ri,
                    format!(
                        "{actor} continued {host} waiving {}. {note}",
                        waive.join(", ")
                    ),
                    serde_json::json!({"host": self.live[ri].hosts[hi].host, "workload": workload, "waived": waive, "note": note}),
                );
                self.replan(ri, hi, actor);
                Ok(rollout)
            }
            Command::Skip {
                rollout,
                host,
                workload,
                note,
            } => {
                let ri = self.find_rollout(&rollout)?;
                let hi = self.find_host(ri, &host, &workload)?;
                let host = buckle_api::placement_key(&host, Some(&workload));
                let state = self.live[ri].hosts[hi].state;
                if matches!(
                    state,
                    HostPhase::Healthy | HostPhase::Skipped | HostPhase::RolledBack
                ) {
                    return Err(CommandError::conflict(
                        format!("Host '{host}' has already finished."),
                        &[],
                    ));
                }
                self.command_audit(
                    actor,
                    "rollout.host.skip",
                    ri,
                    format!("{actor} skipped {host}. {note}"),
                    serde_json::json!({"host": self.live[ri].hosts[hi].host, "workload": workload, "note": note}),
                );
                self.live[ri].hosts[hi].runtime.error = Some(if note.is_empty() {
                    format!("skipped by {actor}")
                } else {
                    format!("skipped by {actor}: {note}")
                });
                self.set_host_state(ri, hi, HostPhase::Skipped, "skipped by an operator");
                self.unpause_if_cleared(ri, actor);
                Ok(rollout)
            }
            Command::Force {
                rollout,
                host,
                workload,
                note,
            } => {
                let ri = self.find_rollout(&rollout)?;
                let hi = self.find_host(ri, &host, &workload)?;
                let host = buckle_api::placement_key(&host, Some(&workload));
                let state = self.live[ri].hosts[hi].state;
                if !matches!(
                    state,
                    HostPhase::Held
                        | HostPhase::Planned
                        | HostPhase::Failed
                        | HostPhase::Healthy
                        | HostPhase::Skipped
                        | HostPhase::Missed
                ) {
                    return Err(CommandError::conflict(
                        format!(
                            "Host '{host}' is {}, so it cannot be force applied now.",
                            state.as_str()
                        ),
                        &["Wait for the host's plan or apply to finish, then force it."],
                    ));
                }
                if !self.row_session(ri, hi).is_some_and(|s| self.connected(&s)) {
                    let what = match self.live[ri].hosts[hi].runtime.kind {
                        TargetKind::Host => format!("Host '{host}' is not connected."),
                        TargetKind::Stack => format!("No runner of '{host}' is connected."),
                        TargetKind::Cluster | TargetKind::Workload => {
                            format!(
                                "Cluster '{}' has no connected executor.",
                                self.live[ri].hosts[hi].host
                            )
                        }
                    };
                    return Err(CommandError::conflict(
                        what,
                        &["Wait for the agent to reconnect, then force it again."],
                    ));
                }
                let is_stack = self.live[ri].hosts[hi].runtime.kind == TargetKind::Stack;
                if is_stack && state != HostPhase::Held {
                    return Err(CommandError::conflict(
                        format!("'{host}' applies only a plan someone has read."),
                        &["Approve its plan, or retry it for a new one."],
                    ));
                }
                // A stack held by its health has a plan to go by.
                let force_plan = !(is_stack && self.live[ri].hosts[hi].runtime.held_at_baseline);
                let released = self.live[ri].hosts[hi].runtime.released;
                self.live[ri].hosts[hi].runtime.released = true;
                if !self.may_apply(ri, hi) {
                    self.live[ri].hosts[hi].runtime.released = released;
                    return Err(CommandError::conflict(
                        format!("Rollout '{rollout}' is not running, so nothing is applied."),
                        &["Resume the rollout first, then force the host."],
                    ));
                }
                let what = match state {
                    HostPhase::Held if self.live[ri].hosts[hi].runtime.held_at_baseline => {
                        "past its failing baseline"
                    }
                    HostPhase::Planned => "without approval",
                    HostPhase::Healthy => "again",
                    _ => "with whatever it plans now",
                };
                if state != HostPhase::Held {
                    self.keep_applied_plan(ri, hi);
                }
                self.command_audit(
                    actor,
                    "rollout.host.force",
                    ri,
                    format!("{actor} force applied {host} {what}. {note}"),
                    serde_json::json!({"host": self.live[ri].hosts[hi].host, "workload": workload, "note": note, "from": state.as_str(), "force_plan": force_plan}),
                );
                {
                    let h = &mut self.live[ri].hosts[hi];
                    h.runtime.force = true;
                    h.runtime.force_plan = force_plan;
                    h.runtime.failed_checks.clear();
                    h.runtime.failed_module = None;
                    h.runtime.error = None;
                    h.runtime.error_detail = None;
                    h.runtime.needs_attention = false;
                    h.runtime.failing_since.clear();
                    h.runtime.request_id = None;
                    h.runtime.bake_until = None;
                    h.runtime.bake = None;
                    h.runtime.stale_refusals = 0;
                    if state != HostPhase::Held {
                        h.runtime.attempts += 1;
                    }
                }
                self.send_apply(ri, hi);
                self.unpause_if_cleared(ri, actor);
                Ok(rollout)
            }
        }
    }

    /// Ends the bake of `host` (or of every baking row of `phase`, or of the
    /// rollout) now, as if its window had passed: a row whose checks are
    /// failing keeps baking, so that skipping a bake never passes a
    /// regression. A skipped row's window ends now, so it no longer counts
    /// towards its phase's bake.
    fn expedite(
        &mut self,
        actor: &str,
        rollout: String,
        host: Option<String>,
        workload: String,
        phase: Option<String>,
        note: String,
    ) -> Result<String, CommandError> {
        let ri = self.find_rollout(&rollout)?;
        let record = &self.live[ri].record;
        if (record.is_terminal() && !record.runtime.stragglers_open)
            || record.state == RolloutState::RollingBack
        {
            return Err(CommandError::conflict(
                "This rollout cannot be expedited in its current state.",
                &[],
            ));
        }
        let rows: Vec<usize> = match &host {
            Some(target) => {
                let hi = self.find_host(ri, target, &workload)?;
                let name = buckle_api::placement_key(target, Some(&workload));
                if self.live[ri].hosts[hi].state != HostPhase::Baking {
                    return Err(CommandError::conflict(
                        format!("Host '{name}' is not baking, so there is nothing to expedite."),
                        &[],
                    ));
                }
                vec![hi]
            }
            None => {
                if let Some(p) = &phase
                    && !self.live[ri]
                        .record
                        .runtime
                        .phases
                        .iter()
                        .any(|x| &x.name == p)
                {
                    return Err(CommandError::not_found(format!(
                        "Rollout {rollout} has no phase '{p}'."
                    )));
                }
                (0..self.live[ri].hosts.len())
                    .filter(|&i| {
                        let h = &self.live[ri].hosts[i];
                        h.state == HostPhase::Baking && phase.as_ref().is_none_or(|p| &h.phase == p)
                    })
                    .collect()
            }
        };
        // Expediting a phase (or the rollout) also ends the current phase's
        // own window.
        let cur = self.live[ri].record.runtime.current_phase;
        let window = (host.is_none()
            && phase.as_ref().is_none_or(|p| {
                self.live[ri]
                    .record
                    .runtime
                    .phases
                    .get(cur)
                    .is_some_and(|x| &x.name == p)
            }))
        .then(|| phase_window(&self.live[ri], cur))
        .flatten()
        .filter(|until| self.now() < *until);
        if rows.is_empty() && window.is_some() {
            let name = self.live[ri].record.runtime.phases[cur].name.clone();
            self.command_audit(
                actor,
                if phase.is_some() {
                    "rollout.phase.expedite"
                } else {
                    "rollout.expedite"
                },
                ri,
                format!("{actor} ended {name}'s bake. {note}"),
                serde_json::json!({"hosts": [], "failing": [], "phase": name, "note": note}),
            );
            self.live[ri].record.runtime.phases[cur].window_ended = true;
            self.live[ri].dirty = true;
            return Ok(rollout);
        }
        if rows.is_empty() {
            return Err(CommandError::conflict(
                match &phase {
                    Some(p) => {
                        format!("No host in {p} is baking, so there is nothing to expedite.")
                    }
                    None => {
                        "No host in this rollout is baking, so there is nothing to expedite.".into()
                    }
                },
                &[],
            ));
        }
        let (failing, clear): (Vec<usize>, Vec<usize>) = rows
            .into_iter()
            .partition(|&i| !self.live[ri].hosts[i].runtime.failing_since.is_empty());
        let names = |rows: &[usize]| -> Vec<String> {
            rows.iter()
                .map(|&i| super::view::row_key(&self.live[ri].hosts[i]))
                .collect()
        };
        let (skipped, kept) = (names(&clear), names(&failing));
        if skipped.is_empty() {
            return Err(CommandError::conflict(
                format!(
                    "{} {} failing checks, so it cannot be expedited.",
                    kept.join(", "),
                    if kept.len() == 1 { "has" } else { "have" }
                ),
                &["Wait for the checks to pass, or retry or skip the host."],
            ));
        }
        let (action, subject) = match (&host, &phase) {
            (Some(h), _) => (
                "rollout.host.expedite",
                buckle_api::placement_key(h, Some(&workload)),
            ),
            (None, Some(p)) => (
                "rollout.phase.expedite",
                format!(
                    "{p}: {}: {}",
                    count(skipped.len() as u32, "target", "targets"),
                    skipped.join(", ")
                ),
            ),
            (None, None) => (
                "rollout.expedite",
                format!(
                    "{}: {}",
                    count(skipped.len() as u32, "target", "targets"),
                    skipped.join(", ")
                ),
            ),
        };
        let kept_note = if kept.is_empty() {
            String::new()
        } else {
            format!(" ({} still baking: failing checks)", kept.join(", "))
        };
        self.command_audit(
            actor,
            action,
            ri,
            format!("{actor} expedited {subject}{kept_note}. {note}"),
            serde_json::json!({"hosts": skipped, "failing": kept, "phase": phase, "note": note}),
        );
        let now = self.now();
        for hi in clear {
            self.live[ri].hosts[hi].runtime.bake_until = Some(now);
            self.finish_step(ri, hi);
        }
        if window.is_some() && kept.is_empty() {
            self.live[ri].record.runtime.phases[cur].window_ended = true;
            self.live[ri].dirty = true;
        }
        Ok(rollout)
    }

    async fn approve(
        &mut self,
        actor: &str,
        rollout: &str,
        phase: &str,
        digests: Vec<String>,
        target: Option<String>,
        note: &str,
    ) -> Result<String, CommandError> {
        let ri = self.find_rollout(rollout)?;
        if self.live[ri].record.is_terminal() && !self.live[ri].record.runtime.stragglers_open {
            return Err(CommandError::conflict(
                "This rollout has already finished.",
                &[],
            ));
        }
        let Some(pi) = self.live[ri]
            .record
            .runtime
            .phases
            .iter()
            .position(|p| p.name == phase)
        else {
            return Err(CommandError::not_found(format!(
                "This rollout has no phase '{phase}'."
            )));
        };
        // An approval gate keeps a change from rolling out blind: a phase is
        // approved only once every phase before it has finished, so its
        // approver has seen how they went.
        let running = view::unfinished_before(&self.live[ri].record, pi);
        if !running.is_empty() {
            return Err(CommandError::conflict(
                format!(
                    "Phase '{phase}' can be approved once {} {} finished.",
                    running.join(", "),
                    if running.len() == 1 { "has" } else { "have" }
                ),
                &["Review its plans now; approve it when the rollout reaches it."],
            ));
        }
        let mut hosts = self.live[ri].phase_hosts(pi);
        if let Some(target) = &target {
            hosts.retain(|&i| self.row_key(ri, i) == *target);
            if hosts.is_empty() {
                return Err(CommandError::not_found(format!(
                    "'{target}' is not part of phase '{phase}'."
                )));
            }
        }
        let what = match &target {
            Some(target) => format!("'{target}' in phase '{phase}'"),
            None => format!("phase '{phase}'"),
        };
        // Rows still to start (planned, or held at their baseline): one
        // already applying or past it has nothing left to approve.
        let planned: Vec<(String, String)> = hosts
            .iter()
            .filter_map(|&i| {
                let h = &self.live[ri].hosts[i];
                matches!(h.state, HostPhase::Planned | HostPhase::Held)
                    .then(|| h.plan_digest.clone().map(|d| (view::row_key(h), d)))?
            })
            .collect();
        if planned.is_empty() {
            return Err(CommandError::conflict(
                format!("There is no plan to approve yet for {what}."),
                &["Wait for the plans to arrive; offline hosts show as plan pending."],
            ));
        }
        let uncovered: Vec<String> = planned
            .iter()
            .filter(|(_, d)| !digests.contains(d))
            .map(|(h, d)| format!("{h} ({})", short(d)))
            .collect();
        if !uncovered.is_empty() {
            return Err(CommandError::conflict(
                format!(
                    "The approval does not cover every plan of {what}: {}.",
                    uncovered.join(", ")
                ),
                &[
                    "Reload the rollout and review the current plans; a host's plan may have changed.",
                ],
            ));
        }
        // The intents of the approved plans, so that a host whose re-plan
        // only changes content stays covered.
        let mut intents: Vec<String> = hosts
            .iter()
            .filter_map(|&i| {
                let h = &self.live[ri].hosts[i];
                let covered = h.plan_digest.as_ref().is_some_and(|d| digests.contains(d));
                covered.then(|| h.runtime.approval_digest.clone()).flatten()
            })
            .collect();
        intents.sort();
        intents.dedup();
        let now = self.now();
        let id = self.live[ri].record.id.clone();
        let (p2, a2, d2, i2, n2) = (
            phase.to_owned(),
            actor.to_owned(),
            digests.clone(),
            intents.clone(),
            note.to_owned(),
        );
        let id2 = id.clone();
        let approval_id = self
            .store
            .call(move |db| db.approvals().add(&id2, &p2, &a2, &d2, &i2, &n2, now))
            .await
            .map_err(CommandError::internal)?;
        self.live[ri].approvals.push(ApprovalRecord {
            id: approval_id,
            rollout: id.clone(),
            phase: phase.to_owned(),
            approver: actor.to_owned(),
            plan_digests: digests.clone(),
            approval_digests: intents,
            note: note.to_owned(),
            at: now,
        });
        self.live[ri].dirty = true;
        for &i in &hosts {
            self.live[ri].dirty_hosts.insert(i);
        }
        let accepted = self.accept_baselines(ri, &hosts, &digests);
        let also = if accepted.is_empty() {
            String::new()
        } else {
            format!(
                ", accepting the failing baseline of {}",
                accepted.keys().cloned().collect::<Vec<_>>().join(", ")
            )
        };
        self.command_audit(
            actor,
            "rollout.approve",
            ri,
            format!(
                "{actor} approved {what} ({}){also}. {note}",
                digests
                    .iter()
                    .map(|d| short(d))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            serde_json::json!({"phase": phase, "host": target, "plan_digests": digests, "accepted_baseline": accepted, "note": note}),
        );
        Ok(id)
    }

    /// An approval covering rows `hosts` (by `digests`) accepts the checks
    /// each already fails as its starting state: those a pre-approval
    /// reading found, or that hold it at its baseline. A held row goes back
    /// to planned, to start again from a fresh baseline. Returns the
    /// accepted checks by row.
    fn accept_baselines(
        &mut self,
        ri: usize,
        hosts: &[usize],
        digests: &[String],
    ) -> BTreeMap<String, Vec<String>> {
        let mut accepted = BTreeMap::new();
        for &i in hosts {
            let h = &mut self.live[ri].hosts[i];
            if !h.plan_digest.as_ref().is_some_and(|d| digests.contains(d)) {
                continue;
            }
            let held = h.state == HostPhase::Held && h.runtime.held_at_baseline;
            let failing = match h.state {
                _ if held => h.runtime.failed_checks.clone(),
                HostPhase::Planned => h.runtime.baseline_failing.clone(),
                _ => continue,
            };
            for c in &failing {
                if !h.runtime.accepted_baseline.contains(c) {
                    h.runtime.accepted_baseline.push(c.clone());
                }
            }
            if !failing.is_empty() {
                accepted.insert(view::row_key(h), failing);
            }
            if held {
                h.runtime.held_at_baseline = false;
                h.runtime.error = None;
                h.runtime.failed_checks.clear();
                h.runtime.request_id = None;
                h.runtime.released = true;
                self.set_host_state(
                    ri,
                    i,
                    HostPhase::Planned,
                    "failing baseline accepted by an approval",
                );
            }
        }
        accepted
    }

    // ------------------------------------------------------------ rollout lifecycle

    /// A fresh rollout id whose name no earlier rollout has, so that a name
    /// keeps finding one rollout (a clash is 1 in 2^33 per pair; the retries
    /// only bound the loop).
    async fn new_rollout_id(&self) -> Result<String, CommandError> {
        for _ in 0..8 {
            let id = new_id();
            let Some(name) = buckle_api::RolloutName::of(&id) else {
                return Ok(id);
            };
            let taken = self
                .store
                .call(move |db| db.rollouts().ids_named(&name))
                .await
                .map_err(CommandError::internal)?;
            if taken.is_empty() {
                return Ok(id);
            }
        }
        Ok(new_id())
    }

    async fn start(
        &mut self,
        revision: &str,
        actor: &str,
        note: &str,
    ) -> Result<String, CommandError> {
        let rid = revision.to_owned();
        let record = self
            .store
            .call(move |db| db.revisions().get(&rid))
            .await
            .map_err(CommandError::internal)?
            .ok_or_else(|| CommandError::not_found(format!("No revision '{revision}'.")))?;
        if record.status != RevisionStatus::Valid {
            return Err(CommandError::conflict(
                format!(
                    "Revision {} was rejected and cannot be rolled out.",
                    short(revision)
                ),
                &["Fix the validation errors shown on the revision and push a new commit."],
            ));
        }
        let rev = self
            .revisions
            .load(revision)
            .await
            .map_err(CommandError::internal)?;
        let policy = rev.fleet.rollout.clone();
        let now = self.now();
        let id = self.new_rollout_id().await?;
        self.yield_repairs(&id);
        let busy = self.nothing_under_way(&[]).is_err();
        let record = RolloutRecord {
            id: id.clone(),
            revision: revision.to_owned(),
            state: RolloutState::Detected,
            policy: policy.clone(),
            started_at: now,
            finished_at: None,
            triggered_by: actor.to_owned(),
            runtime: RolloutRuntime {
                note: note.to_owned(),
                revision_message: record.message.clone(),
                ..Default::default()
            },
        };
        let ri = self.open_rollout(record, rev);
        self.command_audit(
            actor,
            "rollout.detected",
            ri,
            format!("rollout of {} created by {actor}", short(revision)),
            serde_json::json!({"revision": revision}),
        );
        if busy {
            match policy.supersede {
                SupersedePolicy::Latest => {
                    self.skip_queued(0..ri, &id);
                    return Ok(id);
                }
                SupersedePolicy::Sequential => return Ok(id),
                SupersedePolicy::Replace => {
                    self.skip_queued(0..ri, &id);
                    for rj in 0..ri {
                        if self.live[rj].record.is_active() {
                            self.live[rj].record.runtime.superseded_by = Some(id.clone());
                            self.finish(
                                rj,
                                RolloutState::Aborted,
                                "controller",
                                &format!("superseded by {id}"),
                            );
                        }
                    }
                }
            }
        }
        self.freeze(ri, None)
            .await
            .map_err(CommandError::internal)?;
        Ok(id)
    }

    /// Every host and cluster with its latest facts, as the selectors see
    /// them. With `sync`, the clusters and stacks that revision declares are
    /// materialised as rows first. Refreshes the cluster specs and the
    /// stacks the executor pick and the stage layout read.
    async fn load_targets(
        &mut self,
        sync: Option<Arc<Revision>>,
    ) -> buckle_core::Result<Vec<(crate::store::HostRecord, Arc<serde_json::Value>)>> {
        let now = self.now();
        let (targets, stacks) = self
            .store
            .call(move |db| {
                if let Some(rev) = &sync {
                    crate::targets::sync_declared(db, rev, now)?;
                }
                let mut out = Vec::new();
                for h in db.hosts().targets()? {
                    let facts = db.hosts().facts_or_null(&h.id)?;
                    out.push((h, facts));
                }
                Ok((out, db.hosts().stacks()?))
            })
            .await?;
        let stacks: HashMap<String, KnownStack> = stacks.into_iter().map(KnownStack::of).collect();
        let clusters: HashMap<String, buckle_api::ClusterSpec> = targets
            .iter()
            .filter_map(|(h, _)| h.cluster.as_ref().map(|c| (h.id.clone(), c.spec.clone())))
            .collect();
        // A cluster that appeared (synced from a revision), went or changed
        // (a narrowed `executors`) needs its lease reviewed.
        if clusters != self.clusters || stacks != self.stacks {
            self.leases_dirty = true;
        }
        self.clusters = clusters;
        self.stacks = stacks;
        Ok(targets)
    }

    /// Freezes the target set and requests plans everywhere. An action
    /// rollout freezes `only` (target → the revision it runs the action
    /// from), each laid out as one step, and plans nothing.
    async fn freeze(
        &mut self,
        ri: usize,
        only: Option<BTreeMap<String, String>>,
    ) -> buckle_core::Result<()> {
        let revision = self.live[ri].revision.clone();
        let hosts = self.load_targets(Some(revision)).await?;
        let now = self.now();
        let live = &mut self.live[ri];
        let repair = live.record.runtime.repair.clone();
        let policy = &live.record.policy;
        let phases = crate::fleet::effective_phases(policy);
        live.record.runtime.phases = phases
            .iter()
            .map(|p| PhaseRuntime {
                name: p.name.clone(),
                state: PhaseState::Pending,
                parallel: p.parallel,
                // What a repair asks for is for its units to say.
                approval: match repair {
                    Some(_) => ApprovalPolicy::Auto,
                    None => p.approval,
                },
                bake_seconds: p.bake.unwrap_or(policy.health.bake).as_secs(),
                max_failures: p.max_failures,
                virtual_stage: false,
                accepted_failures: 0,
                started: 0,
                gate: None,
                bake_until: None,
                stages: 1,
                open_stage: 0,
                target_bake_seconds: Some(0),
                window_ended: false,
                unchanged: 0,
            })
            .collect();
        // An action rollout has nothing to roll back to, and nor has one of
        // the revision the fleet is already on.
        live.record.runtime.previous_stable = self
            .stable
            .clone()
            .filter(|stable| only.is_none() && *stable != live.record.revision);
        live.record.started_at = now;
        let (id, revision) = (live.record.id.clone(), live.revision.clone());
        let rollout_revision = live.record.revision.clone();
        let action_workload = live
            .record
            .runtime
            .action
            .as_ref()
            .map(|a| a.module.clone());
        let mut rows = Vec::new();
        let mut untargeted = Vec::new();
        let (mut going, mut stacks) = (BTreeSet::new(), None);
        if only.is_none() {
            let laid_out = self.stack_rows(ri, &phases).await;
            let names = laid_out.rows.iter();
            going.extend(
                names
                    .filter_map(|r| buckle_core::stacks::of_target(&r.host))
                    .map(str::to_owned),
            );
            stacks = Some(laid_out);
        }
        let given = self.given(&revision).await;
        for (host, facts) in &hosts {
            self.host_seen
                .insert(host.id.clone(), (host.status, host.effective_labels()));
            // An in-cluster executor runs no modules of its own.
            if host.status != HostStatus::Active || !host.has_machine() {
                continue;
            }
            let target_revision = match &only {
                Some(only) => match only.get(&host.id) {
                    Some(r) => r.clone(),
                    None => continue,
                },
                None => rollout_revision.clone(),
            };
            let mut ctx = given.context(host, facts, &revision);
            // A cluster is rolled one workload placement at a time, each in
            // the phase its labels select, when its executors take placements.
            if only.is_none() && crate::targets::is_cluster(host) {
                for p in self.placements(&revision, &ctx, host, facts, &phases).await {
                    let unchanged = match &repair {
                        Some(scope) => {
                            let at = (host, facts);
                            if p.removal
                                || !self.repairs(&given, &revision, scope, at, Some(&p.workload))
                            {
                                continue;
                            }
                            false
                        }
                        None => !self.placement_work(&given, &revision, &ctx, host, &p, &going),
                    };
                    match p.phase {
                        Some(pi) if unchanged => {
                            self.live[ri].record.runtime.phases[pi].unchanged += 1
                        }
                        Some(pi) => rows.push(placement_row(
                            &id,
                            (&host.id, self.cluster_driver(&host.id)),
                            &p,
                            pi,
                            &phases[pi].name,
                            &target_revision,
                            now,
                        )),
                        None => {
                            untargeted.push(buckle_api::placement_key(&host.id, Some(&p.workload)))
                        }
                    }
                }
                continue;
            }
            // An action rollout moves a cluster as the placement of the
            // workload declaring the action, phased by its `workload.*`.
            let (kind, workload) = match (&action_workload, host.kind) {
                (Some(w), TargetKind::Cluster) => {
                    if let Some(loaded) = revision.workload(w) {
                        ctx =
                            buckle_core::engine::placement_context(&revision, &ctx, &loaded.config);
                    }
                    (TargetKind::Workload, w.clone())
                }
                _ => (host.kind, String::new()),
            };
            let phase = crate::fleet::phase_for(&ctx, &phases);
            let mut units = None;
            if let Some(scope) = &repair {
                if !self.repairs(&given, &revision, scope, (host, facts), None) {
                    continue;
                }
                units = self.repaired_units(scope, &host.id);
            } else if kind == TargetKind::Host && only.is_none() {
                let (work, unchanged) = self.host_work(&given, &revision, host, facts, &going);
                if let Some(pi) = phase {
                    self.live[ri].record.runtime.phases[pi].unchanged += unchanged;
                }
                match work {
                    HostWork::Nothing if phase.is_some() => continue,
                    HostWork::Units(changed) => units = Some(changed),
                    HostWork::Nothing | HostWork::Everything => {}
                }
            }
            match phase {
                Some(pi) => rows.push(RolloutHostRecord {
                    rollout: id.clone(),
                    host: host.id.clone(),
                    workload,
                    phase: phases[pi].name.clone(),
                    wave: None,
                    state: HostPhase::PlanPending,
                    plan_digest: None,
                    plan: None,
                    result: None,
                    health: None,
                    created_at: now,
                    updated_at: now,
                    runtime: HostRuntime {
                        revision: target_revision,
                        phase_index: Some(pi),
                        kind,
                        driver: (kind == TargetKind::Workload)
                            .then(|| self.cluster_driver(&host.id)),
                        units,
                        ..Default::default()
                    },
                }),
                None => untargeted.push(buckle_api::placement_key(&host.id, Some(&workload))),
            }
        }
        if let Some(stacks) = stacks {
            for stack in &stacks.settled {
                if let Some(pi) = stack.phase_index {
                    self.live[ri].record.runtime.phases[pi].unchanged += 1;
                }
            }
            rows.extend(stacks.rows);
            untargeted.extend(stacks.untargeted);
            self.live[ri].record.runtime.settled_stacks = stacks.settled;
        }
        for row in &mut rows {
            row.runtime.repair = repair.is_some();
        }
        let live = &mut self.live[ri];
        live.add_rows(rows);
        live.record.runtime.untargeted = untargeted;
        live.dirty = true;
        live.dirty_hosts = (0..live.hosts.len()).collect();
        live.fresh = only.is_none() && repair.is_none();
        let n = live.hosts.len();
        let count = format!("{n} targets frozen into {} phases", phases.len());
        let cycles = self.compute_stages(ri, None, &hosts);
        if let Some(cycle) = cycles.first() {
            let cycle = cycle.join(" -> ");
            if only.is_none() {
                // Nothing can be ordered: the revision is wrong, and a
                // queued one may start.
                self.live[ri].record.runtime.refused = true;
                self.finish(
                    ri,
                    RolloutState::Aborted,
                    "controller",
                    &format!(
                        "refused: the `needs` of its targets form a cycle no ordering resolves ({cycle}); nothing was applied"
                    ),
                );
                return Ok(());
            }
            // An action still runs, under the limits alone.
            let live = &mut self.live[ri];
            for h in &mut live.hosts {
                for step in &mut h.runtime.steps {
                    step.needs.clear();
                }
            }
            let (id, trace) = (live.record.id.clone(), live.record.runtime.trace_id.clone());
            self.audit(
                "controller",
                "rollout.needs.cycle",
                &id,
                format!("the `needs` of its targets form a cycle ({cycle}); the action runs without their order"),
                serde_json::json!({"cycle": cycle}),
                trace,
            );
        }
        self.set_rollout_state(ri, RolloutState::Planning, "controller", &count);
        for hi in 0..n {
            self.request_plan(ri, hi);
        }
        if only.is_none() {
            self.preview_clusters(ri).await;
        }
        Ok(())
    }

    /// The workload placements of `record` (a cluster) for `revision`: one
    /// per workload the revision selects on it, phased by its labels and the
    /// cluster's, plus one **removal** per workload the cluster's applied
    /// revision ran that this one no longer selects. A removal goes after the
    /// placements that needed its workload, in their latest phase; one no
    /// phase names rides with the cluster's last placement.
    async fn placements(
        &self,
        revision: &Revision,
        cluster: &buckle_core::selectors::HostContext,
        record: &crate::store::HostRecord,
        facts: &Arc<serde_json::Value>,
        phases: &[buckle_core::model::PhasePolicy],
    ) -> Vec<Placement> {
        let selected = buckle_core::engine::selected_workloads(revision, cluster);
        let names: BTreeSet<&str> = selected.iter().map(|w| w.config.name.as_str()).collect();
        let mut out: Vec<Placement> = selected
            .iter()
            .map(|w| Placement {
                workload: w.config.name.clone(),
                phase: crate::fleet::phase_for(
                    &buckle_core::engine::placement_context(revision, cluster, &w.config),
                    phases,
                ),
                removal: false,
                after: Vec::new(),
            })
            .collect();
        let applied = record
            .applied_revision
            .as_deref()
            .filter(|a| *a != revision.id.0.as_str());
        if let Some(applied) = applied {
            match self.revisions.load(applied).await {
                Ok(old) => {
                    let old_ctx = crate::fleet::record_context(record, facts, &old.fleet);
                    let was = buckle_core::engine::selected_workloads(&old, &old_ctx);
                    for w in &was {
                        if names.contains(w.config.name.as_str()) {
                            continue;
                        }
                        // Its labels are the applied config's, read against
                        // the cluster as this revision declares it.
                        let ctx =
                            buckle_core::engine::placement_context(revision, cluster, &w.config);
                        let after = was
                            .iter()
                            .filter(|d| {
                                let needs = &mut d.config.needs.iter();
                                needs.any(|n| n.path() == Some(&w.config.path()))
                            })
                            .map(|d| d.config.name.clone())
                            .collect();
                        out.push(Placement {
                            workload: w.config.name.clone(),
                            phase: crate::fleet::phase_for(&ctx, phases),
                            removal: true,
                            after,
                        });
                    }
                }
                Err(e) => {
                    tracing::warn!(cluster = %record.id, revision = %applied, error = %e, "the cluster's applied revision could not be loaded; workloads it ran that left the configuration are not removed by this rollout");
                }
            }
        }
        // What it is recorded to run and the above does not know of: left by
        // a removal that did not get through, or from a revision that cannot
        // be read any more.
        let prefix = format!("{}/", self.cluster_driver(&record.id).as_str());
        for name in self.applied.units(&record.id) {
            let Some(name) = name.strip_prefix(&prefix) else {
                continue;
            };
            if !names.contains(name) && !out.iter().any(|p| p.workload == name) {
                out.push(Placement {
                    workload: name.to_owned(),
                    phase: crate::fleet::phase_for(cluster, phases),
                    removal: true,
                    after: Vec::new(),
                });
            }
        }
        // The placement that runs this server goes in the last phase, where
        // it waits for everything else (see [`Controller::own_wait`]).
        if let Some(own) = self.options.own.as_ref().filter(|o| o.target == record.id) {
            for p in out.iter_mut().filter(|p| p.workload == own.workload) {
                p.phase = p.phase.map(|_| phases.len().saturating_sub(1));
            }
        }
        let latest = out
            .iter()
            .filter(|p| !p.removal)
            .filter_map(|p| p.phase)
            .max();
        // A removal's dependents may be removals bumped here themselves:
        // phases only move later, so this settles.
        loop {
            let phases_of: Vec<(String, Option<usize>)> =
                out.iter().map(|p| (p.workload.clone(), p.phase)).collect();
            let mut moved = false;
            for p in out.iter_mut().filter(|p| p.removal) {
                let dependents = phases_of
                    .iter()
                    .filter(|(w, _)| p.after.contains(w))
                    .filter_map(|(_, phase)| *phase)
                    .max();
                let phase = p.phase.max(dependents).or(latest);
                moved |= phase != p.phase;
                p.phase = phase;
            }
            if !moved {
                break;
            }
        }
        out
    }

    /// Plans the clusters and stacks whose stage has not opened yet as previews, through
    /// an executor free now. One without a free executor stays unplanned
    /// until its stage opens, as does one whose preview fails.
    async fn preview_clusters(&mut self, ri: usize) {
        let rows: Vec<usize> = (0..self.live[ri].hosts.len())
            .filter(|&hi| {
                let h = &self.live[ri].hosts[hi];
                h.runtime.kind.is_executed()
                    && h.state == HostPhase::PlanPending
                    && !self.stage_open(ri, hi)
            })
            .collect();
        if rows.is_empty() {
            return;
        }
        self.assign_executors(ri, &rows, false).await;
        for hi in rows {
            if self.live[ri].hosts[hi].runtime.executor.is_some() {
                self.request_preview(ri, hi);
            }
        }
    }

    /// Plans again the rows of phase `p` whose stage is open but whose plan
    /// is a preview (made before it opened): the fresh plan is what applies,
    /// and needs approval again only where the approval does not cover it
    /// (see [`Controller::on_plan`] for the drift it records).
    fn refresh_previews(&mut self, ri: usize, p: usize) -> bool {
        let rows: Vec<usize> = self.live[ri]
            .phase_hosts(p)
            .into_iter()
            .filter(|&hi| {
                let h = &self.live[ri].hosts[hi];
                h.runtime.preview
                    && matches!(h.state, HostPhase::PlanPending | HostPhase::Planned)
                    && self.stage_open(ri, hi)
            })
            .collect();
        for &hi in &rows {
            {
                let h = &mut self.live[ri].hosts[hi];
                h.runtime.preview = false;
                if let Some(binding) = h
                    .runtime
                    .approval_digest
                    .clone()
                    .or_else(|| h.plan_digest.clone())
                {
                    h.runtime.previewed = Some(binding);
                }
                h.plan_digest = None;
                h.runtime.approval_digest = None;
            }
            self.set_host_state(
                ri,
                hi,
                HostPhase::PlanPending,
                "its stage opened; planning again",
            );
            self.request_plan(ri, hi);
        }
        !rows.is_empty()
    }

    /// Lays the rollout's targets out (see [`stages`]) from the `needs` of
    /// the modules selected on its hosts and of the workloads on its
    /// clusters (one unit per placement), and records each target's steps,
    /// what each step waits for and what the target runs. With `phases`,
    /// only the rows of those phases are laid out (targets admitted late):
    /// the others keep their steps. A row keeps any plan it has unless its
    /// first step narrowed to a module subset, in which case it re-plans.
    /// An action runs once on each target: in the place of the target's
    /// first step. Returns the dependency cycles no split of a host
    /// resolves.
    fn compute_stages(
        &mut self,
        ri: usize,
        phases: Option<&BTreeSet<usize>>,
        targets: &[(crate::store::HostRecord, Arc<serde_json::Value>)],
    ) -> Vec<Vec<String>> {
        self.note_machines(ri, targets);
        let rows: Vec<usize> = (0..self.live[ri].hosts.len()).collect();
        let action = self.live[ri].record.runtime.action.is_some();
        let (fleet, mut runs) = {
            let live = &self.live[ri];
            let revision = &live.revision;
            let mut fleet = stages::Fleet {
                groups: group_members(revision, targets),
                ..Default::default()
            };
            let mut runs: HashMap<usize, Vec<String>> = HashMap::new();
            let mut placements: BTreeMap<String, Vec<usize>> = BTreeMap::new();
            for &hi in &rows {
                let row = &live.hosts[hi];
                let phase = row.runtime.phase_index.unwrap_or(usize::MAX);
                match row.runtime.kind {
                    TargetKind::Host => {
                        let ctx = targets
                            .iter()
                            .find(|(h, _)| h.id == row.host)
                            .map(|(h, f)| (h, f));
                        let mut names = crate::views::selected_modules(revision, None, ctx);
                        if let Some(units) = &row.runtime.units {
                            names.retain(|n| units.contains(n));
                        }
                        runs.insert(hi, names.iter().map(|n| format!("module:{n}")).collect());
                        let modules = names
                            .into_iter()
                            .map(|name| stages::ModuleUnit {
                                needs: revision
                                    .module(&name)
                                    .map(|m| m.needs())
                                    .unwrap_or_default(),
                                name,
                            })
                            .collect();
                        fleet.hosts.push(stages::HostInput {
                            id: row.host.clone(),
                            phase,
                            modules,
                        });
                    }
                    // A cluster is its placements. Buckle 2 also had rows
                    // for a whole one.
                    TargetKind::Cluster => {}
                    TargetKind::Workload => {
                        runs.insert(hi, vec![format!("workload:{}", row.workload)]);
                        placements.entry(row.host.clone()).or_default().push(hi)
                    }
                    TargetKind::Stack => {
                        let (unit, limits) = self.stack_input(ri, hi, targets);
                        runs.insert(hi, limits);
                        fleet.stacks.push(unit);
                    }
                }
            }
            for (cluster, rows_of) in &placements {
                if let Some(c) = self.placements_input(ri, cluster, rows_of, &rows, targets) {
                    fleet.clusters.push(c);
                }
            }
            (fleet, runs)
        };
        let staged = stages::layer(&fleet);
        let laid_out = |pi: Option<usize>| match phases {
            Some(only) => pi.is_some_and(|pi| only.contains(&pi)),
            None => true,
        };
        let mut replan = Vec::new();
        for &hi in &rows {
            if !laid_out(self.live[ri].hosts[hi].runtime.phase_index) {
                continue;
            }
            let mut steps = staged
                .steps
                .get(&self.row_key(ri, hi))
                .cloned()
                .unwrap_or_else(|| vec![stages::whole()]);
            if action {
                steps.truncate(1);
                for step in &mut steps {
                    step.modules = None;
                }
            }
            // The one step of a host whose other units are left alone.
            if let Some(units) = &self.live[ri].hosts[hi].runtime.units {
                for step in steps.iter_mut().filter(|s| s.modules.is_none()) {
                    step.modules = Some(units.clone());
                }
            }
            let runs = runs.remove(&hi).unwrap_or_default();
            let h = &mut self.live[ri].hosts[hi];
            if h.runtime.runs != runs {
                h.runtime.runs = runs;
                self.live[ri].dirty_hosts.insert(hi);
            }
            let h = &mut self.live[ri].hosts[hi];
            if h.runtime.steps == steps
                || (h.runtime.steps.is_empty() && steps == [stages::whole()])
            {
                continue;
            }
            let was = h.runtime.current_step();
            h.runtime.set_steps(steps);
            let now_step = h.runtime.current_step();
            if was.modules != now_step.modules && h.plan_digest.is_some() {
                replan.push(hi);
            }
            self.live[ri].dirty_hosts.insert(hi);
        }
        for (pi, depth) in &staged.stages {
            if !laid_out(Some(*pi)) {
                continue;
            }
            if let Some(phase) = self.live[ri].record.runtime.phases.get_mut(*pi)
                && phase.stages != *depth
            {
                phase.stages = *depth;
                self.live[ri].dirty = true;
            }
        }
        for hi in replan {
            self.live[ri].hosts[hi].plan_digest = None;
            self.set_host_state(
                ri,
                hi,
                HostPhase::PlanPending,
                "its step changed; re-planning",
            );
            self.request_plan(ri, hi);
        }
        staged.cycles
    }

    /// Notes which hosts are the machines of each cluster that rollout `ri`
    /// has work for, once the cluster has said so.
    fn note_machines(
        &mut self,
        ri: usize,
        targets: &[(crate::store::HostRecord, Arc<serde_json::Value>)],
    ) {
        let live = &self.live[ri];
        let known = &live.record.runtime.machines;
        let rows = live.hosts.iter();
        let clusters: BTreeSet<&String> = rows
            .filter(|h| h.runtime.kind == TargetKind::Workload && !known.contains_key(&h.host))
            .map(|h| &h.host)
            .collect();
        let listed = |id: &str| {
            let target = targets.iter().find(|(t, _)| t.id == id)?;
            target.0.machines.as_ref().filter(|m| !m.is_empty())
        };
        let found: Vec<(String, BTreeSet<String>)> = clusters
            .into_iter()
            .filter_map(|cluster| {
                // A part of a cluster runs on what the whole does.
                let whole = self.family(cluster, &live.revision.fleet);
                let machines = listed(cluster).or_else(|| listed(&whole))?;
                let linked = crate::machines::link(machines, targets);
                let hosts = linked.into_iter().filter_map(|m| m.host).collect();
                Some((cluster.clone(), hosts))
            })
            .collect();
        if !found.is_empty() {
            self.live[ri].record.runtime.machines.extend(found);
            self.live[ri].dirty = true;
        }
    }

    fn cluster_driver(&self, cluster: &str) -> buckle_core::model::Driver {
        let kind = self.clusters.get(cluster).map(|c| c.kind.clone());
        kind.map_or(buckle_core::model::Driver::Nomad, |k| {
            crate::targets::core_kind(&k).into()
        })
    }

    /// The hosts among `rows` that are machines of `cluster`: those that its
    /// driver lists, and those that its `hosts` adds.
    fn cluster_nodes(
        &self,
        ri: usize,
        cluster: &str,
        rows: &[usize],
        targets: &[(crate::store::HostRecord, Arc<serde_json::Value>)],
    ) -> Option<Vec<String>> {
        let live = &self.live[ri];
        let spec = self.clusters.get(cluster)?;
        let fleet = &live.revision.fleet;
        let record = |id: &str| targets.iter().find(|(h, _)| h.id == id);
        let nodes_filter = spec.nodes.as_deref().and_then(crate::fleet::stored_select);
        let listed = live.record.runtime.machines.get(cluster);
        Some(
            rows.iter()
                .map(|&i| &live.hosts[i])
                .filter(|r| r.runtime.kind == TargetKind::Host)
                .filter(|r| {
                    listed.is_some_and(|all| all.contains(&r.host))
                        || nodes_filter.as_ref().is_some_and(|f| {
                            record(&r.host).is_some_and(|(h, facts)| {
                                crate::fleet::record_context(h, facts, fleet).matches(f)
                            })
                        })
                })
                .map(|r| r.host.clone())
                .collect(),
        )
    }

    /// The stage input for the placement rows `placements` of `cluster`: its
    /// node hosts among `rows` and one unit per placement, a removal's needs
    /// being the placements that needed its workload.
    fn placements_input(
        &self,
        ri: usize,
        cluster: &str,
        placements: &[usize],
        rows: &[usize],
        targets: &[(crate::store::HostRecord, Arc<serde_json::Value>)],
    ) -> Option<stages::ClusterInput> {
        let live = &self.live[ri];
        let nodes = self.cluster_nodes(ri, cluster, rows, targets)?;
        let workloads = placements
            .iter()
            .map(|&i| {
                let r = &live.hosts[i];
                let needs = if r.runtime.removal {
                    r.runtime
                        .after
                        .iter()
                        .map(|a| buckle_core::model::Need::unit(self.cluster_driver(cluster), a))
                        .collect()
                } else {
                    live.revision
                        .workload(&r.workload)
                        .map(|w| w.placement_needs(&live.revision, cluster))
                        .unwrap_or_default()
                };
                stages::WorkloadUnit {
                    name: r.workload.clone(),
                    phase: r.runtime.phase_index.unwrap_or(usize::MAX),
                    needs,
                }
            })
            .collect();
        Some(stages::ClusterInput {
            driver: self.cluster_driver(cluster),
            id: cluster.to_owned(),
            family: self.family(cluster, &live.revision.fleet),
            nodes,
            workloads,
        })
    }

    /// Compares row `hi`'s fresh plan with the preview it replaced, if any:
    /// a changed plan is recorded (audit `rollout.target.plan_drifted`) and
    /// shown on the row. Whether it needs approval again follows from the
    /// phase's policy and what its approvals cover, as for any plan.
    fn record_drift(&mut self, ri: usize, hi: usize) {
        let (target, from, to, phase) = {
            let h = &mut self.live[ri].hosts[hi];
            let Some(from) = h.runtime.previewed.take() else {
                return;
            };
            let to = h
                .runtime
                .approval_digest
                .clone()
                .or_else(|| h.plan_digest.clone())
                .unwrap_or_default();
            if from == to {
                h.runtime.drifted_from = None;
                return;
            }
            h.runtime.drifted_from = Some(from.clone());
            (view::row_key(h), from, to, h.phase.clone())
        };
        let (host, workload) = buckle_api::split_placement_key(&target);
        let (host, workload) = (host.to_owned(), workload.unwrap_or_default().to_owned());
        self.command_audit(
            "controller",
            "rollout.target.plan_drifted",
            ri,
            format!(
                "{target}: the plan changed since its preview ({} → {})",
                short(&from),
                short(&to)
            ),
            serde_json::json!({"host": host, "workload": workload, "phase": phase, "previewed": from, "planned": to}),
        );
    }

    /// Asks for row `hi`'s plan: the whole revision, or the modules of its
    /// current step. A cluster's plan, and any later step's, waits for its
    /// stage to open (it depends on what the stages before it do), so the
    /// request is a no-op until then and is made when the stage opens.
    fn request_plan(&mut self, ri: usize, hi: usize) {
        self.send_plan_request(ri, hi, false);
    }

    /// Asks for a cluster row's plan before its stage opens: a preview,
    /// planned again when the stage opens (see
    /// [`Controller::refresh_previews`]).
    fn request_preview(&mut self, ri: usize, hi: usize) {
        self.send_plan_request(ri, hi, true);
    }

    /// A plan requested before the row's stage opens is a preview.
    fn send_plan_request(&mut self, ri: usize, hi: usize, early: bool) {
        if self.live[ri].record.runtime.action.is_some() {
            self.action_planned(ri, hi);
            return;
        }
        let open = self.stage_open(ri, hi);
        if self.live[ri].hosts[hi].runtime.plan_deferred() && !open && !early {
            return;
        }
        if !self.row_eligible(ri, hi) {
            return;
        }
        // Nothing to preview by: it reads what a stack has yet to publish.
        if !open && self.awaits_outputs(ri, hi) {
            return;
        }
        let Some(session) = self.row_session(ri, hi) else {
            return;
        };
        if self.live[ri].hosts[hi].runtime.preview != !open {
            self.live[ri].hosts[hi].runtime.preview = !open;
            self.live[ri].dirty_hosts.insert(hi);
        }
        let target = self.row_target(ri, hi);
        let workload = self.live[ri].hosts[hi].workload.clone();
        let revision = self.live[ri].hosts[hi].runtime.revision.clone();
        let stable = self.stable.as_deref() == Some(revision.as_str());
        let units = self.row_units(ri, hi);
        self.outbox.push(Out::AssignAndPlan {
            session,
            target,
            workload,
            revision,
            stable,
            units,
        });
    }

    /// The units of row `hi`'s current step (none: the whole target).
    fn row_units(&self, ri: usize, hi: usize) -> Vec<String> {
        self.live[ri].hosts[hi].runtime.current_step().units()
    }

    /// Plans row `hi` again. A row that failed, was held, skipped or missed
    /// is also released to apply (a retry); one still waiting to start (to
    /// plan, planned) only gets a fresh plan and keeps its place.
    fn replan(&mut self, ri: usize, hi: usize, actor: &str) {
        self.keep_applied_plan(ri, hi);
        {
            let h = &mut self.live[ri].hosts[hi];
            let retry = !matches!(h.state, HostPhase::PlanPending | HostPhase::Planned);
            h.runtime.failed_checks.clear();
            h.runtime.failed_module = None;
            h.runtime.error = None;
            h.runtime.error_detail = None;
            h.runtime.needs_attention = false;
            h.runtime.failing_since.clear();
            h.runtime.request_id = None;
            h.runtime.bake_until = None;
            h.runtime.bake = None;
            if retry {
                h.runtime.attempts += 1;
                h.runtime.released = true;
            }
            h.runtime.stale_refusals = 0;
            h.runtime.force_plan = false;
            h.plan_digest = None;
        }
        self.set_host_state(ri, hi, HostPhase::PlanPending, "re-planning");
        self.request_plan(ri, hi);
        self.unpause_if_cleared(ri, actor);
    }

    /// Keeps the plan row `hi` applied in its current attempt (or step)
    /// before it is planned again, so that the rollout still shows what it
    /// changed: a retry plans only what is left to do. A row whose attempt
    /// never sent its Apply changed nothing, and keeps nothing.
    fn keep_applied_plan(&mut self, ri: usize, hi: usize) {
        let now = self.now();
        if self.live[ri].record.runtime.action.is_some() {
            return;
        }
        let h = &mut self.live[ri].hosts[hi];
        if h.runtime.apply_started_at.is_none() {
            return;
        }
        let Some(digest) = h.plan_digest.clone() else {
            return;
        };
        h.runtime.earlier.push(PlanAttempt {
            attempt: h.runtime.attempts + 1,
            stage: h.runtime.stage,
            digest,
            plan: h.plan.clone(),
            changes: h.runtime.plan_changes,
            removals: h.runtime.plan_removals,
            state: h.state,
            error: h.runtime.error.clone(),
            at: now,
        });
        // Its Apply is accounted for: a later attempt that fails before
        // applying keeps nothing more.
        h.runtime.apply_started_at = None;
    }

    fn pause(&mut self, ri: usize, kind: &str, reason: String, host: Option<String>) {
        if !self.live[ri].record.is_running() {
            return;
        }
        let now = self.now();
        self.live[ri].record.runtime.pause = Some(PauseInfo {
            until_ready: false,
            kind: kind.to_owned(),
            reason: reason.clone(),
            host,
            at: now,
        });
        self.set_rollout_state(ri, RolloutState::Paused, "controller", &reason);
    }

    fn unpause(&mut self, ri: usize, actor: &str) {
        if self.live[ri].record.state != RolloutState::Paused {
            return;
        }
        self.live[ri].record.runtime.pause = None;
        self.set_rollout_state(ri, RolloutState::Rolling, actor, "resumed");
    }

    /// Operator decisions on a host resume a paused rollout (design: "Paused
    /// → Rolling: resume or retry host") once what paused it is cleared: never
    /// an operator's own pause, never while a failure budget is still breached,
    /// and for a gate or local-rollback pause only once the host it named is
    /// no longer failed.
    fn unpause_if_cleared(&mut self, ri: usize, actor: &str) {
        if self.live[ri].record.state == RolloutState::Paused && self.pause_cleared(ri) {
            self.unpause(ri, actor);
        }
    }

    fn pause_cleared(&self, ri: usize) -> bool {
        let live = &self.live[ri];
        let Some(pause) = &live.record.runtime.pause else {
            return true;
        };
        if pause.kind == "operator" || self.breach(ri).is_some() {
            return false;
        }
        match pause.kind.as_str() {
            // Whatever an operator did to a host may have unblocked the
            // rest; a rollout still blocked pauses again.
            "failure_budget" | "blocked" => true,
            "gate" | "local_rollback" => pause.host.as_ref().is_none_or(|h| {
                live.find(h).is_none_or(|i| {
                    !matches!(live.hosts[i].state, HostPhase::Failed | HostPhase::Held)
                })
            }),
            _ => false,
        }
    }

    /// Failed hosts in phase `p` and the failures it tolerates.
    fn phase_failures(&self, ri: usize, p: usize) -> (u32, u32) {
        let hosts = self.live[ri].phase_hosts(p);
        let failures = hosts
            .iter()
            .filter(|&&i| self.live[ri].hosts[i].state == HostPhase::Failed)
            .count() as u32;
        let budget = self.live[ri].record.runtime.phases[p].failure_budget(hosts.len());
        (failures, budget)
    }

    /// The first phase up to the current one whose failures exceed its
    /// budget, as (phase, failures, budget), unless `on_failure: continue`.
    fn breach(&self, ri: usize) -> Option<(usize, u32, u32)> {
        let record = &self.live[ri].record;
        if record.policy.on_failure == FailurePolicy::Continue {
            return None;
        }
        let current = record.runtime.current_phase;
        (0..record.runtime.phases.len())
            .filter(|&p| p <= current && !record.runtime.phases[p].virtual_stage)
            .find_map(|p| {
                let (failures, budget) = self.phase_failures(ri, p);
                (failures > budget).then_some((p, failures, budget))
            })
    }

    /// Acts on a standing failure-budget breach per `on_failure`.
    fn on_breach(&mut self, ri: usize, p: usize, failures: u32, latest: Option<(String, String)>) {
        let phase = &self.live[ri].record.runtime.phases[p];
        let failures = count(failures, "failed target", "failed targets");
        let reason = match &latest {
            Some((host, why)) => format!(
                "phase '{}' has {failures}, more than its max_failures of {} (latest: {host}: {why})",
                phase.name,
                view::parallel_str(phase.max_failures)
            ),
            None => format!(
                "phase '{}' has {failures}, more than its max_failures of {}",
                phase.name,
                view::parallel_str(phase.max_failures)
            ),
        };
        let host = latest.map(|(h, _)| h);
        match self.live[ri].record.policy.on_failure {
            FailurePolicy::Pause => self.pause(ri, "failure_budget", reason, host),
            FailurePolicy::Rollback if self.live[ri].record.runtime.previous_stable.is_some() => {
                self.begin_rollback(ri, "controller")
            }
            FailurePolicy::Rollback => self.pause(ri, "failure_budget", reason, host),
            FailurePolicy::Continue => {}
        }
    }

    fn finish(&mut self, ri: usize, state: RolloutState, actor: &str, why: &str) {
        let now = self.now();
        self.live[ri].record.finished_at = Some(now);
        self.live[ri].record.runtime.end_reason = Some(why.to_owned());
        self.live[ri].record.runtime.stragglers_open = false;
        self.live[ri].dirty = true;
        self.live[ri].host_spans.clear();
        self.live[ri].phase_spans.clear();
        self.set_rollout_state(ri, state, actor, why);
        if state == RolloutState::Aborted {
            self.interrupt_stacks(ri, why);
        }
    }

    fn begin_rollback(&mut self, ri: usize, actor: &str) {
        let last = self.live[ri]
            .hosts
            .iter()
            .filter(|h| rollback_target(h))
            .filter_map(|h| h.runtime.phase_index)
            .max();
        self.live[ri].record.runtime.rollback_phase = last;
        self.live[ri].record.runtime.pause = None;
        self.set_rollout_state(
            ri,
            RolloutState::RollingBack,
            actor,
            "applying the previous stable revision to updated hosts, newest phase first",
        );
    }

    // ------------------------------------------------------------ per host steps

    fn approved(&self, ri: usize, hi: usize) -> bool {
        let live = &self.live[ri];
        let h = &live.hosts[hi];
        let phase = h
            .runtime
            .phase_index
            .and_then(|i| live.record.runtime.phases.get(i));
        !view::needs_approval(phase, h, &live.approvals)
    }

    fn start_baseline(&mut self, ri: usize, hi: usize) {
        let pi = self.live[ri].hosts[hi].runtime.phase_index.unwrap_or(0);
        let parallel = {
            let n = self.live[ri].phase_hosts(pi).len();
            self.live[ri].record.runtime.phases[pi].parallel.resolve(n) as u32
        };
        let unchanged = self.unchanged(ri, hi);
        let started = self.live[ri].record.runtime.phases[pi].started;
        // A target with nothing to change rides along with the current wave
        // without taking a slot of it.
        if !unchanged {
            self.live[ri].record.runtime.phases[pi].started += 1;
        }
        self.live[ri].dirty = true;
        self.live[ri].hosts[hi].wave = Some(started / parallel.max(1) + 1);
        self.live[ri].hosts[hi].runtime.waiting = None;
        if unchanged || !self.has_baseline(ri, hi) {
            // Nothing to change (or nothing there yet, or no longer): its
            // health before the run says nothing about the run, so it is not
            // checked (nor held for it).
            self.send_apply(ri, hi);
            return;
        }
        self.set_host_state(ri, hi, HostPhase::Baseline, "baseline health requested");
        self.send_baseline(ri, hi);
    }

    /// Asks for a baseline reading of row `hi` while its plan waits for an
    /// approval (once per plan), so that the approval shows, and accepts as
    /// its starting state, what already fails before the rollout touches it.
    fn probe_baseline(&mut self, ri: usize, hi: usize, busy: &HashSet<String>) {
        let h = &self.live[ri].hosts[hi];
        let wanted = h.state == HostPhase::Planned
            && h.plan_digest.is_some()
            && h.runtime.baseline_probed != h.plan_digest
            && !self.unchanged(ri, hi)
            && self.has_baseline(ri, hi)
            && self.row_eligible(ri, hi)
            && !self.row_session(ri, hi).is_some_and(|s| busy.contains(&s))
            && !self.approved(ri, hi);
        if !wanted {
            return;
        }
        let h = &mut self.live[ri].hosts[hi];
        h.runtime.baseline_probed = h.plan_digest.clone();
        self.send_baseline(ri, hi);
    }

    fn send_baseline(&mut self, ri: usize, hi: usize) {
        let request_id = new_id();
        self.live[ri].hosts[hi].runtime.request_id = Some(request_id.clone());
        self.touch_host(ri, hi);
        let span = self.host_span(ri, hi);
        self.send_to(
            ri,
            hi,
            server_message::Msg::Health(RunHealth {
                target: String::new(),
                workload: String::new(),
                revision: String::new(),
                request_id,
                scope: HealthScope::Baseline as i32,
                modules: vec![],
                until: None,
                traceparent: traceparent_of(&span).unwrap_or_default(),
            }),
        );
    }

    /// The Apply for host `hi`: its approved plan digest and the approval
    /// token over (rollout, phase, digest), identical every time it is built.
    fn build_apply(&mut self, ri: usize, hi: usize) -> Apply {
        let span = self.host_span(ri, hi);
        let live = &self.live[ri];
        let h = &live.hosts[hi];
        let digest = h.plan_digest.clone().unwrap_or_default();
        let phase = h.phase.clone();
        let rollout = live.record.id.clone();
        Apply {
            target: String::new(),
            workload: String::new(),
            revision: h.runtime.revision.clone(),
            plan_digest: digest.clone(),
            approval_token: approval_token(&self.key, &rollout, &phase, &digest),
            waived_checks: h.runtime.waived_checks.clone(),
            rollout_id: rollout,
            phase,
            force: h.runtime.force,
            traceparent: traceparent_of(&span).unwrap_or_default(),
            units: self.row_units(ri, hi),
            force_plan: h.runtime.force_plan,
            approval_digest: h.runtime.approval_digest.clone().unwrap_or_default(),
            carried_units: self.carried_units(ri, hi),
            run_id: h.runtime.apply_run.clone().unwrap_or_default(),
        }
    }

    /// A finished, stored run of host `hi`'s approved plan since its Apply was
    /// sent, when one exists (the agent acknowledged its result).
    async fn finished_run(&self, ri: usize, hi: usize) -> Option<crate::store::RunRecord> {
        let h = &self.live[ri].hosts[hi];
        let (host, digest, revision) = (
            h.host.clone(),
            h.plan_digest.clone()?,
            h.runtime.revision.clone(),
        );
        let since = h.runtime.apply_started_at?;
        let runs = self
            .store
            .call(move |db| db.runs().for_host(&host, 20))
            .await
            .ok()?;
        let any_digest = h.runtime.force_plan || h.runtime.approval_digest.is_some();
        runs.into_iter().find(|r| {
            r.local.is_none()
                && (any_digest || r.plan_digest == digest)
                && r.revision == revision
                && r.finished_at >= since
        })
    }

    /// Whether the plugin that serves row `hi`'s target is back and knows
    /// nothing of the row's Apply: it never got it, or stopped before the run
    /// left anything.
    fn apply_was_lost(&self, ri: usize, hi: usize, c: &Connected) -> bool {
        let run = self.live[ri].hosts[hi].runtime.apply_run.as_ref();
        c.new_session
            && c.unreported_runs
                .as_ref()
                .is_some_and(|runs| run.is_some_and(|run| !runs.contains(run)))
    }

    /// Re-sends the Apply of a host that reconnected without having run it.
    fn resend_apply(&mut self, ri: usize, hi: usize) {
        let now = self.now();
        let apply = self.build_apply(ri, hi);
        let host = self.live[ri].hosts[hi].host.clone();
        self.live[ri].hosts[hi].runtime.apply_started_at = Some(now);
        self.live[ri].hosts[hi].runtime.apply_resends += 1;
        self.touch_host(ri, hi);
        tracing::info!(host = %host, digest = %short(&apply.plan_digest), "re-sending the apply after a reconnect");
        self.send_to(ri, hi, server_message::Msg::Apply(apply));
    }

    fn send_apply(&mut self, ri: usize, hi: usize) {
        if !self.may_apply(ri, hi) {
            self.defer_host(
                ri,
                hi,
                "the rollout is not running; the apply waits for it to resume",
            );
            return;
        }
        // A run that disrupts a node it runs waits for the node to drain.
        if self.hold_for_drain(ri, hi) {
            return;
        }
        if let Some(action) = self.live[ri].record.runtime.action.clone() {
            self.send_action(ri, hi, &action);
            return;
        }
        let now = self.now();
        self.live[ri].hosts[hi].runtime.apply_run = Some(crate::store::RunRecord::new_id());
        let apply = self.build_apply(ri, hi);
        let h = &mut self.live[ri].hosts[hi];
        h.runtime.applied = true;
        h.runtime.apply_started_at = Some(now);
        h.runtime.apply_resends = 0;
        h.runtime.reboot = None;
        h.runtime.bake = None;
        h.runtime.confirming = false;
        h.runtime.server_boot = None;
        if self.own_row(ri) == Some(hi) {
            self.live[ri].hosts[hi].runtime.server_boot = Some(self.boot.clone());
        }
        self.set_host_state(ri, hi, HostPhase::Applying, "apply sent");
        self.placements_applying(ri, hi);
        self.touch_host(ri, hi);
        self.send_to(ri, hi, server_message::Msg::Apply(apply));
    }

    fn start_bake(&mut self, ri: usize, hi: usize) {
        let now = self.now();
        // Without the run's result (the host reconnected already on the
        // target revision), its plan says what it changed.
        if self.live[ri].hosts[hi].runtime.bake.is_none() {
            let changed = self.plan_changes(ri, hi);
            self.live[ri].hosts[hi].runtime.bake = Some(self.bake_window(ri, hi, changed));
        }
        let bake = self.bake_seconds(ri, hi);
        let why = match &self.live[ri].hosts[hi].runtime.bake {
            Some(w) if bake > w.seconds => "back from its reboot; baking".to_owned(),
            Some(w) => bake::reason(w),
            None => "applied; baking".to_owned(),
        };
        let until = now + chrono::Duration::seconds(bake as i64);
        {
            let h = &mut self.live[ri].hosts[hi];
            h.runtime.applied_at = Some(now);
            h.runtime.bake_until = Some(until);
            h.runtime.failing_since.clear();
            h.runtime.bake_reports = 0;
            h.runtime.bake_requests.clear();
            h.runtime.bake_asked_until = None;
        }
        self.set_host_state(ri, hi, HostPhase::Baking, &why);
        let row = &self.live[ri].hosts[hi];
        if row.runtime.removal && row.runtime.kind == TargetKind::Workload {
            // It runs no more, and a late reading of its checks is no failure.
            let (target, workload) = (row.host.clone(), row.workload.clone());
            let path = self.unit_path(TargetKind::Workload, &target, &workload);
            self.applied.remove(&target, &path);
        }
        if self.reads_health(ri, hi) {
            self.send_bake_request(ri, hi, until);
        }
    }

    /// [`row_reads_health`], counting a window a reboot raised.
    fn reads_health(&self, ri: usize, hi: usize) -> bool {
        self.bake_seconds(ri, hi) > 0
            || row_reads_health(
                &self.live[ri].record.runtime.phases,
                &self.live[ri].hosts[hi],
            )
    }

    /// Row `hi`'s bake window in seconds: what its step resolved to (see
    /// [`bake`]), else its phase's.
    fn bake_seconds(&self, ri: usize, hi: usize) -> u64 {
        let live = &self.live[ri];
        let bake = row_bake(&live.record.runtime.phases, &live.hosts[hi]);
        self.reboot_bake(ri, hi, bake)
    }

    /// The bake window for row `hi`'s step having changed `changed` (None:
    /// unknown, so the phase's): the phase's `bake` raised by the changed
    /// modules' (or a cluster's workloads') own.
    fn bake_window(&self, ri: usize, hi: usize, changed: Option<BTreeSet<String>>) -> BakeWindow {
        let live = &self.live[ri];
        let min = phase_bake(&live.record.runtime.phases, &live.hosts[hi]);
        let Some(changed) = changed else {
            return BakeWindow {
                seconds: min,
                ..Default::default()
            };
        };
        let revision = &live.revision;
        let row = &live.hosts[hi].runtime;
        if row.kind == TargetKind::Stack && row.removal {
            // Nothing is left to watch.
            return BakeWindow {
                unchanged: true,
                ..Default::default()
            };
        }
        bake::window(min, &changed, |name| match row.kind {
            TargetKind::Host => revision.module(name).and_then(|m| m.config.bake),
            TargetKind::Cluster | TargetKind::Workload => {
                revision.workload(name).and_then(|w| w.config.bake)
            }
            TargetKind::Stack => revision.stack(name).and_then(|s| s.config.bake),
        })
    }

    /// The strictest `approval` among the units that `plan` changes: that of
    /// the revision the target runs for one that is gone from this one. An
    /// action has none: whoever runs it has asked for it.
    async fn unit_approval(&self, ri: usize, hi: usize, plan: &PlanResult) -> ApprovalPolicy {
        let live = &self.live[ri];
        if live.record.runtime.action.is_some() {
            return ApprovalPolicy::Auto;
        }
        let row = &live.hosts[hi];
        if row.runtime.repair {
            return self.repair_approval(ri, hi, plan);
        }
        let kind = row.runtime.kind;
        // `None` when `revision` has no such unit.
        let declared = |revision: &Revision, name: &str| match kind {
            TargetKind::Host => revision.module(name).map(|m| m.config.approval),
            TargetKind::Cluster | TargetKind::Workload => {
                revision.workload(name).map(|w| w.config.approval)
            }
            // Its row carries its own.
            TargetKind::Stack => Some(None),
        };
        let mut approval = ApprovalPolicy::Auto;
        let mut gone = Vec::new();
        let changed = serde_json::from_slice(&plan.plan_json)
            .map(|plan| bake::planned(&plan))
            .unwrap_or_default();
        for name in changed {
            match declared(&live.revision, &name) {
                Some(own) => approval = approval.stricter(own.unwrap_or(ApprovalPolicy::Auto)),
                None => gone.push(name),
            }
        }
        if gone.is_empty() {
            return approval;
        }
        let target = row.host.clone();
        let applied = self
            .store
            .call(move |db| Ok(db.hosts().target(&target)?.and_then(|h| h.applied_revision)))
            .await
            .ok()
            .flatten();
        let Some(applied) = applied else {
            return approval;
        };
        match self.revisions.load(&applied).await {
            Ok(was) => gone
                .iter()
                .filter_map(|name| declared(&was, name)?)
                .fold(approval, ApprovalPolicy::stricter),
            // What they asked for cannot be read any more: ask.
            Err(_) => ApprovalPolicy::Required,
        }
    }

    /// The modules a successful run changed, from its outcome; from older
    /// agents' results, nothing when it counted no changes, else what the
    /// plan expected.
    fn result_changes(
        &self,
        ri: usize,
        hi: usize,
        result: &ApplyResult,
    ) -> Option<BTreeSet<String>> {
        if let Ok(outcome) =
            serde_json::from_slice::<buckle_core::engine::ApplyOutcome>(&result.outcome_json)
        {
            return Some(bake::changed(&outcome));
        }
        if result.changes == 0 && result.removals == 0 {
            return Some(BTreeSet::new());
        }
        self.plan_changes(ri, hi)
    }

    /// The modules row `hi`'s plan expects to change, when it has one.
    fn plan_changes(&self, ri: usize, hi: usize) -> Option<BTreeSet<String>> {
        self.live[ri].hosts[hi].runtime.planned.clone()
    }

    /// Row `hi` is in flight and holds a slot of its phase's `parallel`.
    fn takes_slot(&self, ri: usize, hi: usize) -> bool {
        self.live[ri].hosts[hi].state.in_flight() && !self.unchanged(ri, hi)
    }

    /// Row `hi`'s plan changes nothing (no changes, removals or deferred
    /// modules): its health does not gate the rollout, and it takes no slot
    /// of its phase's `parallel`.
    fn unchanged(&self, ri: usize, hi: usize) -> bool {
        limits::unchanged(&self.live[ri].hosts[hi])
    }

    /// The workloads whose checks gate cluster row `hi` (its baseline, bake
    /// and gates): those its plan changes (a placement's plan names its own
    /// workload at most), so a workload this rollout leaves alone, already
    /// unhealthy, does not hold it. None (every check gates) for a host, or
    /// a cluster without a plan.
    fn gated_workloads(&self, ri: usize, hi: usize) -> Option<BTreeSet<String>> {
        self.live[ri].hosts[hi]
            .runtime
            .kind
            .on_cluster()
            .then(|| self.plan_changes(ri, hi))
            .flatten()
    }

    /// Row `hi`'s required, failing, non-waived checks in `results`, of the
    /// workloads that gate it.
    fn failures_of(&self, ri: usize, hi: usize, results: &[pb::HealthResult]) -> Vec<String> {
        let h = &self.live[ri].hosts[hi];
        let gated = self.gated_workloads(ri, hi);
        results
            .iter()
            .filter(|r| is_failure(r, &h.runtime.waived_checks))
            .filter(|r| gated.as_ref().is_none_or(|g| g.contains(&r.module)))
            .map(check_name)
            .collect()
    }

    /// A host back from a reboot bakes for at least `settle` (and a minute),
    /// and must report: its run deferred health checks to after the reboot.
    fn reboot_bake(&self, ri: usize, hi: usize, bake: u64) -> u64 {
        let back = self.live[ri].hosts[hi]
            .runtime
            .reboot
            .as_ref()
            .is_some_and(|w| w.back_at.is_some());
        if !back {
            return bake;
        }
        let settle = self.live[ri].record.policy.settle.as_secs();
        bake.max(settle).max(MIN_POST_REBOOT_BAKE)
    }

    /// Records the reboot a host's result announced.
    fn await_reboot(&mut self, ri: usize, hi: usize, reboot: &pb::Reboot) {
        let now = self.now();
        let wait = duration_of(reboot.delay.as_ref()) + duration_of(reboot.timeout.as_ref());
        self.live[ri].hosts[hi].runtime.reboot = Some(RebootWait {
            boot_id: non_empty(&reboot.boot_id),
            requested_by: reboot.requested_by.clone(),
            since: now,
            until: now + wait,
            back_at: None,
        });
        self.touch_host(ri, hi);
    }

    /// The host applied and is about to reboot: wait for it, unless the
    /// result reached the server only after the reboot (on a session from
    /// another boot).
    fn on_reboot_announced(&mut self, ri: usize, hi: usize) {
        let host = self.live[ri].hosts[hi].host.clone();
        let boot = self.boot_ids.get(&host).cloned();
        let Some(wait) = self.live[ri].hosts[hi].runtime.reboot.clone() else {
            return;
        };
        self.live[ri].hosts[hi].runtime.disconnected_at = None;
        let already_back = self.connected(&host)
            && wait.boot_id.is_some()
            && boot.is_some()
            && wait.back_on(boot.as_deref());
        let why = if wait.requested_by.is_empty() {
            "applied; rebooting".to_owned()
        } else {
            format!("applied; rebooting for {}", wait.requested_by.join(", "))
        };
        self.set_host_state(ri, hi, HostPhase::Rebooting, &why);
        if already_back {
            self.back_from_reboot(ri, hi);
        }
    }

    /// The agent is back from a new boot: bake it.
    fn back_from_reboot(&mut self, ri: usize, hi: usize) {
        let now = self.now();
        let (host, phase, rollout, trace, since) = {
            let live = &mut self.live[ri];
            let h = &mut live.hosts[hi];
            let since = h.runtime.reboot.as_mut().map(|w| {
                w.back_at = Some(now);
                w.since
            });
            (
                h.host.clone(),
                h.phase.clone(),
                live.record.id.clone(),
                live.record.runtime.trace_id.clone(),
                since.unwrap_or(now),
            )
        };
        let took = (now - since).num_seconds().max(0);
        self.audit(
            "controller",
            "rollout.host.rebooted",
            &rollout,
            format!("{host}: back from its reboot after {took}s; baking"),
            serde_json::json!({"host": host, "phase": phase, "seconds": took}),
            trace,
        );
        self.start_bake(ri, hi);
    }

    /// The agent could not start the reboot its result announced.
    fn on_reboot_failed(&mut self, host: &str, failed: pb::RebootFailed) {
        let boot = non_empty(&failed.boot_id);
        for ri in 0..self.live.len() {
            let Some(hi) = self.live[ri].find(host) else {
                continue;
            };
            let h = &self.live[ri].hosts[hi];
            if h.state != HostPhase::Rebooting
                || h.runtime
                    .reboot
                    .as_ref()
                    .is_some_and(|w| boot.is_some() && w.back_on(boot.as_deref()))
            {
                continue;
            }
            let why = format!("the reboot did not happen: {}", failed.error);
            self.live[ri].hosts[hi].runtime.error = Some(why.clone());
            self.fail_host(ri, hi, &why);
        }
    }

    /// How long after its bake window a connected host that never sent a
    /// bake report is given before it fails.
    fn bake_report_grace(&self, ri: usize) -> chrono::Duration {
        let settle =
            chrono::Duration::from_std(self.live[ri].record.policy.settle).unwrap_or_default();
        settle.max(chrono::Duration::minutes(1))
    }

    /// Until when row `hi`'s agent must sample its bake: the window and,
    /// while a required check fails, that check's settle (it is followed
    /// until it recovers or counts as a regression).
    fn bake_watch_until(&self, ri: usize, hi: usize) -> Option<DateTime<Utc>> {
        let settle =
            chrono::Duration::from_std(self.live[ri].record.policy.settle).unwrap_or_default();
        let h = &self.live[ri].hosts[hi];
        let failing = h.runtime.failing_since.values().min().map(|s| *s + settle);
        h.runtime.bake_until.into_iter().chain(failing).max()
    }

    fn send_bake_request(&mut self, ri: usize, hi: usize, until: DateTime<Utc>) {
        let span = self.host_span(ri, hi);
        let request_id = new_id();
        self.live[ri].hosts[hi].runtime.bake_asked_until = Some(until);
        {
            let requests = &mut self.live[ri].hosts[hi].runtime.bake_requests;
            requests.push(request_id.clone());
            // A handful is plenty (one per reconnect).
            if requests.len() > 8 {
                requests.remove(0);
            }
        }
        self.touch_host(ri, hi);
        self.send_to(
            ri,
            hi,
            server_message::Msg::Health(RunHealth {
                target: String::new(),
                workload: String::new(),
                revision: String::new(),
                request_id,
                scope: HealthScope::Bake as i32,
                modules: vec![],
                until: Some(timestamp(until)),
                traceparent: traceparent_of(&span).unwrap_or_default(),
            }),
        );
    }

    /// Row `hi`'s bake ended here before the window its agent samples (an
    /// expedite, a skip, a failure): the agent is told, so the bake stops
    /// holding the target's queue (a host's, or a cluster's lane) until the
    /// old window ends. Any rollout instruction for the same target stops a
    /// bake there; a one-off bake reading is the smallest, and every agent
    /// knows it.
    fn end_agent_bake(&mut self, ri: usize, hi: usize) {
        let now = self.now();
        let Some(asked) = self.live[ri].hosts[hi].runtime.bake_asked_until else {
            return;
        };
        if asked <= now + chrono::Duration::from_std(BAKE_STOP_MARGIN).unwrap_or_default() {
            return;
        }
        let span = self.host_span(ri, hi);
        self.send_to(
            ri,
            hi,
            server_message::Msg::Health(RunHealth {
                target: String::new(),
                workload: String::new(),
                revision: String::new(),
                request_id: new_id(),
                scope: HealthScope::Bake as i32,
                modules: vec![],
                until: None,
                traceparent: traceparent_of(&span).unwrap_or_default(),
            }),
        );
    }

    fn send_rollback(&mut self, ri: usize, hi: usize) {
        let Some(prev) = self.live[ri].record.runtime.previous_stable.clone() else {
            return;
        };
        let span = self.host_span(ri, hi);
        let rollout = self.live[ri].record.id.clone();
        self.send_to(
            ri,
            hi,
            server_message::Msg::Rollback(pb::Rollback {
                target: String::new(),
                workload: String::new(),
                revision: prev,
                reason: format!("rollout {rollout} is being rolled back"),
                rollout_id: rollout,
                traceparent: traceparent_of(&span).unwrap_or_default(),
                units: self.live[ri].hosts[hi].runtime.covered().units(),
                carried_units: self.carried_units(ri, hi),
                run_id: self.live[ri].hosts[hi]
                    .runtime
                    .apply_run
                    .clone()
                    .unwrap_or_default(),
            }),
        );
    }

    /// Host `hi` belongs to a phase after the one being worked on.
    fn later_phase(&self, ri: usize, hi: usize) -> bool {
        !self.is_virtual(ri, hi)
            && self.live[ri].hosts[hi]
                .runtime
                .phase_index
                .is_some_and(|p| p > self.live[ri].record.runtime.current_phase)
    }

    fn is_virtual(&self, ri: usize, hi: usize) -> bool {
        self.live[ri].hosts[hi]
            .runtime
            .phase_index
            .and_then(|i| self.live[ri].record.runtime.phases.get(i))
            .is_some_and(|p| p.virtual_stage)
    }

    /// Row `hi` baked: healthy, unless a later step waits, in which case it
    /// moves on to that step and plans it once what the step needs is done.
    fn finish_step(&mut self, ri: usize, hi: usize) {
        self.live[ri].hosts[hi].runtime.confirming = false;
        // A node the rollout drained goes back before the row is healthy
        // (or waits for its next step).
        if self.hold_for_undrain(ri, hi) {
            return;
        }
        let Some(next) = self.live[ri].hosts[hi].runtime.next_step().cloned() else {
            self.set_host_state(ri, hi, HostPhase::Healthy, "baked");
            return;
        };
        self.end_agent_bake(ri, hi);
        self.keep_applied_plan(ri, hi);
        let (host, from) = {
            let h = &mut self.live[ri].hosts[hi];
            let from = h.runtime.stage;
            h.runtime.step += 1;
            h.runtime.stage = next.stage;
            h.runtime.opened = false;
            h.runtime.waiting = None;
            h.plan_digest = None;
            h.clear_plan();
            h.result = None;
            h.wave = None;
            h.runtime.request_id = None;
            h.runtime.bake_until = None;
            h.runtime.bake = None;
            h.runtime.failing_since.clear();
            h.runtime.bake_reports = 0;
            h.runtime.bake_requests.clear();
            h.runtime.bake_asked_until = None;
            h.runtime.approval_digest = None;
            h.runtime.plan_changes = None;
            h.runtime.plan_removals = None;
            h.runtime.destructive = false;
            h.runtime.deferred_modules.clear();
            h.runtime.force = false;
            h.runtime.force_plan = false;
            h.runtime.reboot = None;
            h.runtime.stale_refusals = 0;
            h.runtime.apply_resends = 0;
            h.runtime.preview = false;
            h.runtime.previewed = None;
            h.runtime.drifted_from = None;
            (view::row_key(h), from)
        };
        let (id, phase, trace, workload) = {
            let live = &self.live[ri];
            (
                live.record.id.clone(),
                live.hosts[hi].phase.clone(),
                live.record.runtime.trace_id.clone(),
                live.hosts[hi].workload.clone(),
            )
        };
        self.live[ri].host_spans.remove(&host);
        let key = host;
        let host = buckle_api::split_placement_key(&key).0.to_owned();
        self.audit(
            "controller",
            "rollout.host.staged",
            &id,
            format!(
                "{key}: stage {} applied and baked; waits for stage {}",
                from + 1,
                next.stage + 1
            ),
            serde_json::json!({"host": host, "workload": workload, "phase": phase, "from_stage": from, "stage": next.stage}),
            trace,
        );
        self.set_host_state(
            ri,
            hi,
            HostPhase::PlanPending,
            "its step is done; the next plans once what it needs is done",
        );
        self.request_plan(ri, hi);
    }

    fn fail_host(&mut self, ri: usize, hi: usize, why: &str) {
        if self.live[ri].hosts[hi].runtime.error.is_none() {
            self.live[ri].hosts[hi].runtime.error = Some(why.to_owned());
        }
        self.set_host_state(ri, hi, HostPhase::Failed, why);
        if self.is_virtual(ri, hi) {
            return;
        }
        let Some(pi) = self.live[ri].hosts[hi].runtime.phase_index else {
            return;
        };
        let (failures, budget) = self.phase_failures(ri, pi);
        if failures <= budget {
            return;
        }
        let host = self.row_key(ri, hi);
        self.on_breach(ri, pi, failures, Some((host, why.to_owned())));
    }

    // ------------------------------------------------------------ timers

    fn next_deadline(&self) -> Option<DateTime<Utc>> {
        let now = self.now();
        let settle =
            |l: &Live| chrono::Duration::from_std(l.record.policy.settle).unwrap_or_default();
        let timeout =
            chrono::Duration::from_std(self.options.disconnect_timeout).unwrap_or_default();
        let mut next: Option<DateTime<Utc>> = None;
        let mut consider = |t: DateTime<Utc>| {
            next = Some(next.map_or(t, |n| n.min(t)));
        };
        consider(self.leases_due);
        if let Some(t) = self.flush_retry {
            consider(t);
        }
        for l in &self.live {
            if l.record.is_running()
                && let Some(until) = phase_window(l, l.record.runtime.current_phase)
                && until > now
            {
                consider(until);
            }
            for h in &l.hosts {
                if h.state == HostPhase::Baking {
                    for since in h.runtime.failing_since.values() {
                        consider(*since + settle(l));
                    }
                    // A window already past is a deadline only when it can
                    // complete the host now; while a check is followed through
                    // settle it would spin (settle is the deadline then), and
                    // a host that has not reported is waited for a grace.
                    let window = row_reads_health(&l.record.runtime.phases, h)
                        || h.runtime
                            .reboot
                            .as_ref()
                            .is_some_and(|w| w.back_at.is_some());
                    if let Some(u) = h.runtime.bake_until {
                        if u > now
                            || (h.runtime.failing_since.is_empty()
                                && (!window
                                    || (h.runtime.bake_reports > 0 && self.connected(&h.host))))
                        {
                            consider(u);
                        } else if window && h.runtime.bake_reports == 0 {
                            let grace = settle(l).max(chrono::Duration::minutes(1));
                            if u + grace > now {
                                consider(u + grace);
                            }
                        }
                    }
                }
                if let Some(d) = h.runtime.disconnected_at {
                    consider(d + timeout);
                }
                // A cluster that is not ready stops the rollout once its time
                // is up, though nothing else happens by then.
                if let Some(since) = h.runtime.unready_since
                    && matches!(h.state, HostPhase::PlanPending | HostPhase::Planned)
                    && since + timeout > now
                {
                    consider(since + timeout + chrono::Duration::milliseconds(1));
                }
                if h.state == HostPhase::Rebooting
                    && let Some(w) = &h.runtime.reboot
                {
                    consider(w.until);
                }
                if h.state == HostPhase::Applying
                    && let Some(started) = h.runtime.apply_started_at
                {
                    consider(started + self.apply_timeout(h));
                }
                Controller::node_deadlines(h, &mut consider);
            }
        }
        next
    }

    async fn on_time(&mut self) {
        let now = self.now();
        let timeout =
            chrono::Duration::from_std(self.options.disconnect_timeout).unwrap_or_default();
        // Node operations time out in finished rollouts too: one handing a
        // node back after a rollback stays live until it has.
        for ri in 0..self.live.len() {
            for hi in 0..self.live[ri].hosts.len() {
                self.node_timeouts(ri, hi);
            }
        }
        for ri in 0..self.live.len() {
            if self.live[ri].record.is_terminal() && !self.live[ri].record.runtime.stragglers_open {
                continue;
            }
            let settle =
                chrono::Duration::from_std(self.live[ri].record.policy.settle).unwrap_or_default();
            for hi in 0..self.live[ri].hosts.len() {
                let h = &self.live[ri].hosts[hi];
                let host = view::row_key(h);
                if h.state == HostPhase::Baking {
                    let regressed: Vec<String> = h
                        .runtime
                        .failing_since
                        .iter()
                        .filter(|(_, since)| **since + settle <= now)
                        .map(|(k, _)| k.clone())
                        .collect();
                    if !regressed.is_empty() {
                        self.live[ri].hosts[hi].runtime.failed_checks = regressed.clone();
                        let why = format!(
                            "bake regression: {} failing for longer than settle",
                            regressed.join(", ")
                        );
                        self.fail_host(ri, hi, &why);
                        continue;
                    }
                    // Baked: the window passed without a required check
                    // failing, and the host is connected and has reported
                    // (when it has a window at all).
                    let window = self.reads_health(ri, hi);
                    // Past the window, a failing check is followed through
                    // settle, but the agent samples only until the `until`
                    // it was asked for: ask it to cover the rest.
                    let h = &self.live[ri].hosts[hi];
                    if window
                        && h.runtime.bake_until.is_some_and(|u| u <= now)
                        && !h.runtime.failing_since.is_empty()
                        && self.row_connected(ri, hi)
                        && let Some(until) = self.bake_watch_until(ri, hi)
                        && until > now
                        && h.runtime.bake_asked_until.is_none_or(|a| a < until)
                    {
                        self.send_bake_request(ri, hi, until);
                    }
                    let h = &self.live[ri].hosts[hi];
                    let reported = !window || h.runtime.bake_reports > 0;
                    let ended = h.runtime.bake_until.filter(|u| *u <= now);
                    if let Some(until) = ended
                        && h.runtime.failing_since.is_empty()
                        && !h.runtime.confirming
                    {
                        if reported && (!window || self.row_back(ri, hi)) {
                            self.finish_step(ri, hi);
                            continue;
                        }
                        if !reported
                            && self.row_back(ri, hi)
                            && until + self.bake_report_grace(ri) <= now
                        {
                            let why = "sent no health report during its bake".to_owned();
                            self.live[ri].hosts[hi].runtime.error = Some(why.clone());
                            self.fail_host(ri, hi, &why);
                            continue;
                        }
                    }
                }
                let h = &self.live[ri].hosts[hi];
                if h.state == HostPhase::Rebooting
                    && let Some(w) = h.runtime.reboot.clone()
                    && w.until <= now
                {
                    let secs = (w.until - w.since).num_seconds().max(0);
                    let why = if self.row_connected(ri, hi) {
                        format!(
                            "still up on the same boot {secs}s after its run asked for a reboot"
                        )
                    } else {
                        format!("did not come back from its reboot within {secs}s")
                    };
                    self.live[ri].hosts[hi].runtime.error = Some(why.clone());
                    self.fail_host(ri, hi, &why);
                    continue;
                }
                let h = &self.live[ri].hosts[hi];
                let apply_timeout = self.apply_timeout(h);
                if h.state == HostPhase::Applying
                    && h.runtime
                        .apply_started_at
                        .is_some_and(|started| started + apply_timeout <= now)
                {
                    let mins = apply_timeout.num_minutes();
                    let why = format!("no apply result within {mins}m");
                    self.live[ri].hosts[hi].runtime.error = Some(why.clone());
                    self.fail_host(ri, hi, &why);
                    continue;
                }
                let h = &self.live[ri].hosts[hi];
                if h.runtime
                    .disconnected_at
                    .is_some_and(|d| d + timeout <= now)
                    && self.row_connected(ri, hi)
                {
                    // Back (its reconnect was handled elsewhere): not a
                    // deadline any more.
                    self.live[ri].hosts[hi].runtime.disconnected_at = None;
                    self.touch_host(ri, hi);
                    continue;
                }
                let h = &self.live[ri].hosts[hi];
                if let Some(d) = h.runtime.disconnected_at
                    && d + timeout <= now
                    && !self.row_connected(ri, hi)
                {
                    let state = h.state;
                    if h.runtime.kind.is_executed() {
                        self.live[ri].hosts[hi].runtime.disconnected_at = None;
                        self.touch_host(ri, hi);
                        self.executor_lost(ri, hi).await;
                        continue;
                    }
                    self.live[ri].hosts[hi].runtime.disconnected_at = None;
                    self.touch_host(ri, hi);
                    let mins = self.options.disconnect_timeout.as_secs() / 60;
                    let why = format!("disconnected for more than {mins}m");
                    if state.in_flight() {
                        self.live[ri].hosts[hi].runtime.error = Some(why.clone());
                        self.fail_host(ri, hi, &why);
                    } else if state == HostPhase::RollingBack {
                        self.live[ri].hosts[hi].runtime.error =
                            Some(format!("rollback failed: {why}"));
                        self.set_host_state(
                            ri,
                            hi,
                            HostPhase::Failed,
                            "rollback failed; needs attention",
                        );
                    }
                    let gate = self.live[ri].record.runtime.phases.iter().position(|p| {
                        p.gate
                            .as_ref()
                            .is_some_and(|g| g.pending.contains_key(&host))
                    });
                    if let Some(pi) = gate {
                        let name = self.live[ri].record.runtime.phases[pi].name.clone();
                        self.live[ri].hosts[hi].runtime.failed_checks.clear();
                        let why = format!("pre-phase gate after '{name}': {why}");
                        self.fail_gate(ri, pi, &host, &why);
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------ driving

    async fn drive(&mut self) {
        self.on_time().await;
        self.assign_leases().await;
        for target in std::mem::take(&mut self.destroyed) {
            if !self.retire_stack(&target).await {
                self.destroyed.push(target);
            }
        }
        self.archive_removed().await;
        for _ in 0..64 {
            let mut changed = false;
            for ri in 0..self.live.len() {
                let state = self.live[ri].record.state;
                if state == RolloutState::Paused {
                    changed |= self.go_on_once_ready(ri).await;
                }
                if self.live[ri].record.is_running() {
                    changed |= self.drive_phases(ri).await;
                }
                if matches!(
                    self.live[ri].record.state,
                    RolloutState::Paused
                        | RolloutState::Rolling
                        | RolloutState::Baking
                        | RolloutState::AwaitingApproval
                ) {
                    changed |= self.drive_released(ri);
                }
                if state == RolloutState::RollingBack {
                    changed |= self.drive_rollback(ri);
                }
                if self.live[ri].record.runtime.stragglers_open {
                    self.drive_stragglers(ri).await;
                }
                self.refresh_display(ri);
            }
            changed |= self.drive_maintenance().await;
            changed |= self.start_next_queued().await;
            changed |= self.repair_unasked().await;
            if !changed {
                break;
            }
        }
    }

    /// Marks the queued (detected) rollouts among `range` skipped: `newer`
    /// superseded them before they started.
    fn skip_queued(&mut self, range: std::ops::Range<usize>, newer: &str) {
        for ri in range {
            if self.live[ri].record.state == RolloutState::Detected {
                self.live[ri].record.runtime.superseded_by = Some(newer.to_owned());
                self.finish(
                    ri,
                    RolloutState::Skipped,
                    "controller",
                    &format!("superseded by {newer}"),
                );
            }
        }
    }

    /// Starts a queued rollout once none is active. The newest queued
    /// revision's `supersede` policy picks which: the oldest (`sequential`),
    /// or the newest with the rest skipped (`latest`).
    async fn start_next_queued(&mut self) -> bool {
        let queued: Vec<usize> = (0..self.live.len())
            .filter(|&i| self.live[i].record.state == RolloutState::Detected)
            .collect();
        let (Some(&oldest), Some(&newest)) = (queued.first(), queued.last()) else {
            return false;
        };
        // A repair was applying when they came, and now waits for something.
        let newest_id = self.live[newest].record.id.clone();
        self.yield_repairs(&newest_id);
        if self.live.iter().any(|l| l.record.is_active()) {
            return false;
        }
        let next = match self.live[newest].record.policy.supersede {
            SupersedePolicy::Sequential => oldest,
            SupersedePolicy::Latest | SupersedePolicy::Replace => {
                self.skip_queued(0..newest, &newest_id);
                newest
            }
        };
        let next_id = self.live[next].record.id.clone();
        if let Err(e) = self.freeze(next, None).await {
            tracing::error!(rollout = %next_id, error = %e, "a queued rollout could not start");
            self.live[next].record.runtime.refused = true;
            self.finish(
                next,
                RolloutState::Aborted,
                "controller",
                &format!("could not start: {e}"),
            );
        }
        true
    }

    /// Advances the current phase as far as it can go. Returns whether
    /// anything changed that warrants another pass.
    async fn drive_phases(&mut self, ri: usize) -> bool {
        let mut changed = false;
        loop {
            let p = self.live[ri].record.runtime.current_phase;
            let real = self.live[ri]
                .record
                .runtime
                .phases
                .iter()
                .filter(|x| !x.virtual_stage)
                .count();
            if p >= real {
                self.complete(ri).await;
                return true;
            }
            if let Some(gate) = &self.live[ri].record.runtime.phases[p].gate {
                if !gate.pending.is_empty() {
                    return changed;
                }
                let name = self.live[ri].record.runtime.phases[p].name.clone();
                self.live[ri].record.runtime.phases[p].state = PhaseState::Done;
                self.live[ri].record.runtime.current_phase += 1;
                self.live[ri].dirty = true;
                self.live[ri].phase_spans.remove(&p);
                let id = self.live[ri].record.id.clone();
                let trace = self.live[ri].record.runtime.trace_id.clone();
                self.audit(
                    "controller",
                    "rollout.phase.done",
                    &id,
                    format!("phase '{name}' done; pre-phase gate passed"),
                    serde_json::json!({"phase": name}),
                    trace,
                );
                // Targets that appeared since the freeze join a phase that
                // has not started yet.
                self.admit_late_targets(ri, None).await;
                changed = true;
                continue;
            }
            if !self.live[ri].record.is_running() {
                return changed;
            }
            // A standing failure-budget breach (failures charged once their
            // phase started, or left after an operator acted on another
            // host) stops the phase before anything else starts.
            if let Some((bp, failures, _)) = self.breach(ri) {
                self.on_breach(ri, bp, failures, None);
                return true;
            }
            // A target opens once everything its step needs is done.
            if self.open_rows(ri, p).await {
                changed = true;
            }
            if self.serve_waiting_executors(ri, p, true).await {
                changed = true;
            }
            if self.refresh_previews(ri, p) {
                changed = true;
            }
            let hosts = self.live[ri].phase_hosts(p);
            let cap = self.live[ri].record.runtime.phases[p]
                .parallel
                .resolve(hosts.len());
            let mut inflight = hosts.iter().filter(|&&i| self.takes_slot(ri, i)).count();
            let busy = self.busy_elsewhere(ri);
            let mut usage = self.usage(ri);
            // What unblocks the most goes first; a target the limits keep
            // back leaves its slot to the next.
            for hi in self.start_order(ri, &hosts, &usage) {
                self.probe_baseline(ri, hi, &busy);
                // A target with nothing to change starts past the cap and
                // the limits.
                let slot = !self.unchanged(ri, hi);
                if !self.clear_to_start(ri, hi, slot, &usage) || (slot && inflight >= cap) {
                    continue;
                }
                let startable = self.live[ri].hosts[hi].state == HostPhase::Planned
                    && self.row_eligible(ri, hi)
                    && !self.row_session(ri, hi).is_some_and(|s| busy.contains(&s))
                    && self.approved(ri, hi);
                if !startable {
                    continue;
                }
                if slot {
                    take_places(&mut usage, &self.live[ri].hosts[hi].runtime.runs);
                }
                self.start_baseline(ri, hi);
                inflight += usize::from(slot);
                changed = true;
            }
            // The phase is done when its hosts, and hosts of earlier phases an
            // operator retried, have finished (or missed it).
            let upto: Vec<usize> = (0..self.live[ri].hosts.len())
                .filter(|&i| {
                    self.live[ri].hosts[i]
                        .runtime
                        .phase_index
                        .is_some_and(|q| q <= p)
                })
                .collect();
            let done = upto.iter().all(|&i| self.stage_done(ri, i));
            if !done {
                // Nothing moves until an operator acts on a failed target.
                if let Some((reason, host)) = self.stalled(ri, &upto) {
                    if self.leave_unserved(ri, &upto) {
                        changed = true;
                        continue;
                    }
                    self.pause(ri, "blocked", reason, host);
                    let until_ready = upto.iter().any(|&hi| self.held_by_cluster(ri, hi));
                    if let Some(pause) = &mut self.live[ri].record.runtime.pause {
                        pause.until_ready = until_ready;
                    }
                    return true;
                }
                return changed;
            }
            if self.unapproved(ri, p, &hosts) {
                return changed;
            }
            // What the phase changed is watched for its own `bake` after its
            // last apply before the next phase starts.
            if phase_window(&self.live[ri], p).is_some_and(|until| self.now() < until) {
                return changed;
            }
            for &hi in &upto {
                if matches!(
                    self.live[ri].hosts[hi].state,
                    HostPhase::PlanPending | HostPhase::Planned
                ) {
                    // What it waited for says why it missed the phase.
                    let held = self.live[ri].hosts[hi].runtime.waiting.take();
                    match held.filter(|_| !self.offline_for_phase(ri, hi)) {
                        Some(w) => {
                            self.live[ri].hosts[hi].runtime.error = Some(w.reason.clone());
                            self.set_host_state(ri, hi, HostPhase::Missed, &w.reason);
                        }
                        None if self.row_paused(ri, hi) => self.set_host_state(
                            ri,
                            hi,
                            HostPhase::Missed,
                            "suspended during its phase",
                        ),
                        None => {
                            let why = self
                                .without_runner(ri, hi)
                                .unwrap_or("offline or excluded during its phase".to_owned());
                            self.set_host_state(ri, hi, HostPhase::Missed, &why);
                        }
                    }
                }
            }
            self.start_gate(ri, p);
            changed = true;
        }
    }

    /// Whether phase `p` requires approval and none of its hosts has gone
    /// past it (started, finished or been skipped): all are still to plan or
    /// waiting to start. Such a phase never completes by its hosts missing
    /// it, or the phases after it would start without anything in it having
    /// been approved and applied; it waits for its hosts to come back, or
    /// for an operator to skip them or abort.
    fn unapproved(&self, ri: usize, p: usize, hosts: &[usize]) -> bool {
        self.live[ri].record.runtime.phases[p].approval == ApprovalPolicy::Required
            && !hosts.is_empty()
            && hosts.iter().all(|&i| {
                matches!(
                    self.live[ri].hosts[i].state,
                    HostPhase::PlanPending | HostPhase::Planned
                )
            })
    }

    /// The cluster that keeps phase `p` from going on, while nothing in it runs.
    fn waits_for(&self, ri: usize, p: usize, unready: &Unready) -> Option<String> {
        let Unready { unready, away } = unready;
        let live = &self.live[ri];
        let rows = live.phase_hosts(p);
        let mut rows = rows.iter().map(|&hi| &live.hosts[hi]);
        if rows.clone().any(|h| h.state.in_flight()) {
            return None;
        }
        if let Some((cluster, why)) = unready.iter().next() {
            return Some(not_ready_yet(cluster, why));
        }
        let led = |h: &RolloutHostRecord| self.executors.contains_key(&h.host);
        let waits = |h: &RolloutHostRecord| {
            h.runtime.kind == TargetKind::Workload && h.state == HostPhase::PlanPending
        };
        let gone = |h: &RolloutHostRecord| away.contains_key(&h.host);
        let row = rows.find(|h| waits(h) && (!led(h) || gone(h)))?;
        let why = away
            .get(&row.host)
            .map_or(self.unserved(ri, &row.host), String::as_str);
        Some(not_ready_yet(&row.host, why))
    }

    /// Opens the rows of phase `p` whose current step's needs are now done:
    /// each is planned for real (a cluster gets an executor first; a plan
    /// made as a preview is made again by [`Controller::refresh_previews`])
    /// and starts when a slot and the limits of what it runs allow. The
    /// others record what they wait for. Returns whether anything changed.
    async fn open_rows(&mut self, ri: usize, p: usize) -> bool {
        let mut changed = false;
        let mut opened: Vec<usize> = Vec::new();
        let joined = self.joinable(ri);
        let unready = self.await_clusters(ri, p).await;
        let waits_for = self.waits_for(ri, p, &unready);
        let live = &mut self.live[ri];
        if live.record.runtime.waits_for != waits_for {
            live.record.runtime.waits_for = waits_for;
            live.dirty = true;
        }
        // A row that will miss the phase holds what waits for it in turn:
        // repeat until nothing moves.
        loop {
            let rows: Vec<usize> = self.live[ri]
                .phase_hosts(p)
                .into_iter()
                .filter(|&hi| {
                    let h = &self.live[ri].hosts[hi];
                    matches!(h.state, HostPhase::PlanPending | HostPhase::Planned)
                        && h.runtime.has_needs()
                        && !h.runtime.opened
                })
                .collect();
            let mut moved = false;
            for hi in rows {
                let gate = match self.gate(ri, hi).await {
                    Gate::Open => self.ready(ri, hi, &unready.unready),
                    other => {
                        // Its cluster's time starts once nothing else is in
                        // the way.
                        self.live[ri].hosts[hi].runtime.unready_since = None;
                        other
                    }
                };
                let waiting = match gate {
                    Gate::Open => {
                        self.live[ri].hosts[hi].runtime.unready_since = None;
                        self.live[ri].hosts[hi].runtime.opened = true;
                        self.live[ri].hosts[hi].runtime.waiting = None;
                        self.touch_host(ri, hi);
                        opened.push(hi);
                        moved = true;
                        continue;
                    }
                    Gate::Refused(why) => {
                        self.live[ri].hosts[hi].runtime.error = Some(why.clone());
                        self.live[ri].hosts[hi].runtime.waiting = None;
                        self.fail_host(ri, hi, &why);
                        moved = true;
                        continue;
                    }
                    Gate::Wait(reason) => Waiting {
                        kind: WaitKind::Needs,
                        reason,
                    },
                    Gate::Hold(reason) => Waiting {
                        kind: WaitKind::Hold,
                        reason,
                    },
                    Gate::Blocked(reason) => Waiting {
                        kind: WaitKind::Blocked,
                        reason,
                    },
                };
                let was = self.live[ri].hosts[hi]
                    .runtime
                    .waiting
                    .as_ref()
                    .map(|w| w.kind);
                moved |= was != Some(waiting.kind);
                self.set_waiting(ri, hi, Some(waiting));
            }
            changed |= moved;
            if !moved {
                break;
            }
        }
        if self.joinable(ri) < joined {
            // What is missing may have connected before anyone knew.
            self.admit_late_targets(ri, None).await;
        }
        if opened.is_empty() {
            return changed;
        }
        let depth = opened
            .iter()
            .map(|&hi| self.live[ri].hosts[hi].runtime.stage)
            .max()
            .unwrap_or(0);
        if depth > self.live[ri].record.runtime.phases[p].open_stage {
            self.live[ri].record.runtime.phases[p].open_stage = depth;
            self.live[ri].dirty = true;
            let (id, name, stages, trace) = {
                let live = &self.live[ri];
                let phase = &live.record.runtime.phases[p];
                (
                    live.record.id.clone(),
                    phase.name.clone(),
                    phase.stages,
                    live.record.runtime.trace_id.clone(),
                )
            };
            self.audit(
                "controller",
                "rollout.phase.stage",
                &id,
                format!("phase '{name}': stage {} of {stages} open", depth + 1),
                serde_json::json!({"phase": name, "stage": depth, "stages": stages}),
                trace,
            );
        }
        let clusters: Vec<usize> = opened
            .iter()
            .copied()
            .filter(|&hi| self.live[ri].hosts[hi].runtime.kind.is_executed())
            .collect();
        if !clusters.is_empty() {
            self.assign_executors(ri, &clusters, true).await;
        }
        for hi in opened {
            if self.live[ri].hosts[hi].state == HostPhase::PlanPending {
                self.request_plan(ri, hi);
            }
        }
        true
    }

    /// Why each cluster that phase `p` has work for cannot take it now, if it
    /// cannot: by the cluster's word, or that of the one it is a part of.
    /// Placements that need nothing else wait for it from here on.
    async fn await_clusters(&mut self, ri: usize, p: usize) -> Unready {
        if self.live[ri].record.runtime.action.is_some() {
            return Unready::default();
        }
        let live = &self.live[ri];
        let waiting = |h: &RolloutHostRecord| {
            h.runtime.kind == TargetKind::Workload
                && !h.runtime.removal
                && !h.runtime.opened
                && matches!(h.state, HostPhase::PlanPending | HostPhase::Planned)
        };
        let rows = live.phase_hosts(p);
        let rows: Vec<usize> = rows
            .into_iter()
            .filter(|&i| waiting(&live.hosts[i]))
            .collect();
        if rows.is_empty() {
            return Unready::default();
        }
        let mut found = self.unready(ri, &rows).await;
        let now = self.now();
        for hi in rows {
            let unserved = self.unserved(ri, &self.live[ri].hosts[hi].host);
            let h = &mut self.live[ri].hosts[hi];
            if h.runtime.unready_since.is_some() && !self.executors.contains_key(&h.host) {
                let away = found.away.get(&h.host).cloned();
                let unled = found.unready.entry(h.host.clone());
                unled.or_insert_with(|| away.unwrap_or_else(|| unserved.to_owned()));
            }
            if found.unready.contains_key(&h.host) && !h.runtime.has_needs() {
                h.runtime.unready_since = Some(now);
                self.touch_host(ri, hi);
            }
        }
        found
    }

    /// Why `cluster`, which nobody serves, cannot take work.
    fn unserved(&self, ri: usize, cluster: &str) -> &'static str {
        let declared = self.live[ri].revision.fleet.fleet.clusters.get(cluster);
        match declared.map(|t| Driver::from(t.kind)) {
            Some(Driver::Outside(_)) => NO_PLUGIN,
            _ => NO_AGENT,
        }
    }

    /// Why each cluster of `rows` cannot take work now, if it cannot.
    async fn unready(&self, ri: usize, rows: &[usize]) -> Unready {
        let live = &self.live[ri];
        let clusters: BTreeSet<&String> = rows.iter().map(|&i| &live.hosts[i].host).collect();
        let clusters: Vec<(String, String)> = clusters
            .into_iter()
            .map(|c| (c.clone(), self.family(c, &live.revision.fleet)))
            .collect();
        let fleet = live.revision.fleet.clone();
        // A machine that the rollout itself took out of scheduling takes no
        // work, whether or not the cluster has said so yet.
        let out: BTreeSet<String> = live
            .hosts
            .iter()
            .flat_map(|h| &h.runtime.nodes)
            .filter(|n| n.is_out())
            .flat_map(|n| std::iter::once(&n.node).chain(&n.aliases))
            .map(|name| name.to_ascii_lowercase())
            .collect();
        type Said = (crate::store::HostRecord, Option<crate::store::HostRecord>);
        let found = self.store.read(move |db| {
            let said = |id: &str| -> buckle_core::Result<Option<Said>> {
                let Some(target) = db.hosts().target(id)? else {
                    return Ok(None);
                };
                let steward = target.steward.as_deref();
                let steward = crate::workload::server_of(db, &target, steward, &fleet)?;
                Ok(Some((target, steward)))
            };
            let mut found = Vec::new();
            for (cluster, whole) in clusters {
                found.push((cluster.clone(), said(&cluster)?, said(&whole)?));
            }
            Ok(found)
        });
        let found: Vec<(String, Option<Said>, Option<Said>)> = found.await.unwrap_or_default();
        let mut unready = BTreeMap::new();
        let mut away = BTreeMap::new();
        for (cluster, own, whole) in found {
            let gone = |said: &Option<Said>| {
                let (target, steward) = said.as_ref()?;
                let steward = steward
                    .as_ref()
                    .filter(|s| !self.connected(&s.id) || s.status != HostStatus::Active)?;
                Some((target.clone(), steward.clone()))
            };
            let (own_away, whole_away) = (gone(&own), gone(&whole));
            let said = own_away.as_ref().or(whole_away.as_ref());
            if let Some((target, steward)) = said {
                away.insert(cluster.clone(), away_since(target, steward));
            }
            let (own_away, whole_away) = (own_away.map(|a| a.1), whole_away.map(|a| a.1));
            let says = |said: Option<Said>, away: Option<&crate::store::HostRecord>| {
                let (target, _) = said?;
                let led = self.executors.contains_key(&target.id);
                not_ready(&target, led, away, &out)
            };
            let why = says(own, own_away.as_ref()).or_else(|| says(whole, whole_away.as_ref()));
            unready.extend(why.map(|why| (cluster, why)));
        }
        Unready { unready, away }
    }

    /// Whether row `hi` stands still because its cluster had its time to get
    /// ready.
    fn held_by_cluster(&self, ri: usize, hi: usize) -> bool {
        let h = &self.live[ri].hosts[hi];
        let blocked = h.runtime.waiting.as_ref();
        h.runtime.unready_since.is_some()
            && blocked.is_some_and(|w| w.kind == WaitKind::Blocked)
            && matches!(h.state, HostPhase::PlanPending | HostPhase::Planned)
    }

    /// Lets the rows among `upto` whose cluster nobody serves miss their phase
    /// where they [hold](Self::holds) the rollout no longer: what else it has
    /// was applied after their time was up. Returns whether any did.
    fn leave_unserved(&mut self, ri: usize, upto: &[usize]) -> bool {
        let mut left = false;
        for &hi in upto {
            let host = &self.live[ri].hosts[hi].host;
            if !self.held_by_cluster(ri, hi)
                || self.executors.contains_key(host)
                || self.holds(ri, hi)
            {
                continue;
            }
            let runtime = &mut self.live[ri].hosts[hi].runtime;
            runtime.unready_since = None;
            let why = runtime.waiting.take().map(|w| w.reason).unwrap_or_default();
            runtime.error = Some(why.clone());
            self.set_host_state(ri, hi, HostPhase::Missed, &why);
            left = true;
        }
        left
    }

    /// Goes on with rollout `ri`, which stopped on a cluster that was not
    /// ready, once that one is: nobody has anything to decide then.
    async fn go_on_once_ready(&mut self, ri: usize) -> bool {
        let rows = 0..self.live[ri].hosts.len();
        let rows: Vec<usize> = rows.filter(|&hi| self.held_by_cluster(ri, hi)).collect();
        let pause = self.live[ri].record.runtime.pause.as_ref();
        let stopped = pause.is_some_and(|p| p.until_ready) && self.pause_cleared(ri);
        if rows.is_empty() || !stopped {
            return false;
        }
        let found = self.unready(ri, &rows).await;
        let host = |hi: usize| &self.live[ri].hosts[hi].host;
        let ready: Vec<usize> = rows
            .into_iter()
            .filter(|&hi| self.executors.contains_key(host(hi)))
            .filter(|&hi| !found.unready.contains_key(host(hi)))
            .filter(|&hi| !found.away.contains_key(host(hi)))
            .collect();
        let Some(&first) = ready.first() else {
            return false;
        };
        let why = format!("{} is ready again", host(first));
        for hi in ready {
            self.live[ri].hosts[hi].runtime.unready_since = None;
            self.touch_host(ri, hi);
        }
        self.live[ri].record.runtime.pause = None;
        self.set_rollout_state(ri, RolloutState::Rolling, "controller", &why);
        // Nothing joins while the rollout is paused.
        self.admit_late_targets(ri, None).await;
        true
    }

    /// Whether the cluster of row `hi`, which needs nothing else any more, can
    /// take its work. It gets as long as a host that is away does; after that
    /// the rollout stops on it, as what comes after goes by what ran here.
    fn ready(&mut self, ri: usize, hi: usize, unready: &BTreeMap<String, String>) -> Gate {
        let now = self.now();
        let h = &mut self.live[ri].hosts[hi];
        if h.runtime.removal || h.runtime.kind != TargetKind::Workload {
            return Gate::Open;
        }
        let Some(why) = unready.get(&h.host) else {
            h.runtime.unready_since = None;
            return Gate::Open;
        };
        let why = not_ready_yet(&h.host, why);
        let since = *h.runtime.unready_since.get_or_insert(now);
        let patience = chrono::Duration::from_std(self.options.disconnect_timeout);
        match now - since > patience.unwrap_or_default() {
            true => Gate::Blocked(why),
            false => Gate::Wait(why),
        }
    }

    /// Decides whether what row `hi`'s current step needs lets it start.
    /// Each need is met once every target it resolved to is done: healthy
    /// (or skipped by an operator) in this rollout, past the step that
    /// applies the needed module, or, for a target of a later phase or
    /// outside the rollout, running already. A host that is unavailable
    /// (offline, missed, or failed within what its modules tolerate) does
    /// not keep a need open while another target of the same need is done:
    /// redundancy is assumed. A removal waits for the placements that
    /// needed its workload to finish.
    async fn gate(&self, ri: usize, hi: usize) -> Gate {
        let (cluster, workload, removal, after, step) = {
            let h = &self.live[ri].hosts[hi];
            (
                h.host.clone(),
                h.workload.clone(),
                h.runtime.removal,
                h.runtime.after.clone(),
                h.runtime.current_step(),
            )
        };
        if removal && self.live[ri].hosts[hi].runtime.kind == TargetKind::Stack {
            return self.destroy_gate(ri, hi);
        }
        if removal {
            let pending: Vec<String> = after
                .iter()
                .filter(|a| {
                    self.live[ri]
                        .find_row(&cluster, a)
                        .is_some_and(|i| !self.live[ri].hosts[i].state.finished())
                })
                .cloned()
                .collect();
            return if pending.is_empty() {
                Gate::Open
            } else {
                Gate::Wait(format!(
                    "{workload} is removed once {} finished",
                    pending.join(", ")
                ))
            };
        }
        // A step laid out before needs were kept per target (a rollout under
        // way when the server was upgraded) says only how deep it sits: it
        // waits for everything shallower in its phase, as it did then.
        if step.needs.is_empty() && step.stage > 0 {
            let live = &self.live[ri];
            let phase = live.hosts[hi].runtime.phase_index;
            let pending: Vec<String> = (0..live.hosts.len())
                .filter(|&i| {
                    i != hi
                        && live.hosts[i].runtime.phase_index == phase
                        && live.hosts[i].runtime.stage < step.stage
                        && !self.stage_done(ri, i)
                })
                .map(|i| self.row_key(ri, i))
                .collect();
            return if pending.is_empty() {
                Gate::Open
            } else {
                Gate::Wait(format!("waiting for {}", some_of(&pending)))
            };
        }
        let refuse = self.live[ri].record.policy.dependencies.across_phases
            == buckle_core::model::AcrossPhases::Refuse;
        let severity = |g: &Gate| match g {
            Gate::Open => 0,
            Gate::Wait(_) => 1,
            Gate::Hold(_) => 2,
            Gate::Blocked(_) => 3,
            Gate::Refused(_) => 4,
        };
        let mut verdict = Gate::Open;
        for wait in &step.needs {
            let mut met = 0usize;
            let (mut pending, mut away, mut outside, mut failed) =
                (Vec::new(), Vec::new(), Vec::new(), Vec::new());
            for pred in &wait.on {
                match self.pred_state(ri, hi, pred).await {
                    PredState::Met => met += 1,
                    PredState::Pending => pending.push(pred.key.clone()),
                    PredState::Away => away.push(pred.key.clone()),
                    PredState::Outside => outside.push(pred.key.clone()),
                    PredState::Failed => failed.push(pred.key.clone()),
                }
            }
            let label = wait.label();
            let hosts_only = away.iter().chain(&outside).all(|k| {
                !k.contains('/')
                    && !self.clusters.contains_key(k)
                    && buckle_core::stacks::of_target(k).is_none()
            });
            let edge = if !failed.is_empty() {
                Gate::Blocked(format!("{label}: {} failed", some_of(&failed)))
            } else if !pending.is_empty() {
                Gate::Wait(format!("{label}: waiting for {}", some_of(&pending)))
            } else if (away.is_empty() && outside.is_empty()) || (met > 0 && hosts_only) {
                Gate::Open
            } else if away.is_empty() {
                let why = format!(
                    "{label}: {} is in a later phase or outside the rollout, and not running yet",
                    some_of(&outside)
                );
                if refuse {
                    Gate::Refused(why)
                } else {
                    Gate::Hold(why)
                }
            } else {
                away.extend(outside);
                Gate::Hold(format!(
                    "{label}: {} did not make it in this phase",
                    some_of(&away)
                ))
            };
            if severity(&edge) > severity(&verdict) {
                verdict = edge;
            }
        }
        verdict
    }

    /// How the target `pred` names stands for row `hi`, which waits for it.
    async fn pred_state(&self, ri: usize, hi: usize, pred: &stages::Pred) -> PredState {
        let (target, workload) = buckle_api::split_placement_key(&pred.key);
        let live = &self.live[ri];
        if let Some(pi) = live.find_row(target, workload.unwrap_or("")) {
            let r = &live.hosts[pi];
            // In play: its phase has come (or it converges in the
            // stragglers stage, as everything does for a row there).
            let in_play = self.is_virtual(ri, hi)
                || self.is_virtual(ri, pi)
                || match (r.runtime.phase_index, live.hosts[hi].runtime.phase_index) {
                    (Some(theirs), Some(ours)) => theirs <= ours,
                    _ => true,
                };
            if in_play {
                if r.runtime.past(pred.step) {
                    return PredState::Met;
                }
                return match r.state {
                    HostPhase::Healthy | HostPhase::Skipped => PredState::Met,
                    HostPhase::Failed if self.failure_tolerated(ri, pi) => PredState::Away,
                    HostPhase::Failed | HostPhase::RollingBack | HostPhase::RolledBack => {
                        PredState::Failed
                    }
                    HostPhase::Missed => PredState::Away,
                    HostPhase::PlanPending | HostPhase::Planned
                        if self.offline_for_phase(ri, pi) || self.held(ri, pi) =>
                    {
                        PredState::Away
                    }
                    _ => PredState::Pending,
                };
            }
        }
        // A later phase's, or not in the rollout: it counts when it runs.
        let running = match workload {
            Some(w) => self.running_on(target, w).await,
            None if buckle_core::stacks::of_target(target).is_some() => {
                self.stacks.get(target).is_some_and(|s| s.applied.is_some())
            }
            None => {
                self.clusters.contains_key(target)
                    || self.connected(target)
                    || self.online.contains(target)
            }
        };
        if running {
            PredState::Met
        } else {
            PredState::Outside
        }
    }

    /// The `parallel` and `max_failures` of the module or workload `key`
    /// (`module:NAME`, `workload:NAME`) names.
    fn unit_limits(
        &self,
        ri: usize,
        key: &str,
    ) -> (
        Option<buckle_core::model::Parallelism>,
        Option<buckle_core::model::FailureBudget>,
    ) {
        limits::of(&self.live[ri].revision, key)
    }

    /// Failures the module or workload `key` tolerates among the `total`
    /// targets that run it.
    fn unit_budget(&self, ri: usize, key: &str, total: usize) -> usize {
        limits::budget(&self.live[ri].revision, key, total)
    }

    /// The modules or workloads row `hi`'s failure is charged to.
    fn attributed(&self, ri: usize, hi: usize) -> Vec<String> {
        limits::attributed(&self.live[ri].hosts[hi])
    }

    /// What every module and workload of rollout `ri` has in flight and
    /// failed, across its phases.
    fn usage(&self, ri: usize) -> HashMap<String, Usage> {
        limits::usage(&self.live[ri].hosts)
    }

    /// Whether row `hi`'s failure is within what the modules or workloads it
    /// is charged to tolerate: then it is out of the way like an offline
    /// target, instead of blocking what needs it.
    fn failure_tolerated(&self, ri: usize, hi: usize) -> bool {
        let usage = self.usage(ri);
        self.attributed(ri, hi).iter().all(|key| {
            usage
                .get(key)
                .is_none_or(|u| u.failures.len() <= self.unit_budget(ri, key, u.total))
        })
    }

    /// The row of the placement that runs this server, in a rollout of a
    /// revision (an action restarts nothing by being sent).
    fn own_row(&self, ri: usize) -> Option<usize> {
        let own = self.options.own.as_ref()?;
        let live = &self.live[ri];
        if live.record.runtime.action.is_some() {
            return None;
        }
        let hi = live.find_row(&own.target, &own.workload)?;
        (live.hosts[hi].runtime.kind == TargetKind::Workload).then_some(hi)
    }

    /// Row `hi` and every row that waits for it, however indirectly.
    fn behind(&self, ri: usize, hi: usize) -> HashSet<String> {
        let live = &self.live[ri];
        let mut after: HashSet<String> = HashSet::from([self.row_key(ri, hi)]);
        loop {
            let more: Vec<String> = (0..live.hosts.len())
                .filter(|&i| {
                    live.hosts[i]
                        .runtime
                        .current_step()
                        .needs
                        .iter()
                        .any(|w| w.on.iter().any(|p| after.contains(&p.key)))
                })
                .map(|i| self.row_key(ri, i))
                .filter(|k| !after.contains(k))
                .collect();
            if more.is_empty() {
                return after;
            }
            after.extend(more);
        }
    }

    /// What keeps row `hi` back on account of the placement that runs this
    /// server. Applying that placement replaces the server, so it goes last
    /// and alone: it waits until every other target of the phases has
    /// finished (or missed its phase), and nothing else starts while it is
    /// under way.
    fn own_wait(&self, ri: usize, hi: usize) -> Option<Waiting> {
        // In the stragglers stage nothing is left to wait for.
        let own = self.own_row(ri).filter(|&own| !self.is_virtual(ri, own))?;
        let live = &self.live[ri];
        let reason = if own == hi {
            // What needs this placement goes after it, as its `needs` say.
            let after = self.behind(ri, own);
            let pending: Vec<String> = (0..live.hosts.len())
                .filter(|&i| !self.is_virtual(ri, i) && !self.stage_done(ri, i))
                .map(|i| self.row_key(ri, i))
                .filter(|k| !after.contains(k))
                .collect();
            if pending.is_empty() {
                return None;
            }
            format!(
                "runs this server, so it goes last: waiting for {}",
                some_of(&pending)
            )
        } else if live.hosts[own].state.in_flight() {
            format!(
                "waiting for {}, which runs this server",
                self.row_key(ri, own)
            )
        } else {
            return None;
        };
        Some(Waiting {
            kind: WaitKind::Needs,
            reason,
        })
    }

    /// Settles the placement that runs this server when the server starts
    /// with it under way, sent by an earlier run of the server: applying it
    /// is what replaced that run.
    ///
    /// * Still **applying**: the steward follows the deployment and its
    ///   result is durable, so it is waited for as for any placement, and
    ///   never sent again (a server that came back on the previous version
    ///   would otherwise upgrade itself in a loop).
    /// * **Baking** (the result arrived before the restart): the server
    ///   asks the steward to plan the placement again. Nothing to change
    ///   means the cluster runs what the revision has, and the bake goes
    ///   on; anything else means an earlier version is back, and the row
    ///   fails.
    /// * The store was **restored** to the snapshot from before the upgrade
    ///   (this is the previous version, back): the row fails at once, as
    ///   the result may have gone with the newer store.
    fn settle_own(&mut self) {
        for ri in 0..self.live.len() {
            let Some(hi) = self.own_row(ri) else { continue };
            let (state, sent_by) = {
                let h = &self.live[ri].hosts[hi];
                (h.state, h.runtime.server_boot.clone())
            };
            if !matches!(state, HostPhase::Applying | HostPhase::Baking)
                || sent_by.is_none_or(|b| b == self.boot)
            {
                continue;
            }
            let key = self.row_key(ri, hi);
            let version = self.options.version.clone();
            if let Some(restored) = self.restored.clone() {
                let why = format!(
                    "the server is back on {version}: it found its store at a newer schema ({}, it knows {}) and put back the snapshot from before the upgrade",
                    restored.from, restored.to
                );
                self.live[ri].hosts[hi].runtime.error = Some(why.clone());
                self.fail_host(ri, hi, &why);
                continue;
            }
            let (message, confirming) = match state {
                HostPhase::Baking => (
                    format!(
                        "{key}: the server restarted (now {version}) while its own placement baked; asking the cluster's steward whether it runs what the revision has"
                    ),
                    true,
                ),
                _ => (
                    format!(
                        "{key}: the server restarted (now {version}) during its own apply; waiting for the result"
                    ),
                    false,
                ),
            };
            self.live[ri].hosts[hi].runtime.confirming = confirming;
            self.touch_host(ri, hi);
            let (host, workload) = {
                let h = &self.live[ri].hosts[hi];
                (h.host.clone(), h.workload.clone())
            };
            self.command_audit(
                "controller",
                "rollout.server.restarted",
                ri,
                message,
                serde_json::json!({"host": host, "workload": workload, "version": version, "confirming": confirming}),
            );
        }
    }

    /// Asks the steward of the placement that runs this server to plan it
    /// again: its plan says whether the cluster runs what the revision has.
    fn ask_confirmation(&mut self, ri: usize, hi: usize) {
        let Some(session) = self.row_session(ri, hi) else {
            return;
        };
        let revision = self.live[ri].hosts[hi].runtime.revision.clone();
        self.outbox.push(Out::AssignAndPlan {
            session,
            target: self.row_target(ri, hi),
            workload: self.live[ri].hosts[hi].workload.clone(),
            stable: self.stable.as_deref() == Some(revision.as_str()),
            revision,
            units: self.row_units(ri, hi),
        });
    }

    /// The steward planned the placement that runs this server after the
    /// server restarted during its bake (see [`Controller::settle_own`]).
    fn on_confirmation(&mut self, ri: usize, hi: usize, plan: &PlanResult) {
        let key = self.row_key(ri, hi);
        let revision = short(&plan.revision).to_owned();
        let version = self.options.version.clone();
        self.live[ri].hosts[hi].runtime.confirming = false;
        self.touch_host(ri, hi);
        let pending = plan.changes + plan.removals;
        let why = if !plan.error.is_empty() {
            format!(
                "the server restarted during its own upgrade (now {version}), and whether the cluster runs revision {revision} could not be confirmed: planning failed: {}",
                plan.error
            )
        } else if pending > 0 {
            format!(
                "the server restarted during its own upgrade (now {version}) and the cluster no longer runs it as revision {revision} has it ({pending} to change): an earlier version is back"
            )
        } else {
            self.live[ri].hosts[hi].runtime.server_boot = Some(self.boot.clone());
            let (host, workload) = {
                let h = &self.live[ri].hosts[hi];
                (h.host.clone(), h.workload.clone())
            };
            self.command_audit(
                "controller",
                "rollout.server.confirmed",
                ri,
                format!(
                    "{key}: the server restarted into {version} and the cluster runs it as revision {revision} has it"
                ),
                serde_json::json!({"host": host, "workload": workload, "version": version}),
            );
            return;
        };
        self.live[ri].hosts[hi].runtime.error = Some(why.clone());
        self.fail_host(ri, hi, &why);
    }

    /// What of the modules or workloads row `hi` runs keeps it from
    /// starting: one failed elsewhere beyond its `max_failures`, or its
    /// `parallel` is in use (a failed target keeps its place).
    fn limited(&self, ri: usize, hi: usize, usage: &HashMap<String, Usage>) -> Option<Waiting> {
        let runs = &self.live[ri].hosts[hi].runtime.runs;
        let name = |key: &str| key.replacen(':', " ", 1);
        // A row an operator released (retry, continue) goes ahead whatever
        // failed elsewhere: that is the decision they made.
        let released = self.live[ri].hosts[hi].runtime.released;
        for key in runs {
            let Some(u) = usage.get(key) else { continue };
            let budget = self.unit_budget(ri, key, u.total);
            if !released && u.failures.len() > budget {
                return Some(Waiting {
                    kind: WaitKind::Blocked,
                    reason: format!(
                        "{} failed on {} (max_failures {budget}): retry or skip there first",
                        name(key),
                        u.failures.join(", ")
                    ),
                });
            }
        }
        for key in runs {
            let Some(u) = usage.get(key) else { continue };
            let Some(cap) = self.unit_limits(ri, key).0.map(|p| p.resolve(u.total)) else {
                continue;
            };
            if u.in_flight + u.failed_holders.len() < cap {
                continue;
            }
            return Some(if u.in_flight == 0 {
                Waiting {
                    kind: WaitKind::Blocked,
                    reason: format!(
                        "{} runs {cap} at a time, and {} failed: a failed target keeps its place",
                        name(key),
                        u.failed_holders.join(", ")
                    ),
                }
            } else {
                Waiting {
                    kind: WaitKind::Limit,
                    reason: format!("{} runs {cap} at a time", name(key)),
                }
            });
        }
        None
    }

    /// Whether row `hi`, still to start, is open and no limit keeps it,
    /// recording what does.
    fn clear_to_start(
        &mut self,
        ri: usize,
        hi: usize,
        slot: bool,
        usage: &HashMap<String, Usage>,
    ) -> bool {
        let h = &self.live[ri].hosts[hi];
        if !matches!(h.state, HostPhase::PlanPending | HostPhase::Planned) {
            return false;
        }
        if !self.stage_open(ri, hi) {
            return false;
        }
        if let Some(own) = self.own_wait(ri, hi) {
            self.set_waiting(ri, hi, Some(own));
            return false;
        }
        let limit = self
            .runner_wait(ri, hi)
            .or_else(|| slot.then(|| self.limited(ri, hi, usage)).flatten());
        let clear = limit.is_none();
        self.set_waiting(ri, hi, limit);
        clear
    }

    /// `rows` in the order they start: what the longest chain of needs
    /// waits behind first, then what queues the most targets behind a
    /// `parallel` limit, then as listed.
    fn start_order(&self, ri: usize, rows: &[usize], usage: &HashMap<String, Usage>) -> Vec<usize> {
        let queue = |hi: usize| {
            self.live[ri].hosts[hi]
                .runtime
                .runs
                .iter()
                .filter(|key| self.unit_limits(ri, key).0.is_some())
                .filter_map(|key| usage.get(key).map(|u| u.queued))
                .max()
                .unwrap_or(0)
        };
        let mut order: Vec<(std::cmp::Reverse<(u32, usize)>, usize)> = rows
            .iter()
            .map(|&hi| {
                let rank = self.live[ri].hosts[hi].runtime.current_step().rank;
                (std::cmp::Reverse((rank, queue(hi))), hi)
            })
            .collect();
        order.sort_by_key(|a| a.0);
        order.into_iter().map(|(_, hi)| hi).collect()
    }

    /// Whether the rows `upto` (the current phase's and earlier ones')
    /// cannot move without an operator: nothing is in flight, and every
    /// target still to start waits for a failed one, or for one that does.
    /// Returns why, and a target that waits.
    fn stalled(&self, ri: usize, upto: &[usize]) -> Option<(String, Option<String>)> {
        let mut blocked: Vec<(String, &str)> = Vec::new();
        for &hi in upto {
            if self.stage_done(ri, hi) {
                continue;
            }
            let h = &self.live[ri].hosts[hi];
            // The server's own placement waits for the others: it moves
            // when they do.
            if matches!(h.state, HostPhase::PlanPending | HostPhase::Planned)
                && self.own_row(ri) == Some(hi)
                && self.own_wait(ri, hi).is_some()
            {
                continue;
            }
            match &h.runtime.waiting {
                Some(w)
                    if w.kind == WaitKind::Blocked
                        && matches!(h.state, HostPhase::PlanPending | HostPhase::Planned) =>
                {
                    blocked.push((view::row_key(h), w.reason.as_str()))
                }
                // It waits for a row that is one of these, so for as long as
                // they do. A cluster's time to get ready runs out by itself.
                Some(w)
                    if w.kind == WaitKind::Needs
                        && h.runtime.unready_since.is_none()
                        && matches!(h.state, HostPhase::PlanPending | HostPhase::Planned) => {}
                _ => return None,
            }
        }
        let (first, why) = blocked.first()?;
        let reason = match blocked.len() {
            1 => format!("{first} cannot start: {why}"),
            n => format!("{n} targets cannot start; {first}: {why}"),
        };
        Some((reason, Some(first.clone())))
    }

    /// Starts hosts an operator retried or continued, in whichever phase
    /// (the current phase's are also started by [`Controller::drive_phases`]),
    /// including while the rollout is paused by a failure.
    fn drive_released(&mut self, ri: usize) -> bool {
        let mut changed = false;
        let busy = self.busy_elsewhere(ri);
        for hi in 0..self.live[ri].hosts.len() {
            let h = &self.live[ri].hosts[hi];
            if !h.runtime.released
                || self.row_session(ri, hi).is_some_and(|s| busy.contains(&s))
                || h.state != HostPhase::Planned
                || self.is_virtual(ri, hi)
                || self.later_phase(ri, hi)
                || !self.stage_open(ri, hi)
                || !self.may_apply(ri, hi)
                || !self.approved(ri, hi)
            {
                continue;
            }
            let Some(pi) = h.runtime.phase_index else {
                continue;
            };
            let hosts = self.live[ri].phase_hosts(pi);
            let cap = self.live[ri].record.runtime.phases[pi]
                .parallel
                .resolve(hosts.len());
            let inflight = hosts.iter().filter(|&&i| self.takes_slot(ri, i)).count();
            let slot = !self.unchanged(ri, hi);
            let usage = self.usage(ri);
            if self.clear_to_start(ri, hi, slot, &usage) && (inflight < cap || !slot) {
                self.start_baseline(ri, hi);
                changed = true;
            }
        }
        changed
    }

    /// A host failed (or never answered) the pre-phase gate of phase `p`: it
    /// is failed with the gate's checks, so retry, continue and skip apply to
    /// it and a resume does not re-run the same gate on it, and the rollout
    /// pauses naming it.
    fn fail_gate(&mut self, ri: usize, p: usize, host: &str, why: &str) {
        self.live[ri].record.runtime.phases[p].gate = None;
        self.live[ri].dirty = true;
        if let Some(hi) = self.live[ri].find_key(host) {
            self.live[ri].hosts[hi].runtime.error = Some(why.to_owned());
            self.live[ri].hosts[hi].runtime.disconnected_at = None;
            self.set_host_state(ri, hi, HostPhase::Failed, why);
        }
        self.pause(ri, "gate", format!("{host}: {why}"), Some(host.to_owned()));
    }

    /// Hosts another live rollout (another rollout's phases, or an open
    /// stragglers stage) is working on: they are not started here until
    /// that is done. A host stewarding a cluster mid-apply is not busy: the
    /// cluster's work runs on a lane of its own.
    fn busy_elsewhere(&self, ri: usize) -> HashSet<String> {
        self.live
            .iter()
            .enumerate()
            .filter(|(rj, _)| *rj != ri)
            .flat_map(|(_, l)| {
                l.hosts
                    .iter()
                    .filter(|h| h.state.in_flight() || h.state == HostPhase::RollingBack)
                    .filter(|h| h.runtime.kind == TargetKind::Host)
                    .map(|h| h.host.clone())
            })
            .collect()
    }

    /// Another live rollout (running, or stable with its stragglers stage
    /// open) has a row for `host`: it speaks for the agent until that row is
    /// done, so no second rollout admits the host meanwhile.
    fn spoken_for_elsewhere(&self, ri: usize, host: &str) -> bool {
        self.live.iter().enumerate().any(|(rj, l)| {
            rj != ri
                && (l.record.is_active() || l.record.runtime.stragglers_open)
                && l.hosts
                    .iter()
                    .any(|h| h.host == host && !h.state.finished())
        })
    }

    fn start_gate(&mut self, ri: usize, p: usize) {
        // A target this rollout changed nothing on (in a single step) is not
        // gated: its health is not the rollout's doing.
        let targets: Vec<usize> = (0..self.live[ri].hosts.len())
            .filter(|&hi| {
                let h = &self.live[ri].hosts[hi];
                h.state == HostPhase::Healthy
                    && h.runtime.phase_index.is_some_and(|i| i <= p)
                    && !(h.runtime.kind == TargetKind::Stack && h.runtime.removal)
                    && !(h.runtime.step == 0 && self.unchanged(ri, hi))
            })
            .collect();
        let mut gate = GateRuntime::default();
        let tp = traceparent_of(&self.live[ri].span).unwrap_or_default();
        let now = self.now();
        for hi in targets {
            let rid = new_id();
            let host = self.row_key(ri, hi);
            gate.pending.insert(host, rid.clone());
            if self.row_connected(ri, hi) {
                self.send_to(
                    ri,
                    hi,
                    server_message::Msg::Health(RunHealth {
                        target: String::new(),
                        workload: String::new(),
                        revision: String::new(),
                        request_id: rid,
                        scope: HealthScope::Rollout as i32,
                        modules: vec![],
                        until: None,
                        traceparent: tp.clone(),
                    }),
                );
            } else {
                self.live[ri].hosts[hi]
                    .runtime
                    .disconnected_at
                    .get_or_insert(now);
                self.touch_host(ri, hi);
            }
        }
        let phase = &mut self.live[ri].record.runtime.phases[p];
        phase.state = PhaseState::Baking;
        phase.gate = Some(gate);
        self.live[ri].dirty = true;
    }

    async fn complete(&mut self, ri: usize) {
        // An action and a repair promote nothing and have no stragglers.
        let runtime = &self.live[ri].record.runtime;
        let why = match (&runtime.action, &runtime.repair) {
            (Some(_), _) => Some("every phase ran the action, baked and passed its gate"),
            (_, Some(_)) => Some("everything in scope was put back, baked and passed its gate"),
            (None, None) => None,
        };
        if let Some(why) = why {
            self.finish(ri, RolloutState::Completed, "controller", why);
            self.live[ri].record.runtime.end_reason = None;
            return;
        }
        let revision = self.live[ri].record.revision.clone();
        let id = self.live[ri].record.id.clone();
        self.finish(
            ri,
            RolloutState::Completed,
            "controller",
            "every phase baked and passed its gate",
        );
        self.live[ri].record.runtime.end_reason = None;
        self.stable = Some(revision.clone());
        self.stable_dirty = true;
        let trace = self.live[ri].record.runtime.trace_id.clone();
        self.audit(
            "controller",
            "revision.promoted",
            &id,
            format!("revision {} is now stable", short(&revision)),
            serde_json::json!({"revision": revision}),
            trace,
        );

        // Close older stragglers stages, carrying their unfinished hosts.
        let mut carried: Vec<String> = Vec::new();
        for rj in 0..self.live.len() {
            if rj == ri || !self.live[rj].record.runtime.stragglers_open {
                continue;
            }
            if let Some(si) = self.live[rj].stragglers_index() {
                for h in self.live[rj].phase_hosts(si) {
                    let host = &self.live[rj].hosts[h];
                    if !matches!(
                        host.state,
                        HostPhase::Healthy
                            | HostPhase::Skipped
                            | HostPhase::Failed
                            | HostPhase::RolledBack
                    ) {
                        carried.push(host.host.clone());
                    }
                }
                self.live[rj].record.runtime.phases[si].state = PhaseState::Done;
            }
            self.live[rj].record.runtime.stragglers_open = false;
            self.live[rj].dirty = true;
            let rid = self.live[rj].record.id.clone();
            self.audit(
                "controller",
                "rollout.stragglers.closed",
                &rid,
                format!("stragglers stage closed; carried to {id}"),
                serde_json::json!({"carried": carried}),
                None,
            );
        }

        // Open this rollout's stragglers stage.
        let policy = self.live[ri].record.policy.clone();
        let si = self.live[ri].record.runtime.phases.len();
        self.live[ri].record.runtime.phases.push(PhaseRuntime {
            name: STRAGGLERS.into(),
            state: PhaseState::Open,
            parallel: policy.stragglers.parallel,
            approval: policy.stragglers.approval,
            bake_seconds: policy.health.bake.as_secs(),
            max_failures: buckle_core::model::Parallelism::Count(0),
            virtual_stage: true,
            accepted_failures: 0,
            started: 0,
            gate: None,
            bake_until: None,
            stages: 1,
            open_stage: 0,
            // The stragglers stage has no end to hold: each target bakes
            // the whole `bake` on its own.
            target_bake_seconds: None,
            window_ended: false,
            unchanged: 0,
        });
        self.live[ri].record.runtime.current_phase = si;
        self.live[ri].record.runtime.stragglers_open = true;
        self.live[ri].dirty = true;
        for hi in 0..self.live[ri].hosts.len() {
            let h = &self.live[ri].hosts[hi];
            // Hosts not updated during their phase: missed, still planning,
            // held at baseline, or released from a baseline hold by an
            // operator's skip (`baseline: skip` excludes a host for good).
            let not_updated = matches!(
                h.state,
                HostPhase::Missed | HostPhase::PlanPending | HostPhase::Planned | HostPhase::Held
            ) || (h.state == HostPhase::Skipped
                && h.runtime.held_at_baseline
                && !h.runtime.applied);
            if not_updated {
                self.move_to_stragglers(ri, hi, si);
            }
        }
        // Targets that appeared since the freeze, and carried stragglers.
        let candidates = self.load_targets(None).await.unwrap_or_default();
        let fleet = self.live[ri].revision.clone();
        let given = self.given(&fleet).await;
        for (host, facts) in &candidates {
            let carried_here = carried.contains(&host.id);
            if host.status != HostStatus::Active || !host.has_machine() {
                continue;
            }
            if !carried_here && host.applied_revision.as_deref() == Some(revision.as_str()) {
                continue;
            }
            // A cluster rolled by placements: those without a row yet.
            if crate::targets::is_cluster(host) {
                self.add_cluster_stragglers(ri, host, facts, si, carried_here)
                    .await;
                self.settle_cluster(ri, host).await;
                continue;
            }
            if self.live[ri].takes_part(&host.id) {
                continue;
            }
            let work = match host.kind {
                TargetKind::Host => {
                    self.host_work(&given, &fleet, host, facts, &BTreeSet::new())
                        .0
                }
                _ => HostWork::Everything,
            };
            if work == HostWork::Nothing {
                self.settle_host(ri, host).await;
                continue;
            }
            if !carried_here {
                if self.live[ri].record.runtime.untargeted.contains(&host.id) {
                    continue;
                }
                let ctx = crate::fleet::record_context(host, facts, &fleet.fleet);
                if crate::fleet::phase_for(&ctx, &crate::fleet::effective_phases(&policy)).is_none()
                {
                    continue;
                }
            }
            self.add_straggler(ri, &host.id, si, host.kind, work);
        }
        self.settle_stacks(ri).await;
    }

    /// Host `record` is on the revision of rollout `ri` as it is.
    async fn settle_host(&mut self, ri: usize, record: &crate::store::HostRecord) {
        let revision = self.live[ri].record.revision.clone();
        if record.revision() == Some(revision.as_str()) {
            return;
        }
        let id = record.id.clone();
        if let Err(error) = self
            .store
            .call(move |db| db.hosts().settle(&id, &revision))
            .await
        {
            tracing::warn!(host = %record.id, %error, "the revision an unchanged host is on could not be recorded");
        }
    }

    /// Cluster `record` is on the revision of rollout `ri` when nothing of
    /// it had anything to do there.
    async fn settle_cluster(&mut self, ri: usize, record: &crate::store::HostRecord) {
        let revision = self.live[ri].record.revision.clone();
        let prefix = format!("{}/", record.id);
        let untargeted = &self.live[ri].record.runtime.untargeted;
        if !self.live[ri].rows_of(&record.id).is_empty()
            || untargeted.iter().any(|t| t.starts_with(&prefix))
            || self.applied.units(&record.id).next().is_none()
            || record.applied_revision.as_deref() == Some(revision.as_str())
        {
            return;
        }
        let id = record.id.clone();
        if let Err(error) = self
            .store
            .call(move |db| db.hosts().set_applied_revision(&id, &revision))
            .await
        {
            tracing::warn!(cluster = %record.id, %error, "the revision an unchanged cluster is on could not be recorded");
        }
        self.lease_resend.insert(record.id.clone());
    }

    /// Adds the placements of cluster `record` that have no row in rollout
    /// `ri` to its stragglers stage `si`: those a phase names (any, when the
    /// cluster was `carried` from an older stragglers stage). A cluster this
    /// rollout rolls as one row (an older executor) is left as it is.
    async fn add_cluster_stragglers(
        &mut self,
        ri: usize,
        record: &crate::store::HostRecord,
        facts: &Arc<serde_json::Value>,
        si: usize,
        carried: bool,
    ) {
        let whole = self.live[ri]
            .rows_of(&record.id)
            .into_iter()
            .map(|i| &self.live[ri].hosts[i].runtime)
            .any(|r| r.kind == TargetKind::Cluster && !r.former);
        if whole {
            return;
        }
        let revision = self.live[ri].revision.clone();
        let phases = crate::fleet::effective_phases(&self.live[ri].record.policy);
        let given = self.given(&revision).await;
        let ctx = given.context(record, facts, &revision);
        let placements = self
            .placements(&revision, &ctx, record, facts, &phases)
            .await;
        let now = self.now();
        let (id, rev) = (
            self.live[ri].record.id.clone(),
            self.live[ri].record.revision.clone(),
        );
        for p in placements {
            let there = self.live[ri].find_row(&record.id, &p.workload);
            if there.is_some_and(|hi| !self.live[ri].hosts[hi].runtime.former)
                || (!carried && p.phase.is_none())
                || !self.placement_work(&given, &revision, &ctx, record, &p, &BTreeSet::new())
            {
                continue;
            }
            let row = placement_row(
                &id,
                (&record.id, self.cluster_driver(&record.id)),
                &p,
                si,
                STRAGGLERS,
                &rev,
                now,
            );
            self.add_straggler_row(ri, row);
        }
    }

    fn move_to_stragglers(&mut self, ri: usize, hi: usize, si: usize) {
        {
            let h = &mut self.live[ri].hosts[hi];
            h.phase = STRAGGLERS.into();
            h.runtime.phase_index = Some(si);
            h.plan_digest = None;
            h.wave = None;
            h.runtime.held_at_baseline = false;
            h.runtime.error = None;
            h.runtime.error_detail = None;
            h.runtime.failed_checks.clear();
            // Its steps stand: what it needs still orders it there.
            h.runtime.opened = false;
            h.runtime.waiting = None;
        }
        self.live[ri].hosts[hi].state = HostPhase::Missed;
        self.set_host_state(
            ri,
            hi,
            HostPhase::PlanPending,
            "moved to the stragglers stage",
        );
        self.request_plan(ri, hi);
    }

    fn add_straggler(
        &mut self,
        ri: usize,
        host: &str,
        si: usize,
        kind: TargetKind,
        work: HostWork,
    ) {
        let now = self.now();
        let revision = self.live[ri].record.revision.clone();
        let id = self.live[ri].record.id.clone();
        let mut runtime = HostRuntime {
            revision,
            phase_index: Some(si),
            kind,
            units: work.units(),
            ..Default::default()
        };
        runtime.set_steps(vec![runtime.covered()]);
        self.add_straggler_row(
            ri,
            RolloutHostRecord {
                rollout: id,
                host: host.to_owned(),
                workload: String::new(),
                phase: STRAGGLERS.into(),
                wave: None,
                state: HostPhase::PlanPending,
                plan_digest: None,
                plan: None,
                result: None,
                health: None,
                created_at: now,
                updated_at: now,
                runtime,
            },
        );
    }

    /// Adds `row` (a host, a cluster or a placement) to the stragglers stage
    /// and asks for its plan.
    fn add_straggler_row(&mut self, ri: usize, row: RolloutHostRecord) {
        let key = view::row_key(&row);
        let (host, workload) = (row.host.clone(), row.workload.clone());
        let id = self.live[ri].record.id.clone();
        let hi = self.live[ri].place(row);
        let trace = self.live[ri].record.runtime.trace_id.clone();
        self.audit(
            "controller",
            "rollout.stragglers.added",
            &id,
            format!("{key} joined the stragglers stage"),
            serde_json::json!({"host": host, "workload": workload, "phase": STRAGGLERS}),
            trace,
        );
        self.request_plan(ri, hi);
    }

    async fn maybe_add_straggler(&mut self, host: &str, applied: Option<&str>) {
        let Some(ri) = self
            .live
            .iter()
            .position(|l| l.record.runtime.stragglers_open)
        else {
            return;
        };
        if self.excluded.contains(host) {
            return;
        }
        // What is on the revision but not known to be (a removed host whose
        // agent came back) is configured as a new one.
        if applied == Some(self.live[ri].record.revision.as_str())
            && self.applied.units(host).next().is_some()
        {
            return;
        }
        // A host a running rollout admitted to one of its phases converges
        // there; taking it to the older stable revision as well would have
        // two rollouts speak for one agent.
        if self.spoken_for_elsewhere(ri, host) {
            return;
        }
        if self.live[ri]
            .record
            .runtime
            .untargeted
            .iter()
            .any(|h| h == host)
        {
            return;
        }
        let h = host.to_owned();
        let found = self
            .store
            .call(move |db| {
                let Some(rec) = db.hosts().target(&h)? else {
                    return Ok(None);
                };
                let facts = db.hosts().facts_or_null(&h)?;
                Ok(Some((rec, facts)))
            })
            .await
            .ok()
            .flatten();
        let Some((record, facts)) = found else { return };
        if let Some(c) = &record.cluster {
            self.clusters.insert(record.id.clone(), c.spec.clone());
        }
        if record.status != HostStatus::Active || !record.has_machine() {
            return;
        }
        if crate::targets::is_cluster(&record) {
            if let Some(si) = self.live[ri].stragglers_index() {
                self.add_cluster_stragglers(ri, &record, &facts, si, false)
                    .await;
            }
            return;
        }
        if self.live[ri].takes_part(host) {
            return;
        }
        let ctx = crate::fleet::record_context(&record, &facts, &self.live[ri].revision.fleet);
        if crate::fleet::phase_for(
            &ctx,
            &crate::fleet::effective_phases(&self.live[ri].record.policy),
        )
        .is_none()
        {
            return;
        }
        let Some(si) = self.live[ri].stragglers_index() else {
            return;
        };
        match self.work_on(ri, &record, &facts).await {
            HostWork::Nothing => self.settle_host(ri, &record).await,
            work => self.add_straggler(ri, host, si, record.kind, work),
        }
    }

    async fn drive_stragglers(&mut self, ri: usize) {
        let Some(si) = self.live[ri].stragglers_index() else {
            return;
        };
        self.open_rows(ri, si).await;
        self.serve_waiting_executors(ri, si, false).await;
        let hosts = self.live[ri].phase_hosts(si);
        let cap = self.live[ri].record.runtime.phases[si]
            .parallel
            .resolve(hosts.len());
        let busy: HashSet<String> = self
            .live
            .iter()
            .filter(|l| l.record.is_active())
            .flat_map(|l| l.hosts.iter().filter(|h| !h.runtime.former))
            .map(|h| h.host.clone())
            .collect();
        let mut inflight = hosts.iter().filter(|&&i| self.takes_slot(ri, i)).count();
        let mut usage = self.usage(ri);
        // The stragglers stage has no end: a row that waits says why.
        for hi in self.start_order(ri, &hosts, &usage) {
            let slot = !self.unchanged(ri, hi);
            if !self.clear_to_start(ri, hi, slot, &usage) || (slot && inflight >= cap) {
                continue;
            }
            let h = &self.live[ri].hosts[hi];
            let startable = h.state == HostPhase::Planned
                && self.row_eligible(ri, hi)
                && !busy.contains(&h.host)
                && !self.row_session(ri, hi).is_some_and(|s| busy.contains(&s))
                && self.approved(ri, hi);
            if !startable {
                continue;
            }
            if slot {
                take_places(&mut usage, &self.live[ri].hosts[hi].runtime.runs);
            }
            self.start_baseline(ri, hi);
            inflight += usize::from(slot);
        }
    }

    /// Whether `workload` runs on `cluster` outside this rollout: the
    /// cluster's applied revision selects it there, and none of its
    /// required checks reads as failing.
    async fn running_on(&self, cluster: &str, workload: &str) -> bool {
        let c = cluster.to_owned();
        let found = self
            .store
            .call(move |db| {
                let Some(rec) = db.hosts().target(&c)? else {
                    return Ok(None);
                };
                let facts = db.hosts().facts_or_null(&c)?;
                let checks = db.health().current(&c)?;
                Ok(Some((rec, facts, checks)))
            })
            .await;
        let Ok(Some((rec, facts, checks))) = found else {
            return false;
        };
        let Some(applied) = rec.applied_revision.clone() else {
            return false;
        };
        let Ok(rev) = self.revisions.load(&applied).await else {
            return false;
        };
        let ctx = crate::fleet::record_context(&rec, &facts, &rev.fleet);
        if !buckle_core::engine::selected_workloads(&rev, &ctx)
            .iter()
            .any(|w| w.config.name == workload)
        {
            return false;
        }
        !checks
            .iter()
            .any(|c| c.module == workload && c.required && c.status == "fail")
    }

    fn drive_rollback(&mut self, ri: usize) -> bool {
        let mut changed = false;
        loop {
            let Some(p) = self.live[ri].record.runtime.rollback_phase else {
                self.finish(
                    ri,
                    RolloutState::RolledBack,
                    "controller",
                    "previous stable revision applied to every updated host",
                );
                self.live[ri].record.runtime.end_reason = None;
                return true;
            };
            let targets: Vec<usize> = self.live[ri]
                .phase_hosts(p)
                .into_iter()
                .filter(|&i| rollback_target(&self.live[ri].hosts[i]))
                .collect();
            for &hi in &targets {
                let state = self.live[ri].hosts[hi].state;
                let attempted = matches!(state, HostPhase::RollingBack | HostPhase::RolledBack)
                    || (state == HostPhase::Failed
                        && self.live[ri].hosts[hi]
                            .runtime
                            .error
                            .as_deref()
                            .is_some_and(|e| e.starts_with("rollback failed")));
                if !attempted {
                    self.live[ri].hosts[hi].runtime.apply_run =
                        Some(crate::store::RunRecord::new_id());
                    self.placements_rolling_back(ri, hi);
                }
                if !attempted && self.row_connected(ri, hi) {
                    self.set_host_state(ri, hi, HostPhase::RollingBack, "rolling back");
                    self.send_rollback(ri, hi);
                    changed = true;
                } else if !attempted {
                    // Wait for it; the disconnect timeout fails it eventually.
                    self.live[ri].hosts[hi].state = HostPhase::RollingBack;
                    self.live[ri].hosts[hi]
                        .runtime
                        .disconnected_at
                        .get_or_insert(self.clock.now());
                    self.touch_host(ri, hi);
                }
            }
            let waiting = targets
                .iter()
                .any(|&i| self.live[ri].hosts[i].state == HostPhase::RollingBack);
            if waiting {
                return changed;
            }
            self.live[ri].record.runtime.rollback_phase = (0..p).rev().find(|&q| {
                self.live[ri]
                    .phase_hosts(q)
                    .iter()
                    .any(|&i| rollback_target(&self.live[ri].hosts[i]))
            });
            self.live[ri].dirty = true;
            changed = true;
        }
    }

    fn refresh_display(&mut self, ri: usize) {
        let now = self.now();
        let live = &mut self.live[ri];
        let cur = live.record.runtime.current_phase;
        let running = live.record.is_running();
        let paused = live.record.state == RolloutState::Paused;
        let n_phases = live.record.runtime.phases.len();
        let mut display = None;
        for i in 0..n_phases {
            let hosts: Vec<usize> = (0..live.hosts.len())
                .filter(|&h| live.hosts[h].runtime.phase_index == Some(i))
                .collect();
            let phase = &live.record.runtime.phases[i];
            if phase.virtual_stage {
                continue;
            }
            let state = if live.record.is_terminal() {
                if i < cur || phase.state == PhaseState::Done {
                    PhaseState::Done
                } else {
                    PhaseState::Skipped
                }
            } else if i < cur {
                PhaseState::Done
            } else if i > cur {
                PhaseState::Pending
            } else if paused {
                PhaseState::Paused
            } else if phase.gate.is_some() {
                PhaseState::Baking
            } else {
                let any_flight = hosts.iter().any(|&h| live.hosts[h].state.in_flight());
                let all_baking = any_flight
                    && hosts
                        .iter()
                        .filter(|&&h| live.hosts[h].state.in_flight())
                        .all(|&h| {
                            matches!(
                                live.hosts[h].state,
                                HostPhase::Baking | HostPhase::Undraining
                            )
                        });
                let waiting_approval = !any_flight
                    && hosts.iter().any(|&h| {
                        matches!(live.hosts[h].state, HostPhase::Planned | HostPhase::Held)
                            && view::needs_approval(Some(phase), &live.hosts[h], &live.approvals)
                    });
                let in_window =
                    !any_flight && phase_window(live, i).is_some_and(|until| now < until);
                if waiting_approval {
                    PhaseState::AwaitingApproval
                } else if all_baking || in_window {
                    PhaseState::Baking
                } else {
                    PhaseState::Running
                }
            };
            if i == cur && running {
                let all_planning = !hosts.is_empty()
                    && hosts
                        .iter()
                        .all(|&h| live.hosts[h].state == HostPhase::PlanPending);
                display = Some(match state {
                    _ if all_planning => RolloutState::Planning,
                    PhaseState::AwaitingApproval => RolloutState::AwaitingApproval,
                    PhaseState::Baking => RolloutState::Baking,
                    _ => RolloutState::Rolling,
                });
            }
            // The phase bakes until its last baking row does (a row done,
            // baked, skipped or failed, no longer holds it), or its own
            // window closes.
            let window = (i == cur)
                .then(|| phase_window(live, i))
                .flatten()
                .filter(|until| now < *until);
            let bake_until = hosts
                .iter()
                .filter(|&&h| live.hosts[h].state == HostPhase::Baking)
                .filter_map(|&h| live.hosts[h].runtime.bake_until)
                .chain(window)
                .max();
            let phase = &mut live.record.runtime.phases[i];
            if phase.state != state || phase.bake_until != bake_until {
                phase.state = state;
                phase.bake_until = bake_until;
                live.dirty = true;
            }
        }
        if let Some(d) = display
            && d != live.record.state
        {
            self.set_rollout_state(ri, d, "controller", "");
        }
    }

    // ------------------------------------------------------------ executors

    /// Points each cluster row among `rows` still without an executor (and
    /// still to plan or apply) at its cluster's steward, returning the rows
    /// that got one. A cluster nobody stewards starts the "awaiting
    /// executor" grace when `grace` (inside a phase; the stragglers stage
    /// waits without end).
    async fn assign_executors(&mut self, ri: usize, rows: &[usize], grace: bool) -> Vec<usize> {
        let waiting: Vec<usize> = rows
            .iter()
            .copied()
            .filter(|&hi| {
                let h = &self.live[ri].hosts[hi];
                h.runtime.kind.is_executed()
                    && h.runtime.executor.is_none()
                    && matches!(h.state, HostPhase::PlanPending | HostPhase::Planned)
            })
            .collect();
        if waiting.is_empty() {
            return Vec::new();
        }
        if self.any_steward_connected(ri, &waiting) {
            let targets = self.load_targets(None).await.unwrap_or_default();
            if waiting
                .iter()
                .any(|&hi| !self.steward_qualifies(ri, hi, &targets))
            {
                // This rollout's revision narrowed who may speak for the
                // cluster: elect under it before the old steward is asked
                // for a plan it would be refused an identity for.
                self.leases_dirty = true;
            }
        }
        self.review_leases_if_due().await;
        let targets = if self.any_steward_connected(ri, &waiting) {
            self.load_targets(None).await.unwrap_or_default()
        } else {
            Vec::new()
        };
        let now = self.now();
        let mut picked = Vec::new();
        for hi in waiting {
            match self.pick_executor(ri, hi, &targets) {
                Pick::Executor(executor) => {
                    self.set_executor(ri, hi, Some(executor));
                    self.live[ri].hosts[hi].runtime.disconnected_at = None;
                    picked.push(hi);
                }
                Pick::None if grace => {
                    let h = &mut self.live[ri].hosts[hi];
                    if h.runtime.disconnected_at.is_none() {
                        h.runtime.disconnected_at = Some(now);
                        self.touch_host(ri, hi);
                    }
                }
                Pick::None => {}
            }
        }
        picked
    }

    /// Picks executors for the open cluster rows of phase `p` that wait
    /// for one, and asks the newly spoken-for ones for their plans. Run on every pass, so a host that connects or finishes its
    /// own wave is picked up at once.
    async fn serve_waiting_executors(&mut self, ri: usize, p: usize, grace: bool) -> bool {
        let rows: Vec<usize> = self.live[ri]
            .phase_hosts(p)
            .into_iter()
            .filter(|&hi| {
                let h = &self.live[ri].hosts[hi];
                h.runtime.kind.is_executed()
                    && h.runtime.executor.is_none()
                    && !h.state.finished()
                    && self.stage_open(ri, hi)
            })
            .collect();
        if rows.is_empty() {
            return false;
        }
        let picked = self.assign_executors(ri, &rows, grace).await;
        for hi in &picked {
            if self.live[ri].hosts[*hi].state == HostPhase::PlanPending {
                self.request_plan(ri, *hi);
            }
        }
        !picked.is_empty()
    }

    /// The host agent that speaks for cluster row `hi` now: the cluster's
    /// steward, while it is connected (leases are assigned by
    /// [`Controller::assign_leases`] on the same pass).
    fn pick_executor(
        &self,
        ri: usize,
        hi: usize,
        targets: &[(crate::store::HostRecord, Arc<serde_json::Value>)],
    ) -> Pick {
        let live = &self.live[ri];
        let h = &live.hosts[hi];
        match self.executors.get(&h.host) {
            Some(steward) if self.connected(steward) && self.steward_qualifies(ri, hi, targets) => {
                Pick::Executor(steward.clone())
            }
            _ => Pick::None,
        }
    }

    fn any_steward_connected(&self, ri: usize, rows: &[usize]) -> bool {
        rows.iter().any(|&hi| {
            self.executors
                .get(&self.live[ri].hosts[hi].host)
                .is_some_and(|s| self.connected(s))
        })
    }

    /// Whether cluster row `hi`'s current steward (when there is one) may
    /// speak for the cluster under the rollout's own revision: the server
    /// issues its identities against that revision's `executors`.
    fn steward_qualifies(
        &self,
        ri: usize,
        hi: usize,
        targets: &[(crate::store::HostRecord, Arc<serde_json::Value>)],
    ) -> bool {
        let live = &self.live[ri];
        let cluster = &live.hosts[hi].host;
        let Some(steward) = self.executors.get(cluster) else {
            return true;
        };
        !self.connected(steward)
            || self
                .steward_candidates(cluster, &live.revision.fleet, targets)
                .contains(steward)
    }

    /// The fleet config that decides who may steward `cluster`: the
    /// revision of the newest live rollout that is to change it, or has (its
    /// plans, applies and checks ask for identities under that revision, and
    /// `reference` may not know the cluster yet), else `reference`.
    fn governing_fleet<'a>(
        &'a self,
        cluster: &str,
        reference: &'a buckle_core::model::FleetConfig,
    ) -> &'a buckle_core::model::FleetConfig {
        self.live
            .iter()
            .rev()
            .find(|l| {
                l.record.is_active()
                    && l.hosts.iter().any(|h| {
                        h.host == cluster
                            && h.runtime.kind.is_executed()
                            && (!h.state.finished() || h.state == HostPhase::Healthy)
                    })
            })
            .map(|l| &l.revision.fleet)
            .unwrap_or(reference)
    }

    /// The hosts that may steward cluster `target` now, in order of
    /// preference: connected and active, offering its driver, and whom its
    /// `served_by` selects. One without a machine of its own comes first: no
    /// host's rollout interrupts it. Then names sort.
    fn steward_candidates(
        &self,
        target: &str,
        fleet: &buckle_core::model::FleetConfig,
        targets: &[(crate::store::HostRecord, Arc<serde_json::Value>)],
    ) -> Vec<String> {
        if buckle_core::stacks::of_target(target).is_some() {
            return self.runners(target, fleet, targets);
        }
        let mut inside: Vec<String> = Vec::new();
        let mut outside: Vec<String> = Vec::new();
        for (h, _) in targets {
            if h.kind != TargetKind::Host
                || h.status != HostStatus::Active
                || self.excluded.contains(&h.id)
                || !self.connected(&h.id)
            {
                continue;
            }
            // The same decision that Credential makes, so a steward is never
            // one that the server would then refuse.
            let stored = |id: &str| self.clusters.get(id).cloned();
            if crate::workload::serves(h, target, fleet, stored) {
                match h.has_machine() {
                    false => inside.push(h.id.clone()),
                    true => outside.push(h.id.clone()),
                }
            }
        }
        inside.sort();
        outside.sort();
        inside.extend(outside);
        inside
    }

    /// Which host should steward `target`: an in-cluster executor when one
    /// is connected, else the current steward while it qualifies, else the
    /// first candidate; `None` when nobody can speak for the cluster.
    fn choose_steward(
        &self,
        target: &str,
        fleet: &buckle_core::model::FleetConfig,
        targets: &[(crate::store::HostRecord, Arc<serde_json::Value>)],
    ) -> Option<String> {
        let candidates = self.steward_candidates(target, fleet, targets);
        let in_cluster = candidates
            .iter()
            .find(|c| targets.iter().any(|(h, _)| &h.id == *c && !h.has_machine()));
        if let Some(c) = in_cluster {
            return Some(c.clone());
        }
        let current = self.executors.get(target);
        if let Some(c) = current
            && candidates.contains(c)
        {
            return Some(c.clone());
        }
        candidates.first().cloned()
    }

    /// Records `executor` as cluster row `hi`'s executor (and the cluster's
    /// last, for stickiness), with an audit entry.
    fn set_executor(&mut self, ri: usize, hi: usize, executor: Option<String>) {
        let cluster = self.live[ri].hosts[hi].host.clone();
        let from = self.live[ri].hosts[hi].runtime.executor.clone();
        if from == executor {
            return;
        }
        self.live[ri].hosts[hi].runtime.executor = executor.clone();
        self.touch_host(ri, hi);
        if let Some(e) = &executor {
            self.executors.insert(cluster.clone(), e.clone());
            self.executors_dirty.insert(cluster.clone());
        }
        let (id, trace) = {
            let live = &self.live[ri];
            (live.record.id.clone(), live.record.runtime.trace_id.clone())
        };
        let stack = self.live[ri].hosts[hi].runtime.kind == TargetKind::Stack;
        let message = match (&from, &executor) {
            (_, Some(e)) if stack => format!("{cluster}: {e} runs the stack"),
            (_, Some(e)) => format!("{cluster}: {e} speaks for the cluster"),
            (Some(f), None) if stack => format!("{cluster}: {f} no longer runs the stack"),
            (Some(f), None) => format!("{cluster}: {f} no longer speaks for the cluster"),
            (None, None) => return,
        };
        self.audit(
            "controller",
            "rollout.target.executor",
            &id,
            message,
            serde_json::json!({"host": cluster, "executor": executor, "from": from}),
            trace,
        );
    }

    /// Cluster row `hi`'s executor stayed away past the disconnect timeout:
    /// the lease moves to another candidate and the row with it (planned
    /// again when it was in flight); with none to pick, the cluster fails
    /// its wave when it was in flight, else waits.
    async fn executor_lost(&mut self, ri: usize, hi: usize) {
        let lost = self.live[ri].hosts[hi].runtime.executor.clone();
        let state = self.live[ri].hosts[hi].state;
        let cluster = self.live[ri].hosts[hi].host.clone();
        let is_stack = self.live[ri].hosts[hi].runtime.kind == TargetKind::Stack;
        if is_stack && state == HostPhase::Applying {
            // Its apply may still be running there: nothing else may take
            // the stack until that is known, so neither lease nor lock move.
            let why = format!(
                "its runner {} was lost while applying, and may still be: the stack stays locked until the runner returns or an operator unlocks it",
                lost.unwrap_or_default()
            );
            self.live[ri].hosts[hi].runtime.error = Some(why.clone());
            self.fail_host(ri, hi, &why);
            return;
        }
        let targets = self.load_targets(None).await.unwrap_or_default();
        let fleet = self.live[ri].revision.fleet.clone();
        let picked = self
            .choose_steward(&cluster, &fleet, &targets)
            .filter(|c| Some(c) != lost.as_ref());
        self.set_steward(
            &cluster,
            picked.clone(),
            "controller",
            "its steward stayed disconnected",
        );
        if let Some(to) = picked {
            // Moved with the lease above, unless the row was pointed
            // elsewhere already.
            if self.live[ri].hosts[hi].runtime.executor.as_ref() != Some(&to) {
                self.repoint_row(ri, hi, to, "controller");
            }
            return;
        }
        self.set_executor(ri, hi, None);
        match state {
            s if s.in_flight() || s == HostPhase::RollingBack => {
                let why = format!(
                    "executor {} lost and no other connected host can {}",
                    lost.unwrap_or_default(),
                    if is_stack {
                        "run the stack"
                    } else {
                        "speak for the cluster"
                    }
                );
                self.live[ri].hosts[hi].runtime.error = Some(why.clone());
                if s == HostPhase::RollingBack {
                    self.set_host_state(
                        ri,
                        hi,
                        HostPhase::Failed,
                        "rollback failed; needs attention",
                    );
                } else {
                    self.fail_host(ri, hi, &why);
                }
            }
            HostPhase::PlanPending | HostPhase::Planned if !is_stack && self.holds(ri, hi) => {
                // It had its time to come back. Nothing was done there, so
                // the rollout stops on it: it would end as if it had, and make
                // its commit the stable one.
                let patience = chrono::Duration::from_std(self.options.disconnect_timeout);
                let patience = patience.unwrap_or_default() + chrono::Duration::seconds(1);
                let since = self.now() - patience;
                let runtime = &mut self.live[ri].hosts[hi].runtime;
                runtime.unready_since = Some(since);
                runtime.opened = false;
                self.touch_host(ri, hi);
            }
            _ => {
                // Still to plan or apply when the grace ran out, and nothing
                // comes after it: it misses its phase like an offline host
                // and converges in the stragglers stage, where it waits for
                // an executor without end.
                let in_stragglers =
                    self.live[ri].hosts[hi].runtime.phase_index == self.live[ri].stragglers_index();
                if !in_stragglers
                    && matches!(
                        self.live[ri].hosts[hi].state,
                        HostPhase::PlanPending | HostPhase::Planned
                    )
                {
                    let why = self.without_runner(ri, hi).unwrap_or_else(|| {
                        "no connected host could speak for the cluster within the grace".to_owned()
                    });
                    self.set_host_state(ri, hi, HostPhase::Missed, &why);
                }
            }
        }
    }

    /// Whether row `hi`, whose cluster nobody serves, stops the rollout rather
    /// than miss its phase: where phases after its own go by what it brings,
    /// or where nothing else of the rollout was applied, which would otherwise
    /// end as if it had been and make its commit the stable one. One that did
    /// something else goes on, as an offline host lets it, unless nobody has
    /// approved anything of a phase that asks for it.
    fn holds(&self, ri: usize, hi: usize) -> bool {
        let live = &self.live[ri];
        let done = |(i, h): (usize, &RolloutHostRecord)| {
            h.runtime.applied && h.state == HostPhase::Healthy && !self.unchanged(ri, i)
        };
        let unapproved = live.hosts[hi]
            .runtime
            .phase_index
            .is_some_and(|p| self.unapproved(ri, p, &live.phase_hosts(p)));
        self.decides_what_follows(ri, hi)
            || self.in_a_phase(ri, hi)
                && live.hosts[hi].runtime.kind == TargetKind::Workload
                && (unapproved || !live.hosts.iter().enumerate().any(done))
    }

    /// Whether row `hi` brings something in a phase of its own, not the
    /// stragglers stage.
    fn in_a_phase(&self, ri: usize, hi: usize) -> bool {
        let live = &self.live[ri];
        let row = &live.hosts[hi].runtime;
        let phase = row.phase_index.filter(|_| !row.removal);
        let phase = phase.and_then(|p| live.record.runtime.phases.get(p));
        phase.is_some_and(|p| !p.virtual_stage)
    }

    /// Whether row `hi` brings something to a cluster that phases after its own
    /// go by.
    fn decides_what_follows(&self, ri: usize, hi: usize) -> bool {
        let live = &self.live[ri];
        let phases = &live.record.runtime.phases;
        let Some(own) = live.hosts[hi].runtime.phase_index else {
            return false;
        };
        self.in_a_phase(ri, hi)
            && (own + 1..phases.len())
                .any(|p| !phases[p].virtual_stage && !live.phase_hosts(p).is_empty())
    }

    // ------------------------------------------------------------ late admission

    /// The first phase of rollout `ri` that a target may still join: the next
    /// one, or the current while a cluster in it is not ready, as what it
    /// waits for may be its first machine.
    fn joinable(&self, ri: usize) -> usize {
        let live = &self.live[ri];
        let current = live.record.runtime.current_phase;
        let waits = |hi: &usize| {
            let h = &live.hosts[*hi];
            h.runtime.unready_since.is_some()
                && matches!(h.state, HostPhase::PlanPending | HostPhase::Planned)
        };
        current + usize::from(!live.phase_hosts(current).iter().any(waits))
    }

    /// Admits targets that appeared since the freeze (`only` that host, or
    /// every host) to the phase of rollout `ri` that their labels select, if
    /// that one is still [`joinable`](Self::joinable); its stages are laid out
    /// again around them. Anything that matches an earlier phase waits for the
    /// stragglers stage. Called when a host connects (its Hello labels are
    /// stored by then), when a host's status or labels change, and when a
    /// phase ends.
    async fn admit_late_targets(&mut self, ri: usize, only: Option<&str>) {
        // An action and a repair run on the targets they were started for.
        let runtime = &self.live[ri].record.runtime;
        if !self.live[ri].record.is_running()
            || runtime.action.is_some()
            || runtime.repair.is_some()
        {
            return;
        }
        let from = self.joinable(ri);
        let phases = crate::fleet::effective_phases(&self.live[ri].record.policy);
        if from >= phases.len() {
            return;
        }
        let revision = self.live[ri].record.revision.clone();
        let candidate = |this: &Self, host: &crate::store::HostRecord| {
            host.status == HostStatus::Active
                && host.has_machine()
                && !this.live[ri].takes_part(&host.id)
                && !this.live[ri].record.runtime.untargeted.contains(&host.id)
                && host.applied_revision.as_deref() != Some(revision.as_str())
                && !this.spoken_for_elsewhere(ri, &host.id)
        };
        let candidates: Vec<(crate::store::HostRecord, Arc<serde_json::Value>)> = match only {
            Some(host) => {
                if self.live[ri].takes_part(host) || self.spoken_for_elsewhere(ri, host) {
                    return;
                }
                let h = host.to_owned();
                let found = self
                    .store
                    .call(move |db| {
                        let Some(rec) = db.hosts().target(&h)? else {
                            return Ok(None);
                        };
                        let facts = db.hosts().facts_or_null(&h)?;
                        Ok(Some((rec, facts)))
                    })
                    .await;
                match found {
                    Ok(Some(found)) => vec![found],
                    _ => return,
                }
            }
            None => {
                let rev = self.live[ri].revision.clone();
                match self.load_targets(Some(rev)).await {
                    Ok(targets) => targets,
                    Err(_) => return,
                }
            }
        };
        let now = self.now();
        let id = self.live[ri].record.id.clone();
        let rev = self.live[ri].revision.clone();
        let mut touched: BTreeSet<usize> = BTreeSet::new();
        // Stages are laid out over the whole phase (a cluster's nodes among
        // them), and a cluster's executors are looked for among every host,
        // so both need every target, not just the one admitted.
        let targets: Option<Vec<(crate::store::HostRecord, Arc<serde_json::Value>)>> =
            only.is_none().then(|| candidates.clone());
        for (host, facts) in &candidates {
            if !candidate(self, host) {
                continue;
            }
            let given = self.given(&rev).await;
            let ctx = given.context(host, facts, &rev);
            let mut rows = Vec::new();
            if crate::targets::is_cluster(host) {
                for p in self.placements(&rev, &ctx, host, facts, &phases).await {
                    let going = BTreeSet::new();
                    if !self.placement_work(&given, &rev, &ctx, host, &p, &going) {
                        continue;
                    }
                    if let Some(pi) = p.phase.filter(|&pi| pi >= from) {
                        rows.push(placement_row(
                            &id,
                            (&host.id, self.cluster_driver(&host.id)),
                            &p,
                            pi,
                            &phases[pi].name,
                            &revision,
                            now,
                        ));
                    }
                }
                self.admit_rows(ri, rows, &mut touched);
                continue;
            }
            let Some(pi) = crate::fleet::phase_for(&ctx, &phases) else {
                continue;
            };
            if pi < from {
                continue;
            }
            let units = match host.kind {
                TargetKind::Host => match self.work_on(ri, host, facts).await {
                    HostWork::Nothing => continue,
                    work => work.units(),
                },
                _ => None,
            };
            rows.push(RolloutHostRecord {
                rollout: id.clone(),
                host: host.id.clone(),
                workload: String::new(),
                phase: phases[pi].name.clone(),
                wave: None,
                state: HostPhase::PlanPending,
                plan_digest: None,
                plan: None,
                result: None,
                health: None,
                created_at: now,
                updated_at: now,
                runtime: HostRuntime {
                    revision: revision.clone(),
                    phase_index: Some(pi),
                    kind: host.kind,
                    units,
                    ..Default::default()
                },
            });
            self.admit_rows(ri, rows, &mut touched);
        }
        if touched.is_empty() {
            return;
        }
        let targets = match targets {
            Some(targets) => targets,
            None => self.load_targets(None).await.unwrap_or(candidates),
        };
        // A cycle among targets admitted late cannot refuse a rollout under
        // way: its rows wait for each other, and the phase stalls on them.
        self.compute_stages(ri, Some(&touched), &targets);
        for pi in touched {
            for hi in self.live[ri].phase_hosts(pi) {
                if self.live[ri].hosts[hi].state == HostPhase::PlanPending
                    && self.live[ri].hosts[hi].plan_digest.is_none()
                {
                    self.request_plan(ri, hi);
                }
            }
        }
    }

    /// Adds `rows` (admitted after the freeze) to rollout `ri`, noting the
    /// phases they joined in `touched`.
    fn admit_rows(
        &mut self,
        ri: usize,
        rows: Vec<RolloutHostRecord>,
        touched: &mut BTreeSet<usize>,
    ) {
        let id = self.live[ri].record.id.clone();
        for row in rows {
            let key = view::row_key(&row);
            let (host, workload, phase) =
                (row.host.clone(), row.workload.clone(), row.phase.clone());
            if let Some(pi) = row.runtime.phase_index {
                touched.insert(pi);
            }
            self.live[ri].place(row);
            let trace = self.live[ri].record.runtime.trace_id.clone();
            self.audit(
                "controller",
                "rollout.target.admitted",
                &id,
                format!("{key} joined phase '{phase}' after the freeze"),
                serde_json::json!({"host": host, "workload": workload, "phase": phase}),
                trace,
            );
        }
    }

    // ------------------------------------------------------------ persistence

    /// Writes the checkpoint (dirty rollouts and hosts, the stable revision,
    /// audit rows) in one transaction, then publishes live events and sends
    /// the queued messages. Returns whether the checkpoint was written.
    ///
    /// When the transaction fails nothing is lost or sent ahead of its
    /// state: the audit rows and the outbox are kept, finished rollouts stay
    /// live, and a retry is armed with a backoff.
    async fn flush(&mut self) -> bool {
        let mut rollouts = Vec::new();
        let mut hosts = Vec::new();
        // A cluster rolled by placements is on a revision once every one
        // of them is healthy (an executor's result speaks for its placement
        // only): recorded with the rows that completed it.
        let mut converged: BTreeMap<String, (String, String)> = BTreeMap::new();
        for l in &self.live {
            if l.dirty {
                rollouts.push(l.record.clone());
            }
            let mut clusters = BTreeSet::new();
            for &hi in &l.dirty_hosts {
                if let Some(h) = l.hosts.get(hi) {
                    hosts.push(h.clone());
                    if h.runtime.kind == TargetKind::Workload {
                        clusters.insert(h.host.as_str());
                    }
                }
            }
            for cluster in clusters {
                if let Some(rev) = l.cluster_converged(cluster) {
                    converged.insert(cluster.to_owned(), (rev, l.record.id.clone()));
                }
            }
        }
        for (cluster, (rev, rollout)) in &converged {
            let trace = self
                .live
                .iter()
                .find(|l| &l.record.id == rollout)
                .and_then(|l| l.record.runtime.trace_id.clone());
            self.audit(
                "controller",
                "rollout.target.converged",
                rollout,
                format!("{cluster}: every placement is on {}", short(rev)),
                serde_json::json!({"host": cluster, "revision": rev}),
                trace,
            );
        }
        let converged: Vec<(String, String)> = converged
            .into_iter()
            .map(|(c, (rev, _))| (c, rev))
            .collect();
        let audits = std::mem::take(&mut self.audits);
        let runs = std::mem::take(&mut self.new_runs);
        let stable = self.stable_dirty.then(|| self.stable.clone()).flatten();
        let cleared = self.pending_clear.clone();
        let let_go: Vec<(String, String)> = self
            .let_go_dirty
            .iter()
            .map(|(target, unit)| {
                let value = serde_json::to_string(&(target, unit)).unwrap_or_default();
                (let_go_key(target, unit), value)
            })
            .collect();
        let executors: Vec<(String, String)> = self
            .executors_dirty
            .iter()
            .filter_map(|c| self.executors.get(c).map(|e| (c.clone(), e.clone())))
            .collect();
        let applied = self.applied.changes();
        let fresh = self.live.iter().any(|l| l.fresh);
        let words = self.words(&applied);
        let stewards: Vec<(String, Option<String>)> = self
            .stewards_dirty
            .iter()
            .map(|(c, s)| (c.clone(), s.clone()))
            .collect();
        if !(rollouts.is_empty()
            && hosts.is_empty()
            && audits.is_empty()
            && runs.is_empty()
            && stable.is_none()
            && cleared.is_empty()
            && let_go.is_empty()
            && executors.is_empty()
            && converged.is_empty()
            && applied.is_empty()
            && words.is_empty()
            && stewards.is_empty())
        {
            let (r2, h2, a2, n2, s2) = (
                rollouts.clone(),
                hosts.clone(),
                audits.clone(),
                runs.clone(),
                stewards.clone(),
            );
            let said = words.clone();
            let moved: BTreeSet<String> = converged.iter().map(|(c, _)| c.clone()).collect();
            let result = self
                .store
                .transaction(move |db| {
                    for r in &r2 {
                        db.rollouts().save(r)?;
                    }
                    for h in &h2 {
                        db.rollouts().save_host(h)?;
                    }
                    for run in &n2 {
                        db.runs().add(run)?;
                    }
                    if let Some(s) = &stable {
                        db.kv().set(keys::STABLE_REVISION, s)?;
                    }
                    for (key, value) in &let_go {
                        db.kv().set(key, value)?;
                    }
                    for key in &cleared {
                        db.kv().delete(key)?;
                    }
                    for (cluster, executor) in &executors {
                        db.kv()
                            .set(&format!("{}{cluster}", keys::EXECUTOR_PREFIX), executor)?;
                    }
                    if fresh {
                        db.placements().drop_unapplied()?;
                    }
                    for ((target, unit), record) in &applied {
                        match record {
                            Some(record) => db.placements().put(record)?,
                            None => db.placements().remove(target, unit)?,
                        }
                    }
                    for ((target, unit), word) in &words {
                        db.placements().tell(target, unit, word.as_ref())?;
                    }
                    for (cluster, revision) in &converged {
                        db.hosts().set_applied_revision(cluster, revision)?;
                    }
                    for (cluster, steward) in &s2 {
                        db.hosts().set_steward(cluster, steward.as_deref())?;
                    }
                    let mut entries = Vec::new();
                    for a in &a2 {
                        entries.push(db.audit().add(a)?);
                    }
                    // The run each changed host is on, for its live row.
                    let mut run_ids = BTreeMap::new();
                    for rows in h2.chunk_by(|a, b| a.rollout == b.rollout) {
                        run_ids.insert(rows[0].rollout.clone(), db.runs().ids_for_rows(rows)?);
                    }
                    // What each has changed in all, where it had more than
                    // one plan.
                    let mut totals = Vec::new();
                    for h in &h2 {
                        let plans = match h.runtime.earlier.is_empty() {
                            true => view::PlanViews::default(),
                            false => view::PlanViews::of(db, std::slice::from_ref(h))?,
                        };
                        totals.push(view::total(h, &plans));
                    }
                    Ok((entries, run_ids, totals))
                })
                .await;
            match result {
                Ok((entries, run_ids, totals)) => {
                    self.flush_retry = None;
                    self.flush_failures = 0;
                    self.pending_clear.clear();
                    self.let_go_dirty.clear();
                    self.executors_dirty.clear();
                    self.applied.saved();
                    self.said.extend(said);
                    for (cluster, _) in &stewards {
                        if let Some(host) =
                            crate::views::load_summary(&self.store, &self.revisions, cluster).await
                        {
                            self.events.target_changed(host);
                        }
                    }
                    self.stewards_dirty.clear();
                    // What is watched follows what is applied, and where
                    // that can't be read, what is stable.
                    for (cluster, steward) in &self.executors {
                        let due = self.stable_dirty || moved.contains(cluster);
                        let sent = |out: &Out| matches!(out, Out::Lease { target, .. } if target == cluster);
                        if due && self.connected(steward) && !self.outbox.iter().any(sent) {
                            self.outbox.push(Out::Lease {
                                session: steward.clone(),
                                target: cluster.clone(),
                            });
                        }
                    }
                    if std::mem::take(&mut self.stable_dirty) {
                        self.tell_stable().await;
                    }
                    for l in &mut self.live {
                        l.dirty = false;
                        l.dirty_hosts.clear();
                        l.told = Some(l.stands());
                        l.fresh = false;
                    }
                    for r in &rollouts {
                        if let Some(l) = self.live.iter().find(|l| l.record.id == r.id) {
                            self.events.publish(LiveEvent::RolloutChanged {
                                rollout: view::summary(&l.record, Progress::of(&l.hosts)),
                            });
                        }
                    }
                    for (h, total) in hosts.iter().zip(totals) {
                        if let Some(l) = self.live.iter().find(|l| l.record.id == h.rollout) {
                            let mut host = view::host(&l.record, h, &l.approvals);
                            host.total = total;
                            let ids = run_ids.get(&h.rollout);
                            host.run_id = ids.and_then(|ids| {
                                ids.get(
                                    &h.host,
                                    host.workload.as_deref(),
                                    host.plan_digest.as_deref(),
                                )
                            });
                            for a in &mut host.earlier {
                                a.run_id = ids.and_then(|ids| ids.of_plan(&h.host, &a.digest));
                            }
                            self.events.publish(LiveEvent::RolloutHostChanged {
                                rollout_id: h.rollout.clone(),
                                host,
                            });
                        }
                    }
                    for e in entries {
                        self.events.publish(LiveEvent::Audit {
                            entry: buckle_api::AuditEntryRef {
                                id: e.id,
                                at: e.at,
                                action: e.action,
                                message: e.message,
                            },
                        });
                    }
                }
                Err(e) => {
                    // Keep the audit rows (ahead of any recorded since) and
                    // the outbox: nothing is sent before its state is saved.
                    let mut kept = audits;
                    kept.append(&mut self.audits);
                    self.audits = kept;
                    let mut kept = runs;
                    kept.append(&mut self.new_runs);
                    self.new_runs = kept;
                    self.flush_failures = self.flush_failures.saturating_add(1);
                    let backoff = 1i64 << self.flush_failures.min(5);
                    self.flush_retry = Some(self.now() + chrono::Duration::seconds(backoff));
                    tracing::error!(error = %e, failures = self.flush_failures, retry_in_s = backoff, "the rollout checkpoint could not be written; will retry");
                    return false;
                }
            }
        }
        let outbox = std::mem::take(&mut self.outbox);
        let mut undeliverable: BTreeSet<String> = BTreeSet::new();
        let mut unlocked = Vec::new();
        for out in outbox {
            match out {
                Out::Msg(host, m) => {
                    if !self.link.send(&host, *m) {
                        undeliverable.insert(host);
                    }
                }
                Out::AssignAndPlan {
                    session,
                    target,
                    workload,
                    revision,
                    stable,
                    units,
                } => {
                    if !self
                        .assign_and_plan(&session, &target, &workload, &revision, stable, units)
                        .await
                    {
                        undeliverable.insert(session);
                    }
                }
                Out::Targeted {
                    session,
                    target,
                    workload,
                    msg,
                } => {
                    if let Some(server_message::Msg::Apply(apply)) = &msg.msg
                        && let Err(error) = self.lock_for(&session, &target, &workload, apply).await
                    {
                        unlocked.push((target, apply.run_id.clone(), error));
                        continue;
                    }
                    if !self.send_targeted(&session, &target, &workload, *msg).await {
                        undeliverable.insert(session);
                    }
                }
                Out::Lease { session, target } => {
                    if !self.send_lease(&session, &target).await {
                        undeliverable.insert(session);
                    }
                }
            }
        }
        // A message that could not be delivered means the session is gone:
        // treat it as a disconnect so the disconnect timeout runs and the
        // reconnect re-issues what was lost.
        for host in undeliverable {
            tracing::debug!(host = %host, "a message could not be delivered; treating the host as disconnected");
            self.on_disconnected(&host);
        }
        for (target, run, error) in unlocked {
            self.lock_refused(&target, &run, &error);
        }
        // The reactions to these durable reports are saved: they may be acked.
        for done in std::mem::take(&mut self.ack_waiters) {
            let _ = done.send(true);
        }
        // Forget finished rollouts once their final state is written (they
        // stay in the store).
        self.live.retain(|l| {
            !l.record.is_terminal()
                || l.record.runtime.stragglers_open
                || l.dirty
                || !l.dirty_hosts.is_empty()
                || Controller::handing_back(l)
        });
        true
    }

    /// Sends Assign and RequestPlan over `host`'s session, for the host
    /// itself or for the cluster `target` it executes (the placement of
    /// `workload`, or the whole cluster); `false` when the host has no
    /// session.
    async fn assign_and_plan(
        &mut self,
        host: &str,
        target: &str,
        workload: &str,
        revision: &str,
        stable: bool,
        units: Vec<String>,
    ) -> bool {
        let assign = self.assign_message(host, target, workload, revision, stable);
        let Some(assign) = assign.await else {
            return true;
        };
        let assigned = self.link.send(host, assign);
        let planned = self.link.send(
            host,
            msg(server_message::Msg::Plan(RequestPlan {
                target: target.to_owned(),
                workload: workload.to_owned(),
                revision: revision.to_owned(),
                units,
            })),
        );
        assigned && planned
    }

    /// Sends `m` (scoped to `workload`'s placement, or the whole cluster) for
    /// the cluster `target` over `session`, behind a targeted Assign of the
    /// revision it concerns (for health, the one it names, else the
    /// cluster's applied revision, which the request then names); `false`
    /// when the session is gone.
    async fn send_targeted(
        &mut self,
        session: &str,
        target: &str,
        workload: &str,
        mut m: ServerMessage,
    ) -> bool {
        let revision = match &m.msg {
            Some(server_message::Msg::Plan(p)) => p.revision.clone(),
            Some(server_message::Msg::Apply(a)) => a.revision.clone(),
            Some(server_message::Msg::Rollback(r)) => r.revision.clone(),
            Some(server_message::Msg::Action(a)) => a.revision.clone(),
            Some(server_message::Msg::Health(h)) if !h.revision.is_empty() => h.revision.clone(),
            Some(server_message::Msg::Health(_)) => {
                let t = target.to_owned();
                self.store
                    .call(move |db| Ok(db.hosts().target(&t)?.and_then(|r| r.applied_revision)))
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_default()
            }
            _ => String::new(),
        };
        if let Some(server_message::Msg::Health(h)) = &mut m.msg {
            h.revision = revision.clone();
            h.workload = workload.to_owned();
        }
        if !revision.is_empty() {
            let stable = self.stable.as_deref() == Some(revision.as_str());
            if let Some(assign) = self
                .assign_message(session, target, workload, &revision, stable)
                .await
                && !self.link.send(session, assign)
            {
                return false;
            }
        }
        self.link.send(session, m)
    }

    /// The Assign of `revision` for `host` itself (empty `target`) or for
    /// the cluster `target` it executes: for a cluster, how to reach it and
    /// the secrets its workloads reference. A driver that does not come with
    /// Buckle reads both for itself, and is told when `workload` is to go.
    /// `None` when the revision or a record cannot be loaded (logged).
    async fn assign_message(
        &mut self,
        host: &str,
        target: &str,
        workload: &str,
        revision: &str,
        stable: bool,
    ) -> Option<ServerMessage> {
        let rev = match self.revisions.load(revision).await {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(revision = %revision, error = %e, "the revision to assign could not be loaded");
                return None;
            }
        };
        let h = if target.is_empty() { host } else { target }.to_owned();
        let rid = revision.to_owned();
        let receiver = host.to_owned();
        let found = self
            .store
            .call(move |db| {
                let rec = db.hosts().target(&h)?;
                let facts = db.hosts().facts_or_null(&h)?;
                let digest = db.revisions().get(&rid)?.and_then(|r| r.tarball_digest);
                Ok((rec, facts, digest, db.hosts().get(&receiver)?))
            })
            .await;
        let Ok((Some(record), facts, tree_digest, Some(receiver))) = found else {
            return None;
        };
        if record.kind == TargetKind::Stack {
            let stack = rev.stack(buckle_core::stacks::of_target(target).unwrap_or(target));
            let plugin = crate::fleet::trust_context(&receiver, &rev.fleet);
            let secrets = match stack {
                Some(stack) => Some(self.secrets.for_stack(&rev, stack, &plugin).await),
                None => None,
            };
            return Some(msg(server_message::Msg::Assign(Assign {
                target: target.to_owned(),
                revision: revision.to_owned(),
                stable,
                tree_digest: tree_digest.unwrap_or_default(),
                destroy: self.destroying(target, Some(revision)),
                cluster: Some(runner_target(&record)),
                workload: String::new(),
                secrets,
            })));
        }
        let ctx = crate::fleet::record_context(&record, &facts, &rev.fleet);
        // Whoever receives the bundle: the host itself, or the executor
        // of the cluster.
        let trusted = crate::fleet::trust_context(&receiver, &rev.fleet);
        let outside = matches!(ctx.driver, Driver::Outside(_));
        // What a rollout is doing to the unit was settled when it began, and is
        // what its plan was approved as.
        let row = self.live.iter().rev().find_map(|live| {
            live.hosts.iter().find(|h| {
                h.host == target
                    && h.workload == workload
                    && h.runtime.revision == revision
                    && !h.state.finished()
            })
        });
        let destroy = outside
            && !workload.is_empty()
            && match row {
                Some(row) => row.runtime.removal,
                None => {
                    let on = buckle_core::engine::selected_workloads(&rev, &ctx);
                    !on.iter().any(|w| w.config.name == workload)
                }
            };
        let (secrets, cluster) = if target.is_empty() {
            (self.secrets.for_host(&rev, &ctx, &trusted).await, None)
        } else {
            let Some(spec) = record.cluster.as_ref().map(|c| &c.spec) else {
                tracing::warn!(target = %target, "not a cluster target; nothing assigned");
                return None;
            };
            let declared = rev.fleet.fleet.clusters.get(target);
            let identity = declared
                .map(|d| d.identity.to_string())
                .unwrap_or_else(|| spec.identity.clone());
            let secret = buckle_core::model::ClusterIdentity::parse(&identity)
                .ok()
                .and_then(|i| i.secret().map(str::to_owned));
            let secrets = match outside {
                true => Default::default(),
                false => {
                    let secret = secret.as_deref();
                    let secrets = self.secrets.for_cluster(&rev, &ctx, &trusted, secret);
                    secrets.await
                }
            };
            let cluster = self.cluster_target(target, &record, spec, Some(&rev.fleet));
            (secrets, Some(cluster))
        };
        Some(msg(server_message::Msg::Assign(Assign {
            target: target.to_owned(),
            workload: String::new(),
            revision: revision.to_owned(),
            stable,
            secrets: Some(secrets),
            tree_digest: tree_digest.unwrap_or_default(),
            cluster,
            destroy,
        })))
    }
}

/// The row of placement `p` of `cluster` in phase `pi` (`phase`), moving it
/// to `revision`.
fn placement_row(
    rollout: &str,
    (cluster, driver): (&str, buckle_core::model::Driver),
    p: &Placement,
    pi: usize,
    phase: &str,
    revision: &str,
    now: DateTime<Utc>,
) -> RolloutHostRecord {
    RolloutHostRecord {
        rollout: rollout.to_owned(),
        host: cluster.to_owned(),
        workload: p.workload.clone(),
        phase: phase.to_owned(),
        wave: None,
        state: HostPhase::PlanPending,
        plan_digest: None,
        plan: None,
        result: None,
        health: None,
        created_at: now,
        updated_at: now,
        runtime: HostRuntime {
            revision: revision.to_owned(),
            phase_index: Some(pi),
            kind: TargetKind::Workload,
            driver: Some(driver),
            removal: p.removal,
            after: p.after.clone(),
            ..Default::default()
        },
    }
}

// ------------------------------------------------------------ leases

impl Controller {
    /// Re-evaluates which host stewards each cluster when prompted (a
    /// connect, a disconnect, a host or cluster change) or every
    /// [`LEASE_INTERVAL`], then (re)sends the leases due. A cluster is
    /// leased to one connected, capable host matching its `executors` (an
    /// in-cluster executor first); the lease stays with its holder while it
    /// qualifies, and survives a disconnect up to the disconnect timeout.
    async fn assign_leases(&mut self) {
        self.review_leases_if_due().await;
        for cluster in std::mem::take(&mut self.lease_resend) {
            if let Some(steward) = self.executors.get(&cluster)
                && self.connected(steward)
            {
                self.outbox.push(Out::Lease {
                    session: steward.clone(),
                    target: cluster,
                });
            }
        }
    }

    /// Reviews the leases when something prompted it or the interval
    /// passed (also run before an executor pick, so a cluster that just
    /// appeared is spoken for on the pass that plans it).
    async fn review_leases_if_due(&mut self) {
        let now = self.now();
        if !(self.leases_dirty || now >= self.leases_due) {
            return;
        }
        self.leases_dirty = false;
        self.leases_due = now + chrono::Duration::from_std(LEASE_INTERVAL).unwrap_or_default();
        self.review_leases(now).await;
    }

    /// One pass over every cluster target: see [`Controller::assign_leases`].
    async fn review_leases(&mut self, now: DateTime<Utc>) {
        let Ok(targets) = self.load_targets(None).await else {
            return;
        };
        let Some(reference) = crate::views::reference_revision(&self.store, &self.revisions).await
        else {
            return;
        };
        let fleet = &reference.fleet;
        let timeout =
            chrono::Duration::from_std(self.options.disconnect_timeout).unwrap_or_default();
        let clusters: Vec<String> = targets
            .iter()
            .filter(|(h, _)| h.kind == TargetKind::Cluster)
            .map(|(h, _)| h.id.clone())
            .chain(self.stacks.keys().cloned())
            .collect();
        self.no_runner.clear();
        for cluster in &clusters {
            if self.applying_stack(cluster) {
                continue;
            }
            let current = self.executors.get(cluster).cloned();
            let desired =
                self.choose_steward(cluster, self.governing_fleet(cluster, fleet), &targets);
            if desired.is_none() && buckle_core::stacks::of_target(cluster).is_some() {
                let why =
                    self.why_no_runner(cluster, self.governing_fleet(cluster, fleet), &targets);
                self.no_runner.insert(cluster.clone(), why);
            }
            let inside = desired
                .as_ref()
                .is_some_and(|d| in_cluster_executor(d, &targets));
            match (&current, &desired) {
                (Some(c), Some(d)) if c == d => {}
                (None, None) => {}
                // A steward whose session is up but which the controller
                // has not heard from yet (after a restart every agent comes
                // back at once, and what an agent can do is known from its
                // Hello) is still on its way, not disqualified.
                (Some(c), _) if !self.connected(c) || !self.online.contains(c) => {
                    // Away: the lease holds until the disconnect timeout,
                    // unless the cluster's own executor connects meanwhile.
                    let since = *self.steward_away.entry(cluster.clone()).or_insert(now);
                    if inside {
                        self.set_steward(
                            cluster,
                            desired,
                            "controller",
                            "an in-cluster executor is connected",
                        );
                    } else if since + timeout <= now {
                        self.set_steward(
                            cluster,
                            desired,
                            "controller",
                            "its steward stayed disconnected",
                        );
                    }
                }
                (Some(_), Some(_)) => {
                    let reason = if inside {
                        "an in-cluster executor is connected"
                    } else {
                        "its steward no longer qualifies"
                    };
                    self.set_steward(cluster, desired, "controller", reason);
                }
                (Some(_), None) => self.set_steward(
                    cluster,
                    None,
                    "controller",
                    "its steward no longer qualifies and no other host can speak for the cluster",
                ),
                (None, Some(_)) => {
                    self.set_steward(cluster, desired, "controller", "no host held its lease")
                }
            }
        }
        // A lease of a target that is gone ends.
        let stale: Vec<String> = self
            .executors
            .keys()
            .filter(|c| !clusters.contains(c))
            .cloned()
            .collect();
        for cluster in stale {
            self.set_steward(&cluster, None, "controller", "the target is gone");
        }
    }

    /// Hands cluster `target`'s lease to `steward`, or ends it (`None`):
    /// the kv entry and the cluster's record follow with the next
    /// checkpoint, the old holder gets a Release and the new one a Lease,
    /// and the live rollout rows the old holder spoke for move with it
    /// (planned again when they had a plan or were in flight).
    fn set_steward(&mut self, target: &str, steward: Option<String>, actor: &str, reason: &str) {
        let from = self.executors.get(target).cloned();
        if from == steward {
            return;
        }
        match &steward {
            Some(s) => {
                self.executors.insert(target.to_owned(), s.clone());
                self.executors_dirty.insert(target.to_owned());
                self.lease_resend.insert(target.to_owned());
            }
            None => {
                self.executors.remove(target);
                self.executors_dirty.remove(target);
                self.lease_resend.remove(target);
                self.pending_clear
                    .push(format!("{}{target}", keys::EXECUTOR_PREFIX));
            }
        }
        self.steward_away.remove(target);
        self.stewards_dirty
            .insert(target.to_owned(), steward.clone());
        if let Some(old) = &from
            && self.connected(old)
        {
            self.outbox.push(Out::Msg(
                old.clone(),
                Box::new(msg(server_message::Msg::Release(pb::Release {
                    target: target.to_owned(),
                    reason: reason.to_owned(),
                }))),
            ));
        }
        let message = match (&from, &steward) {
            (None, Some(s)) => format!("{target}: leased to {s} ({reason})"),
            (Some(f), Some(s)) => format!("{target}: lease moved from {f} to {s} ({reason})"),
            (Some(f), None) => format!("{target}: lease held by {f} ended ({reason})"),
            (None, None) => return,
        };
        self.audit(
            actor,
            "target.steward",
            target,
            message,
            serde_json::json!({
                "target": target,
                "steward": steward,
                "from": from,
                "reason": reason,
            }),
            None,
        );
        let Some(old) = from else {
            return;
        };
        for ri in 0..self.live.len() {
            if self.live[ri].record.is_terminal() && !self.live[ri].record.runtime.stragglers_open {
                continue;
            }
            for hi in 0..self.live[ri].hosts.len() {
                let h = &self.live[ri].hosts[hi];
                if h.runtime.kind == TargetKind::Host
                    || h.host != target
                    || h.runtime.executor.as_deref() != Some(old.as_str())
                {
                    continue;
                }
                match &steward {
                    Some(s) => self.repoint_row(ri, hi, s.clone(), actor),
                    None => self.set_executor(ri, hi, None),
                }
            }
        }
    }

    /// Cluster row `hi` is spoken for by `to` from now on. Its plan was the
    /// old holder's: planned again (a retry when it was in flight), or asked
    /// for when it was still waiting for one.
    fn repoint_row(&mut self, ri: usize, hi: usize, to: String, actor: &str) {
        let state = self.live[ri].hosts[hi].state;
        let from = self.live[ri].hosts[hi].runtime.executor.clone();
        self.set_executor(ri, hi, Some(to.clone()));
        self.live[ri].hosts[hi].runtime.disconnected_at = None;
        if state.in_flight() || state == HostPhase::Planned {
            let why = format!(
                "the lease moved from {} to {to}; re-planning",
                from.unwrap_or_default()
            );
            self.live[ri].hosts[hi].runtime.error = Some(why);
            self.replan(ri, hi, actor);
        } else if state == HostPhase::PlanPending {
            if from.is_none() {
                // Only now can its cluster say whether it is ready.
                self.live[ri].hosts[hi].runtime.opened = false;
            }
            self.request_plan(ri, hi);
        }
    }

    /// `host` sent a watch report for `target` without holding its lease
    /// (its lane outlived a handover, or a lease it never got): released.
    fn on_stale_steward(&mut self, host: &str, target: &str) {
        if self.executors.get(target).map(String::as_str) == Some(host) || !self.connected(host) {
            return;
        }
        self.outbox.push(Out::Msg(
            host.to_owned(),
            Box::new(msg(server_message::Msg::Release(pb::Release {
                target: target.to_owned(),
                reason: "another host holds its lease".to_owned(),
            }))),
        ));
    }

    /// An operator moves cluster `target`'s lease to `host`, which must
    /// qualify now (see [`Controller::steward_candidates`]); an in-cluster
    /// executor keeps the lease over an outside host.
    async fn move_lease_to(
        &mut self,
        actor: &str,
        target: &str,
        host: &str,
        note: &str,
    ) -> Result<String, CommandError> {
        let targets = self
            .load_targets(None)
            .await
            .map_err(CommandError::internal)?;
        let Some((record, _)) = targets.iter().find(|(h, _)| h.id == target) else {
            return Err(CommandError::not_found(format!("No target '{target}'.")));
        };
        if record.kind != TargetKind::Cluster {
            return Err(CommandError::invalid(
                format!("'{target}' is not a cluster; only clusters have a steward."),
                &[],
            ));
        }
        let Some(reference) = crate::views::reference_revision(&self.store, &self.revisions).await
        else {
            return Err(CommandError::conflict(
                "No valid revision declares the fleet yet.",
                &["Push a valid revision first."],
            ));
        };
        let candidates = self.steward_candidates(target, &reference.fleet, &targets);
        if !candidates.iter().any(|c| c == host) {
            return Err(CommandError::conflict(
                format!("'{host}' cannot speak for '{target}' now."),
                &[
                    "The host must be connected and active, run an agent with a lane per target, and match the cluster's `served_by` selector.",
                ],
            ));
        }
        if !in_cluster_executor(host, &targets)
            && let Some(inside) = candidates.iter().find(|c| in_cluster_executor(c, &targets))
        {
            return Err(CommandError::conflict(
                format!("'{inside}' runs inside '{target}' and keeps its lease."),
                &["An in-cluster executor speaks for its cluster while it is connected."],
            ));
        }
        if self.executors.get(target).map(String::as_str) == Some(host) {
            return Err(CommandError::conflict(
                format!("'{host}' already speaks for '{target}'."),
                &[],
            ));
        }
        let reason = if note.is_empty() {
            "moved by an operator"
        } else {
            note
        };
        self.set_steward(target, Some(host.to_owned()), actor, reason);
        Ok(target.to_owned())
    }

    /// Sends cluster `target`'s lease over `session`: a targeted Assign of
    /// the applied revision when there is one (the lane's watch checks its
    /// workloads), then the Lease with how to reach the cluster and how
    /// often to read it. `false` when the session is gone.
    async fn send_lease(&mut self, session: &str, target: &str) -> bool {
        let t = target.to_owned();
        let found = self.store.call(move |db| db.hosts().target(&t)).await;
        let Ok(Some(record)) = found else {
            return true;
        };
        if record.kind == TargetKind::Stack {
            return self.send_stack_lease(session, &record).await;
        }
        let Some(spec) = record.cluster.as_ref().map(|c| c.spec.clone()) else {
            return true;
        };
        let mut applied = record.applied_revision.clone().unwrap_or_default();
        let mut cluster = None;
        if !applied.is_empty() {
            let stable = self.stable.as_deref() == Some(applied.as_str());
            let assign = self.assign_message(session, target, "", &applied, stable);
            match assign.await {
                Some(assign) => {
                    if let Some(server_message::Msg::Assign(a)) = &assign.msg {
                        cluster = a.cluster.clone();
                    }
                    if !self.link.send(session, assign) {
                        return false;
                    }
                }
                // The applied revision cannot be loaded any more, as one from
                // before an upgrade: what is on the stable one is watched.
                None => applied.clear(),
            }
        }
        // A cluster that nothing was applied to has nothing to watch.
        if applied.is_empty()
            && self.applied.units(target).next().is_some()
            && let Some(stable) = self.stable.clone()
            && let Some(assign) = self
                .assign_message(session, target, "", &stable, true)
                .await
        {
            if let Some(server_message::Msg::Assign(a)) = &assign.msg {
                cluster = a.cluster.clone();
            }
            if !self.link.send(session, assign) {
                return false;
            }
            applied = stable;
        }
        let cluster = match cluster {
            Some(c) => c,
            None => {
                let reference =
                    crate::views::reference_revision(&self.store, &self.revisions).await;
                self.cluster_target(target, &record, &spec, reference.as_ref().map(|r| &r.fleet))
            }
        };
        let outside = matches!(self.cluster_driver(target), Driver::Outside(_));
        let mut watch = spec.watch;
        if outside {
            // Buckle's own agents know the usual intervals, and read for
            // themselves what the units ask.
            let usual = buckle_core::model::ClusterWatch::default();
            let drift = match self.revisions.load(&applied).await {
                Ok(revision) => {
                    let none = Arc::new(serde_json::Value::Null);
                    let ctx = crate::fleet::record_context(&record, &none, &revision.fleet);
                    let on = buckle_core::engine::selected_workloads(&revision, &ctx);
                    let asked = on.iter().map(|w| w.config.drift.as_ref());
                    buckle_core::model::DriftPolicy::soonest(usual.drift, asked)
                }
                Err(_) => usual.drift,
            };
            watch = Some(buckle_api::ClusterWatch {
                health_seconds: usual.health.as_secs(),
                drift_seconds: drift.as_secs().max(1),
            });
        }
        let seconds = |seconds: u64| prost_types::Duration {
            seconds: seconds as i64,
            nanos: 0,
        };
        let watch = watch.map(|w| pb::Watch {
            health: Some(seconds(w.health_seconds)),
            drift: Some(seconds(w.drift_seconds)),
        });
        let units = match outside {
            true => self.names_on(target),
            false => Vec::new(),
        };
        self.link.send(
            session,
            msg(server_message::Msg::Lease(pb::Lease {
                target: target.to_owned(),
                cluster: Some(cluster),
                applied_revision: applied,
                watch,
                drift_in: None,
                units,
            })),
        )
    }

    /// How an executor reaches cluster `target`: the revision's declaration
    /// (`declared`) wins over the stored record, which follows the
    /// reference revision.
    fn cluster_target(
        &self,
        target: &str,
        record: &crate::store::HostRecord,
        spec: &buckle_api::ClusterSpec,
        fleet: Option<&buckle_core::model::FleetConfig>,
    ) -> pb::ClusterTarget {
        let declared = fleet.and_then(|f| f.fleet.clusters.get(target));
        let bounds = self.bounds(target, fleet);
        let kind = declared
            .map(|d| d.kind.as_str())
            .unwrap_or(crate::targets::core_kind(&spec.kind).as_str())
            .to_owned();
        let api = declared
            .map(|d| d.api.clone())
            .unwrap_or_else(|| spec.api.clone())
            .unwrap_or_default();
        let identity = declared
            .map(|d| d.identity.to_string())
            .unwrap_or_else(|| spec.identity.clone());
        let mut paused_workloads: Vec<String> = self
            .paused
            .iter()
            .filter(|(t, _)| t == target)
            .map(|(_, unit)| unit.clone())
            .collect();
        paused_workloads.sort();
        let labels = match fleet {
            Some(fleet) => crate::fleet::effective_labels(record, fleet),
            None => record.effective_labels(),
        };
        pb::ClusterTarget {
            kind,
            api,
            identity,
            labels: labels.into_iter().collect(),
            fingerprint_key: self.secrets.fingerprint_key(target),
            namespaces: bounds.namespaces,
            excluded_namespaces: bounds.excluded,
            paused_workloads,
            name: target.to_owned(),
        }
    }

    /// The cluster `target` is a part of: the one a scoped target names
    /// (`fleet`'s declaration first, else the stored target's), else itself.
    fn family(&self, target: &str, fleet: &buckle_core::model::FleetConfig) -> String {
        match fleet.fleet.clusters.get(target) {
            Some(decl) => decl.cluster.clone(),
            None => self.clusters.get(target).and_then(|s| s.cluster.clone()),
        }
        .unwrap_or_else(|| target.to_owned())
    }

    /// The part of its cluster `target` may touch: `fleet`'s declaration of
    /// it and of the targets scoped to it, with the stored targets (those
    /// created through the API) beside them.
    fn bounds(
        &self,
        target: &str,
        fleet: Option<&buckle_core::model::FleetConfig>,
    ) -> buckle_core::model::Bounds {
        let mut bounds = fleet.map(|f| f.bounds(target)).unwrap_or_default();
        let declared = |name: &str| fleet.is_some_and(|f| f.fleet.clusters.contains_key(name));
        if !declared(target)
            && let Some(spec) = self.clusters.get(target)
        {
            bounds.namespaces = spec.scope.namespaces.clone();
        }
        for (name, spec) in &self.clusters {
            if spec.cluster.as_deref() == Some(target) && !declared(name) {
                bounds
                    .excluded
                    .extend(spec.scope.namespaces.iter().cloned());
            }
        }
        bounds.excluded.sort();
        bounds.excluded.dedup();
        bounds
    }
}

/// Whether `host` is an executor running inside a cluster (its agent
/// authenticated with the cluster's workload identity).
fn in_cluster_executor(
    host: &str,
    targets: &[(crate::store::HostRecord, Arc<serde_json::Value>)],
) -> bool {
    targets
        .iter()
        .any(|(h, _)| h.id == host && !h.has_machine())
}

fn short(s: &str) -> &str {
    &s[..s.len().min(8)]
}

/// What is stored as the host row's `result`.
#[derive(serde::Serialize)]
struct ResultView {
    revision: String,
    plan_digest: String,
    succeeded: bool,
    changes: u32,
    removals: u32,
    applied_revision: String,
    failed_module: String,
    rolled_back_modules: Vec<String>,
    not_started_modules: Vec<String>,
    error: String,
    failed_checks: Vec<String>,
    outcome: Option<serde_json::Value>,
}

/// The structured error of a failed ApplyResult: the agent's run-level
/// `error_detail`, else (an agent that sends none) the first failing
/// module's from the outcome, parsed this once.
fn error_view(e: &pb::ErrorDetail) -> buckle_api::ErrorView {
    buckle_api::ErrorView {
        kind: if e.kind == "system" {
            buckle_api::ErrorKind::System
        } else {
            buckle_api::ErrorKind::User
        },
        message: e.message.clone(),
        causes: e.causes.clone(),
        advice: e.advice.clone(),
    }
}

fn result_error_detail(result: &ApplyResult) -> Option<buckle_api::ErrorView> {
    if let Some(e) = &result.error_detail {
        return Some(error_view(e));
    }
    serde_json::from_slice::<buckle_core::engine::ApplyOutcome>(&result.outcome_json)
        .ok()
        .and_then(|o| crate::views::outcome_error(&o))
}

impl From<&ApplyResult> for ResultView {
    fn from(r: &ApplyResult) -> Self {
        Self {
            revision: r.revision.clone(),
            plan_digest: r.plan_digest.clone(),
            succeeded: r.succeeded,
            changes: r.changes,
            removals: r.removals,
            applied_revision: r.applied_revision.clone(),
            failed_module: r.failed_module.clone(),
            rolled_back_modules: r.rolled_back_modules.clone(),
            not_started_modules: r.not_started_modules.clone(),
            error: r.error.clone(),
            failed_checks: r.failed_checks.clone(),
            outcome: serde_json::from_slice(&r.outcome_json).ok(),
        }
    }
}

/// What is stored as the host row's `result` after a rollback the host ran
/// on its own: the failure that triggered it and the rollback's own result.
#[derive(serde::Serialize)]
struct RollbackView {
    kind: &'static str,
    from_revision: String,
    to_revision: String,
    modules: Vec<String>,
    reason: String,
    evidence: Vec<serde_json::Value>,
    succeeded: bool,
    rollback_error: String,
    rollback_outcome: Option<serde_json::Value>,
}

impl From<&LocalRollback> for RollbackView {
    fn from(r: &LocalRollback) -> Self {
        Self {
            kind: if r.modules.is_empty() {
                "local_rollback"
            } else {
                "module_rollback"
            },
            from_revision: r.from_revision.clone(),
            to_revision: r.to_revision.clone(),
            modules: r.modules.clone(),
            reason: r.reason.clone(),
            evidence: r.evidence.iter().map(health_result_json).collect(),
            succeeded: r.succeeded,
            rollback_error: r.rollback_error.clone(),
            rollback_outcome: serde_json::from_slice(&r.rollback_outcome_json).ok(),
        }
    }
}

fn health_result_json(x: &pb::HealthResult) -> serde_json::Value {
    serde_json::json!({
        "module": x.module,
        "check": x.check,
        "kind": x.kind,
        "required": x.required,
        "passed": x.passed,
        "unknown": x.unknown,
        "paused": x.paused,
        "reason": x.reason,
    })
}

/// What is stored as the host row's `health`.
#[derive(serde::Serialize)]
struct HealthView {
    scope: i32,
    results: Vec<serde_json::Value>,
}

impl From<&HealthReport> for HealthView {
    fn from(r: &HealthReport) -> Self {
        Self {
            scope: r.scope,
            results: r.results.iter().map(health_result_json).collect(),
        }
    }
}
