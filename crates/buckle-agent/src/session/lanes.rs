//! Lanes: one task per cluster target this agent speaks for, beside the
//! host's own worker (design: workload-centric rollouts, §07).
//!
//! The host lane drains the session's queue one operation at a time; a long
//! cluster apply there would block the host's drift pass and health checks,
//! and a host apply would block cluster work. So every cluster gets a lane
//! of its own: its own queue, credential (through the executor's cache),
//! watch and concurrency budget (the executor's per-plan cap). Lanes share
//! the session, the report sink and the revision store.
//!
//! A lane opens with the first targeted instruction for its cluster or with a
//! [`Instruction::Lease`],
//! which also starts the **watch**: health read when the cluster changes
//! (Nomad blocking queries, a Kubernetes watch stream) and every
//! [`WatchConfig::health`] regardless, the applied revision re-planned for
//! drift every [`WatchConfig::drift`], and the cluster's reachability
//! reported as it changes. A [`Instruction::Release`] (or the agent's
//! shutdown) ends the lane once the instruction it is running finishes.

use super::work::About;
use super::{Report, Shared};
use crate::cluster::{Access, Assignment, Job, Standing, TargetSpec, WatchEvent};
use crate::driver::{Checks, Cx, Planned};
use crate::transport::{Instruction, WatchConfig, WireCluster};
use buckle_core::health::HealthScope;
use buckle_core::plan::RevisionId;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

/// How long the lane waits after a change (or an instruction) before
/// reading health, so a burst of events is read once.
pub(super) const SETTLE: Duration = Duration::from_secs(2);

/// What a lane is asked to do.
pub(super) enum LaneOp {
    /// A targeted instruction (Assign, RequestPlan, Apply, Rollback,
    /// RunHealth, RunAction); `generation` is the session that asked, for
    /// instructions that are skipped once it ended.
    Instruction {
        instruction: Instruction,
        generation: Option<u64>,
    },
    /// The server leased (or re-leased) the cluster to this agent.
    Lease(LeaseTerms),
    /// The server took the lease away.
    Release { reason: String },
    /// An operator asked for a drift pass now: the whole cluster, or one
    /// workload's placement.
    CheckDrift { workload: Option<String> },
    /// End the stack run under way as soon as that leaves nothing half-done.
    Interrupt { reason: String },
}

/// What a lease says.
pub(super) struct LeaseTerms {
    pub cluster: Option<WireCluster>,
    pub applied: Option<RevisionId>,
    pub watch: WatchConfig,
    pub drift_in: Option<Duration>,
}

pub(super) struct LaneHandle {
    pub tx: mpsc::UnboundedSender<LaneOp>,
    /// Operations running, and instructions waiting to.
    pub busy: Arc<AtomicUsize>,
    pub queued: Arc<AtomicUsize>,
    pub task: tokio::task::JoinHandle<()>,
    /// The revision the target was last given, or else is on.
    pub revision: Option<RevisionId>,
}

/// The lanes of the targets this agent speaks for, by target: clusters, and
/// the Terraform stacks it runs ([`super::stacks`]).
#[derive(Default)]
pub(super) struct Lanes {
    lanes: Mutex<HashMap<String, LaneHandle>>,
}

impl std::fmt::Debug for Lanes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<String> = self
            .lanes
            .lock()
            .map(|l| l.keys().cloned().collect())
            .unwrap_or_default();
        f.debug_struct("Lanes").field("clusters", &names).finish()
    }
}

impl Lanes {
    /// Queues `op` on `target`'s lane, opening the lane when there is none
    /// (a Release for a cluster without a lane does nothing).
    pub(super) fn dispatch(&self, shared: &Arc<Shared>, target: &str, op: LaneOp) {
        let Ok(mut lanes) = self.lanes.lock() else {
            return;
        };
        // A lane that ended (released) is replaced by the next instruction.
        if lanes.get(target).is_some_and(|l| l.task.is_finished()) {
            lanes.remove(target);
        }
        if !lanes.contains_key(target) {
            if !matches!(op, LaneOp::Instruction { .. } | LaneOp::Lease(_)) {
                tracing::debug!(%target, "this agent does not speak for the target");
                return;
            }
            tracing::info!(%target, "opening a lane for the target");
            let lane = match buckle_core::stacks::of_target(target) {
                Some(stack) => super::stacks::Lane::open(shared.clone(), stack),
                None => Lane::open(shared.clone(), target),
            };
            lanes.insert(target.to_owned(), lane);
        }
        let Some(lane) = lanes.get_mut(target) else {
            return;
        };
        match &op {
            LaneOp::Instruction { instruction, .. } => {
                if let Instruction::Assign { revision, .. }
                | Instruction::RequestPlan { revision, .. }
                | Instruction::Apply { revision, .. } = instruction
                {
                    lane.revision = Some(revision.clone());
                }
                lane.queued.fetch_add(1, Ordering::SeqCst);
            }
            LaneOp::Lease(terms) if lane.revision.is_none() => {
                lane.revision = terms.applied.clone();
            }
            _ => {}
        }
        if lane.tx.send(op).is_err() {
            lane.queued.store(0, Ordering::SeqCst);
        }
    }

    /// The revision `target` was last given, where this agent speaks for it.
    pub(super) fn revision(&self, target: &str) -> Option<RevisionId> {
        self.lanes.lock().ok()?.get(target)?.revision.clone()
    }

    /// Whether any lane is running or holds an instruction.
    pub(super) fn busy(&self) -> bool {
        self.lanes
            .lock()
            .map(|l| {
                l.values().any(|lane| {
                    lane.busy.load(Ordering::SeqCst) > 0 || lane.queued.load(Ordering::SeqCst) > 0
                })
            })
            .unwrap_or(false)
    }

    /// Closes every lane's queue (each ends after the instruction it is
    /// running) and returns their tasks to wait for.
    pub(super) fn close(&self) -> Vec<tokio::task::JoinHandle<()>> {
        let Ok(mut lanes) = self.lanes.lock() else {
            return Vec::new();
        };
        lanes.drain().map(|(_, l)| l.task).collect()
    }
}

/// Whether `instruction` is a bake: health sampled until a window ends.
pub(super) fn is_bake(instruction: &Instruction) -> bool {
    matches!(
        instruction,
        Instruction::RunHealth {
            scope: HealthScope::Bake,
            until: Some(_),
            ..
        }
    )
}

/// Whether `instruction` for `target` may start: the agent is not stopping,
/// and the session that asked for it (`generation`) is the current one.
pub(super) fn may_start(
    shared: &Shared,
    target: &str,
    instruction: &Instruction,
    generation: Option<u64>,
) -> bool {
    if shared.stopping.load(Ordering::SeqCst) || shared.stop.is_cancelled() {
        tracing::info!(%target, "not starting an operation: the agent is stopping");
        return false;
    }
    if let Some(generation) = generation
        && generation != shared.generation.load(Ordering::SeqCst)
    {
        tracing::debug!(%target, instruction = ?std::mem::discriminant(instruction), "skipping an operation queued by a session that has ended");
        return false;
    }
    true
}

/// Takes one off a counter when dropped (an operation that ends or is
/// aborted).
pub(super) struct Decrement(pub Arc<AtomicUsize>);

impl Drop for Decrement {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A running watcher task.
struct Watcher {
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    /// The revision it watches, to restart it when the applied one moves.
    revision: Option<RevisionId>,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.task.abort();
    }
}

/// How soon a cluster that cannot take work is asked again, since units wait for
/// it.
const UNREADY: Duration = Duration::from_secs(10);

/// The watch a lease starts.
struct Watch {
    spec: Arc<TargetSpec>,
    applied: Option<RevisionId>,
    config: WatchConfig,
    events: mpsc::Receiver<WatchEvent>,
    events_tx: mpsc::Sender<WatchEvent>,
    watcher: Option<Watcher>,
    /// What was last reported; `None` before the first probe.
    reachable: Option<bool>,
    /// What the cluster last said of itself.
    standing: Standing,
    health_due: Instant,
    drift_due: Instant,
}

/// One cluster's lane.
///
/// The lane's own loop only routes: it takes the lease, runs the watch and
/// hands each instruction to the queue of the placement it concerns, so the
/// cluster's workloads plan, apply and bake side by side (the server already
/// orders them by their `needs` and its limits). One placement's
/// instructions keep their order; whole-cluster instructions (an older
/// server's cluster rows, a whole-cluster health read) run alone.
struct Lane {
    shared: Arc<Shared>,
    target: String,
    /// Operations running (bakes included), and instructions waiting to.
    busy: Arc<AtomicUsize>,
    queued: Arc<AtomicUsize>,
    watch: Option<Watch>,
    /// One queue per placement (`None`: the whole cluster).
    queues: HashMap<Option<String>, mpsc::UnboundedSender<Queued>>,
    /// Placement queues share it; the whole cluster's takes it alone.
    gate: Arc<tokio::sync::RwLock<()>>,
    /// The queues' tasks: each finishes the operation it runs when the lane
    /// closes, and starts no other.
    workers: tokio::task::JoinSet<()>,
    /// Bakes sample beside the queues (a bake samples one placement for its
    /// whole window, and holds nothing): aborted when the lane closes.
    bakes: tokio::task::JoinSet<()>,
    closing: Arc<AtomicBool>,
    done_tx: mpsc::UnboundedSender<Done>,
    done: mpsc::UnboundedReceiver<Done>,
}

/// An instruction waiting in a placement's queue.
struct Queued {
    instruction: Instruction,
    generation: Option<u64>,
}

/// What a finished operation tells the lane.
struct Done {
    /// The revision an Apply or Rollback left applied.
    applied: Option<RevisionId>,
}

impl Lane {
    fn open(shared: Arc<Shared>, target: &str) -> LaneHandle {
        let (tx, rx) = mpsc::unbounded_channel();
        let (done_tx, done) = mpsc::unbounded_channel();
        let busy = Arc::new(AtomicUsize::new(0));
        let queued = Arc::new(AtomicUsize::new(0));
        let lane = Lane {
            shared,
            target: target.to_owned(),
            busy: busy.clone(),
            queued: queued.clone(),
            watch: None,
            queues: HashMap::new(),
            gate: Arc::default(),
            workers: tokio::task::JoinSet::new(),
            bakes: tokio::task::JoinSet::new(),
            closing: Arc::default(),
            done_tx,
            done,
        };
        let span = tracing::info_span!("agent.lane", buckle.target = %target);
        let task = tokio::spawn(lane.run(rx).instrument(span));
        LaneHandle {
            tx,
            busy,
            queued,
            task,
            revision: None,
        }
    }

    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<LaneOp>) {
        loop {
            let watching = self.watch.is_some();
            let health_due = self
                .watch
                .as_ref()
                .map(|w| w.health_due)
                .unwrap_or_else(Instant::now);
            let drift_due = self
                .watch
                .as_ref()
                .map(|w| w.drift_due)
                .unwrap_or_else(Instant::now);
            tokio::select! {
                op = rx.recv() => match op {
                    None => break,
                    Some(LaneOp::Release { reason }) => {
                        tracing::info!(target = %self.target, %reason, "the lease ended; closing the lane");
                        break;
                    }
                    Some(LaneOp::Lease(terms)) => self.lease(terms).await,
                    Some(LaneOp::CheckDrift { workload }) => {
                        if self.watch.is_some() {
                            self.read_drift(workload.as_deref()).await;
                        } else {
                            tracing::warn!(target = %self.target, "not checking drift: the cluster is not leased to this agent");
                        }
                    }
                    Some(LaneOp::Instruction { instruction, generation }) => {
                        self.route(instruction, generation).await;
                    }
                    Some(LaneOp::Interrupt { .. }) => {}
                },
                Some(done) = self.done.recv() => self.after(done).await,
                event = async {
                    match self.watch.as_mut() {
                        Some(w) => w.events.recv().await,
                        None => None,
                    }
                }, if watching => match event {
                    Some(WatchEvent::Changed) => {
                        if let Some(w) = &mut self.watch {
                            w.health_due = w.health_due.min(Instant::now() + SETTLE);
                        }
                    }
                    Some(WatchEvent::Unreachable(error)) => self.set_reachable(false, Some(error)).await,
                    Some(WatchEvent::Reachable) => self.set_reachable(true, None).await,
                    // The watcher ended on its own; the timers still read.
                    None => {}
                },
                _ = tokio::time::sleep_until(health_due), if watching => self.read_health().await,
                // A drift pass plans the whole cluster: not while a
                // placement is changing it (each operation's end moves the
                // timer on again).
                _ = tokio::time::sleep_until(drift_due), if watching => {
                    if self.working() {
                        if let Some(w) = &mut self.watch {
                            w.drift_due = Instant::now() + SETTLE;
                        }
                    } else {
                        self.read_drift(None).await;
                    }
                }
                Some(_) = self.bakes.join_next(), if !self.bakes.is_empty() => {}
            }
        }
        self.watch = None;
        // What runs finishes; nothing queued starts.
        self.closing.store(true, Ordering::SeqCst);
        self.queues.clear();
        self.bakes.shutdown().await;
        while self.workers.join_next().await.is_some() {}
    }

    /// Whether a placement's operation (not a bake) is running or queued.
    fn working(&self) -> bool {
        let bakes = self.bakes.len();
        self.busy.load(Ordering::SeqCst) > bakes || self.queued.load(Ordering::SeqCst) > 0
    }

    /// Hands a targeted instruction to where it runs. An Assign only
    /// records a revision for the instruction after it, so it is taken in
    /// order here; a bake samples on its own; everything else waits in its
    /// placement's queue.
    async fn route(&mut self, instruction: Instruction, generation: Option<u64>) {
        if matches!(instruction, Instruction::Assign { .. }) {
            self.queued.fetch_sub(1, Ordering::SeqCst);
            if self.may_start(&instruction, generation) {
                self.shared
                    .target_op(self.target.clone(), instruction)
                    .await;
            }
            return;
        }
        if is_bake(&instruction) {
            self.queued.fetch_sub(1, Ordering::SeqCst);
            if self.may_start(&instruction, generation) {
                self.bake(instruction);
            }
            return;
        }
        let key = instruction.workload().map(str::to_owned);
        let queue = match self.queues.get(&key) {
            Some(q) if !q.is_closed() => q.clone(),
            _ => {
                let q = self.serve(key.clone());
                self.queues.insert(key, q.clone());
                q
            }
        };
        if queue
            .send(Queued {
                instruction,
                generation,
            })
            .is_err()
        {
            self.queued.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Whether `instruction` may start: the agent is not stopping, and the
    /// session that asked for it is still the current one.
    fn may_start(&self, instruction: &Instruction, generation: Option<u64>) -> bool {
        may_start(&self.shared, &self.target, instruction, generation)
    }

    /// Starts the queue of placement `workload` (`None`: the whole cluster).
    fn serve(&mut self, workload: Option<String>) -> mpsc::UnboundedSender<Queued> {
        let (tx, mut rx) = mpsc::unbounded_channel::<Queued>();
        let shared = self.shared.clone();
        let target = self.target.clone();
        let gate = self.gate.clone();
        let (busy, queued) = (self.busy.clone(), self.queued.clone());
        let closing = self.closing.clone();
        let done = self.done_tx.clone();
        let span = tracing::info_span!(
            "agent.queue",
            buckle.workload = workload.as_deref().unwrap_or("")
        );
        self.workers.spawn(
            async move {
                while let Some(Queued {
                    instruction,
                    generation,
                }) = rx.recv().await
                {
                    queued.fetch_sub(1, Ordering::SeqCst);
                    if closing.load(Ordering::SeqCst)
                        || !may_start(&shared, &target, &instruction, generation)
                    {
                        continue;
                    }
                    busy.fetch_add(1, Ordering::SeqCst);
                    let running = Decrement(busy.clone());
                    let applied = match workload {
                        Some(_) => {
                            let _turn = gate.read().await;
                            shared.target_op(target.clone(), instruction).await
                        }
                        None => {
                            let _turn = gate.write().await;
                            shared.target_op(target.clone(), instruction).await
                        }
                    };
                    drop(running);
                    let _ = done.send(Done { applied });
                }
            }
            .instrument(span),
        );
        tx
    }

    /// Follows up an operation that finished: a watch of the revision it
    /// left applied, its health read once it settles, and drift planned
    /// only after a quiet spell.
    async fn after(&mut self, done: Done) {
        let moved = match (&mut self.watch, done.applied) {
            (Some(w), Some(revision)) if w.applied.as_ref() != Some(&revision) => {
                w.applied = Some(revision);
                true
            }
            _ => false,
        };
        if moved {
            self.restart_watcher().await;
        }
        if let Some(w) = &mut self.watch {
            let now = Instant::now();
            w.health_due = now + SETTLE;
        }
        self.drift_later().await;
    }

    /// The next drift pass is a whole interval away.
    async fn drift_later(&mut self) {
        let applied = self.applied_assignment().await;
        if let Some(w) = &mut self.watch {
            let own = w.config.drift;
            let every = applied.map_or(own, |a| a.drift_every(own));
            w.drift_due = Instant::now() + every;
        }
    }

    /// Samples a bake beside the queues. It still ends when its window
    /// does, when the server moves past it (see [`super::bakes`]) or when
    /// the session ends; the placement's other instructions run meanwhile.
    fn bake(&mut self, instruction: Instruction) {
        let shared = self.shared.clone();
        let target = self.target.clone();
        let busy = self.busy.clone();
        let done = self.done_tx.clone();
        busy.fetch_add(1, Ordering::SeqCst);
        self.bakes.spawn(
            async move {
                let running = Decrement(busy);
                shared.target_op(target, instruction).await;
                drop(running);
                let _ = done.send(Done { applied: None });
            }
            .in_current_span(),
        );
    }

    /// Takes (or refreshes) the lease: the cluster's spec, applied
    /// revision and watch intervals, and a running watcher.
    async fn lease(&mut self, terms: LeaseTerms) {
        let spec = match terms.cluster.as_ref().map(super::targets::target_spec) {
            Some(Ok(spec)) => Some(Arc::new(spec)),
            Some(Err(err)) => {
                tracing::error!(target = %self.target, error = %err.description(), "the lease describes the cluster in a way this agent cannot use");
                return;
            }
            None => None,
        };
        let now = Instant::now();
        match &mut self.watch {
            Some(w) => {
                let restart = w.applied != terms.applied
                    || spec.as_ref().is_some_and(|s| {
                        s.identity != w.spec.identity
                            || s.api != w.spec.api
                            || s.kind != w.spec.kind
                    });
                if let Some(spec) = spec {
                    // What a suspended workload's checks say changes at once.
                    if spec.paused != w.spec.paused {
                        w.health_due = now;
                    }
                    w.spec = spec;
                }
                w.applied = terms.applied;
                w.config = terms.watch;
                if restart {
                    tracing::info!(target = %self.target, applied = ?w.applied.as_ref().map(|r| r.short()), "the lease changed; watching afresh");
                    w.health_due = now;
                    self.drift_later().await;
                    self.restart_watcher().await;
                }
            }
            None => {
                let Some(spec) = spec else {
                    tracing::error!(target = %self.target, "the lease does not describe the cluster; not watching it");
                    return;
                };
                tracing::info!(target = %self.target, applied = ?terms.applied.as_ref().map(|r| r.short()), health = ?terms.watch.health, drift = ?terms.watch.drift, "leased the cluster; watching it");
                let (events_tx, events) = mpsc::channel(64);
                self.watch = Some(Watch {
                    spec,
                    applied: terms.applied,
                    config: terms.watch,
                    events,
                    events_tx,
                    watcher: None,
                    reachable: None,
                    standing: Standing::default(),
                    health_due: now,
                    drift_due: now + terms.watch.drift,
                });
                self.drift_later().await;
                self.restart_watcher().await;
            }
        }
    }

    /// The assignment of the applied revision, which the watch reads with.
    async fn applied_assignment(&self) -> Option<Assignment> {
        let w = self.watch.as_ref()?;
        let revision = w.applied.as_ref()?;
        let data = self.shared.data.lock().await;
        match data.assignments.get(&self.target, revision) {
            Some(a) => Some(a.clone()),
            None => {
                tracing::warn!(target = %self.target, revision = %revision.short(), "the applied revision was not assigned to this agent; the server re-sends it with the lease");
                None
            }
        }
    }

    /// (Re)starts the watcher for the applied revision: the task that long
    /// polls Nomad or streams Kubernetes events and wakes the lane.
    async fn restart_watcher(&mut self) {
        let Some(a) = self.applied_assignment().await else {
            if let Some(w) = &mut self.watch {
                w.watcher = None;
            }
            return;
        };
        let Some(w) = &mut self.watch else { return };
        if w.watcher
            .as_ref()
            .is_some_and(|r| r.revision.as_ref() == Some(&a.revision.id))
        {
            return;
        }
        let cancel = CancellationToken::new();
        let tx = w.events_tx.clone();
        let kind = a.spec.kind;
        let driver = self.shared.clusters.of(kind).clone();
        let span = tracing::info_span!("agent.watch", buckle.target = %self.target, kind = ?kind);
        let task = tokio::spawn(
            {
                let cancel = cancel.clone();
                async move { driver.watch(&a, tx, cancel).await }
            }
            .instrument(span),
        );
        w.watcher = Some(Watcher {
            cancel,
            task,
            revision: w.applied.clone(),
        });
    }

    /// Reads the cluster's health (every applied workload's implicit
    /// checks) and reports it as a drift-scope health report, as a host
    /// agent's drift pass does; with nothing applied, probes the API.
    async fn read_health(&mut self) {
        let Some(w) = &mut self.watch else { return };
        w.health_due = Instant::now() + w.config.health;
        let applied = self.applied_assignment().await;
        if !self.read_standing(applied.as_ref()).await {
            return;
        }
        if let Some(a) = applied {
            let span = tracing::info_span!(parent: None, "agent.health", buckle.host = %self.shared.host_id, buckle.target = %self.target, buckle.revision = %a.revision.id.0, scope = ?HealthScope::Drift);
            self.shared.follow_session(&span);
            let revision = a.revision.id.clone();
            let driver = self.shared.clusters.of(a.spec.kind);
            let job = Job {
                assignment: a,
                unit: None,
            };
            let read = driver
                .check(&job, &Checks::all(HealthScope::Drift))
                .instrument(span)
                .await;
            match read {
                Ok(report) => {
                    self.set_reachable(true, None).await;
                    self.shared
                        .sink
                        .send(
                            Report::Health {
                                request_id: None,
                                revision: Some(revision),
                                report,
                            }
                            .about(Some(&self.target)),
                        )
                        .await;
                }
                Err(err) => {
                    tracing::warn!(target = %self.target, error = %err.description(), "the cluster's health could not be read");
                    self.unread(err.description()).await;
                }
            }
        }
    }

    /// Asks the cluster how it stands, and reports what is new; with a
    /// revision `applied`, once its health could be read too. Returns
    /// whether it answers.
    async fn read_standing(&mut self, applied: Option<&Assignment>) -> bool {
        let Some(w) = &self.watch else { return false };
        let spec = w.spec.clone();
        let secrets = match applied {
            Some(a) => Some(a.secrets.clone()),
            None => {
                let data = self.shared.data.lock().await;
                let latest = data.assignments.latest(&self.target);
                latest.map(|a| a.secrets.clone())
            }
        };
        let access = Access {
            target: &self.target,
            spec: &spec,
            revision: applied.map(|a| &a.revision.id),
            secrets: secrets.as_deref(),
        };
        let driver = self.shared.clusters.of(spec.kind);
        match driver.standing(access).await {
            Ok(standing) => {
                self.stands(standing);
                if applied.is_none() {
                    self.set_reachable(true, None).await;
                }
                true
            }
            Err(err) => {
                self.set_reachable(false, Some(err.description())).await;
                false
            }
        }
    }

    /// Records what the cluster said of itself. A change goes out with the
    /// next word that it answers.
    fn stands(&mut self, standing: Standing) {
        let Some(w) = &mut self.watch else { return };
        // What could not be read this time is as it was.
        let standing = Standing {
            machines: standing.machines.or_else(|| w.standing.machines.clone()),
            ..standing
        };
        if standing.waiting.is_some() {
            w.health_due = w.health_due.min(Instant::now() + UNREADY);
        }
        if w.standing != standing {
            if let Some(why) = &standing.waiting {
                tracing::warn!(target = %self.target, %why, "the cluster cannot take work");
            }
            w.standing = standing;
            w.reachable = w.reachable.filter(|answers| !answers);
        }
    }

    /// Plans the applied revision against the cluster (only `workload`'s
    /// objects and orphans, when named) and reports what differs
    /// (report-only: nothing is corrected). A whole-cluster pass restarts
    /// the drift timer.
    async fn read_drift(&mut self, workload: Option<&str>) {
        if workload.is_none() {
            self.drift_later().await;
        }
        let Some(a) = self.applied_assignment().await else {
            return;
        };
        let span = tracing::info_span!(parent: None, "agent.drift", buckle.host = %self.shared.host_id, buckle.target = %self.target, buckle.workload = workload.unwrap_or(""), buckle.revision = %a.revision.id.0, buckle.plan.digest = tracing::field::Empty);
        self.shared.follow_session(&span);
        let driver = self.shared.clusters.of(a.spec.kind);
        let about = About {
            target: self.target.clone(),
            unit: workload.map(str::to_owned),
        };
        let job = Job {
            assignment: a,
            unit: about.unit.clone(),
        };
        let planned = driver
            .plan(&job, &Cx::default())
            .instrument(span.clone())
            .await;
        match planned {
            Ok(planned) => {
                let plan = planned.into_plan();
                span.record("buckle.plan.digest", plan.digest.to_string().as_str());
                self.set_reachable(true, None).await;
                self.shared.report_drift(&about, plan).await;
            }
            Err(err) => {
                tracing::warn!(target = %self.target, error = %err.description(), "the cluster's drift pass could not plan");
                self.unread(err.description()).await;
            }
        }
    }

    /// What runs on the cluster could not be read, which one that cannot take
    /// work has said why already.
    async fn unread(&mut self, error: String) {
        let w = self.watch.as_ref();
        match w.is_some_and(|w| w.standing.waiting.is_some()) {
            true => self.set_reachable(true, None).await,
            false => self.set_reachable(false, Some(error)).await,
        }
    }

    /// Records whether the cluster answers and reports a change.
    async fn set_reachable(&mut self, reachable: bool, error: Option<String>) {
        let Some(w) = &mut self.watch else { return };
        if !reachable {
            w.health_due = w.health_due.min(Instant::now() + UNREADY);
        }
        if w.reachable == Some(reachable) {
            return;
        }
        w.reachable = Some(reachable);
        if reachable {
            tracing::info!(target = %self.target, "the cluster answers");
        } else {
            tracing::warn!(target = %self.target, error = error.as_deref().unwrap_or(""), "the cluster does not answer");
        }
        let standing = w.standing.clone();
        let status = Report::TargetStatus {
            reachable,
            error,
            standing,
        };
        let status = status.about(Some(&self.target));
        self.shared.sink.send(status).await;
    }
}
