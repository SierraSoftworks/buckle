//! The Terraform stacks this agent runs: a lane each, beside those of the
//! clusters it speaks for ([`super::lanes`]).
//!
//! A stack's work runs one at a time: OpenTofu plans or applies it, or its
//! checks run. Only a bake goes on beside the rest. While the stack is leased
//! to this agent, the lane also reads its checks and looks for drift by
//! itself; it reports drift, and corrects none.

use super::lanes::{Decrement, LaneHandle, LaneOp, LeaseTerms, SETTLE, is_bake, may_start};
use super::work::{About, Ready, Sampling};
use super::{Report, Shared};
use crate::cluster::Assignments;
use crate::driver::terraform::{self, Terraform};
use crate::driver::{Approval, Checks, Cx, Driver, Planned, host};
use crate::stacks::Cut;
use crate::transport::grpc::set_parent_from_traceparent;
use crate::transport::{DurableReport, Instruction, WatchConfig};
use buckle_core::health::HealthScope;
use buckle_core::plan::RevisionId;
use buckle_core::secrets::SecretStore;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

/// How often states that the server could not take are offered again.
const AGAIN: Duration = Duration::from_secs(30);

/// One piece of a stack's work.
enum Work {
    Asked {
        instruction: Box<Instruction>,
        /// The session that asked, where the answer is for it alone.
        generation: Option<u64>,
    },
    Health,
    Drift,
}

/// What the server gave this host of a stack, with the work it is for.
#[derive(Clone)]
pub(super) struct Given {
    pub revision: RevisionId,
    /// It is there to remove the stack.
    destroy: bool,
    secrets: Arc<SecretStore>,
}

struct Watch {
    applied: Option<RevisionId>,
    config: WatchConfig,
    health_due: Instant,
    drift_due: Instant,
}

/// One stack's lane.
pub(super) struct Lane {
    shared: Arc<Shared>,
    /// `stack:NAME`.
    target: String,
    busy: Arc<AtomicUsize>,
    queued: Arc<AtomicUsize>,
    waiting: VecDeque<Work>,
    /// What runs now. It yields the revision an apply left applied.
    running: tokio::task::JoinSet<Option<RevisionId>>,
    bakes: tokio::task::JoinSet<()>,
    /// Interrupts what runs now.
    interrupt: CancellationToken,
    watch: Option<Watch>,
}

impl Lane {
    pub(super) fn open(shared: Arc<Shared>, stack: &str) -> LaneHandle {
        let (tx, rx) = mpsc::unbounded_channel();
        let (busy, queued) = (Arc::<AtomicUsize>::default(), Arc::<AtomicUsize>::default());
        let lane = Lane {
            shared,
            target: buckle_core::stacks::target(stack),
            busy: busy.clone(),
            queued: queued.clone(),
            waiting: VecDeque::new(),
            running: tokio::task::JoinSet::new(),
            bakes: tokio::task::JoinSet::new(),
            interrupt: CancellationToken::new(),
            watch: None,
        };
        let span = tracing::info_span!("agent.lane", buckle.stack = %stack);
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
            if self.running.is_empty() {
                self.start_next();
            }
            let leased = self.watch.as_ref().is_some_and(|w| w.applied.is_some());
            let due = |at: fn(&Watch) -> Instant| self.watch.as_ref().map_or_else(Instant::now, at);
            let (health_due, drift_due) = (due(|w| w.health_due), due(|w| w.drift_due));
            tokio::select! {
                op = rx.recv() => match op {
                    None => {
                        self.interrupt.cancel();
                        break;
                    }
                    Some(LaneOp::Release { reason }) => {
                        tracing::info!(target = %self.target, %reason, "the lease ended; closing the lane");
                        break;
                    }
                    Some(LaneOp::Interrupt { reason }) => {
                        tracing::warn!(target = %self.target, %reason, "interrupting the stack's run");
                        self.interrupt.cancel();
                    }
                    Some(LaneOp::Lease(terms)) => self.lease(terms),
                    Some(LaneOp::CheckDrift { .. }) => self.waiting.push_back(Work::Drift),
                    Some(LaneOp::Instruction { instruction, generation }) => {
                        let instruction = Box::new(instruction);
                        self.waiting.push_back(Work::Asked { instruction, generation });
                    }
                },
                Some(done) = self.running.join_next(), if !self.running.is_empty() => {
                    if let (Ok(Some(applied)), Some(w)) = (done, &mut self.watch) {
                        let now = Instant::now();
                        w.applied = Some(applied);
                        w.health_due = now + SETTLE;
                        w.drift_due = now + w.config.drift;
                    }
                }
                Some(_) = self.bakes.join_next(), if !self.bakes.is_empty() => {}
                _ = tokio::time::sleep_until(health_due), if leased => {
                    if let Some(w) = &mut self.watch {
                        w.health_due = Instant::now() + w.config.health;
                    }
                    self.waiting.push_back(Work::Health);
                }
                _ = tokio::time::sleep_until(drift_due), if leased => {
                    if let Some(w) = &mut self.watch {
                        w.drift_due = Instant::now() + w.config.drift;
                    }
                    self.waiting.push_back(Work::Drift);
                }
            }
        }
        // What runs finishes; nothing waiting starts.
        self.bakes.shutdown().await;
        while self.running.join_next().await.is_some() {}
    }

    fn start_next(&mut self) {
        while let Some(work) = self.waiting.pop_front() {
            if let Work::Asked {
                instruction,
                generation,
            } = &work
            {
                self.queued.fetch_sub(1, Ordering::SeqCst);
                if !may_start(&self.shared, &self.target, instruction, *generation) {
                    continue;
                }
            }
            let bake = matches!(&work, Work::Asked { instruction, .. } if is_bake(instruction));
            let interrupt = CancellationToken::new();
            let shared = self.shared.clone();
            let target = self.target.clone();
            let applied = self.watch.as_ref().and_then(|w| w.applied.clone());
            self.busy.fetch_add(1, Ordering::SeqCst);
            let running = Decrement(self.busy.clone());
            let run = {
                let interrupt = interrupt.clone();
                async move {
                    let _running = running;
                    shared.stack_work(target, work, applied, interrupt).await
                }
                .in_current_span()
            };
            if bake {
                self.bakes.spawn(async move { drop(run.await) });
                continue;
            }
            self.interrupt = interrupt;
            self.running.spawn(run);
            return;
        }
    }

    fn lease(&mut self, terms: LeaseTerms) {
        let now = Instant::now();
        let drift_due = now + terms.drift_in.unwrap_or(terms.watch.drift);
        let health_due = match &self.watch {
            Some(w) if w.applied == terms.applied => w.health_due,
            _ => now,
        };
        self.watch = Some(Watch {
            applied: terms.applied,
            config: terms.watch,
            health_due,
            drift_due,
        });
    }
}

impl Shared {
    /// Hands over the states of runs that an earlier agent left behind, and
    /// then says that those are over, for as long as the session lasts.
    pub(super) async fn finish_stack_runs(&self) {
        let session = self.session_cancel.lock().map(|t| t.clone());
        let session = session.unwrap_or_default();
        loop {
            let recovered = self.stacks.recover().await;
            for cut in recovered.cut {
                self.stack_run_was_cut(cut).await;
            }
            if !recovered.again {
                return;
            }
            tokio::select! {
                _ = tokio::time::sleep(AGAIN) => {}
                _ = session.cancelled() => return,
            }
        }
    }

    /// Reports an apply that an earlier agent did not see through: as that
    /// agent found it, or else as failed.
    async fn stack_run_was_cut(&self, Cut { run, refused }: Cut) {
        let kept = {
            let data = self.data.lock().await;
            let mut reports = data.agent.unacked_reports.iter();
            reports
                .find(|r| r.run() == Some(&run.run_id))
                .and_then(DurableReport::to_report)
        };
        if let Some(kept) = kept {
            self.sink.send(kept).await;
            return;
        }
        let what = format!("The agent ended while it applied the stack {}.", run.stack);
        let error = match refused {
            Some(refused) => buckle_core::error::wrap_system(
                refused,
                what,
                &[
                    "The state it saved is kept on the runner, under `stacks/refused` in the agent's state directory. Compare it with the stack's own before applying again.",
                ],
            ),
            None => buckle_core::error::system(
                what,
                &[
                    "Look before you try again: what OpenTofu made in its last moments may be missing from the stack's state, and another apply would make that a second time. Import it or remove it first, and then unlock the stack if it is still locked.",
                ],
            ),
        };
        let report_id = self.next_report_id().await;
        let result = Report::ApplyResult {
            report_id,
            revision: run.revision,
            outcome: buckle_core::engine::ApplyOutcome {
                cut: true,
                ..crate::driver::action_failed(&error, Instant::now())
            },
            applied_revision: None,
        };
        let about = About::target(buckle_core::stacks::target(&run.stack));
        let result = about.report(result.of_run(Some(&run.run_id)));
        self.send_durable(result).await;
    }

    /// Runs one piece of a stack's work; `applied` is the revision the watch
    /// looks at. Returns the revision an apply left applied.
    async fn stack_work(
        &self,
        target: String,
        work: Work,
        applied: Option<RevisionId>,
        interrupt: CancellationToken,
    ) -> Option<RevisionId> {
        let stack = buckle_core::stacks::of_target(&target)
            .unwrap_or(&target)
            .to_owned();
        let about = About::target(target.clone());
        let instruction = match work {
            Work::Asked { instruction, .. } => *instruction,
            Work::Health => {
                self.watch_stack_health(&about, &stack, applied?).await;
                return None;
            }
            Work::Drift => {
                let _turn = self.gate.read().await;
                self.stack_drift(&about, &stack, applied?, interrupt).await;
                return None;
            }
        };
        match instruction {
            Instruction::Assign {
                revision,
                tree_digest,
                destroy,
                secrets,
                ..
            } => {
                let given = Given {
                    revision,
                    destroy,
                    secrets: Arc::new(super::import_secrets(&secrets, &self.install_key)),
                };
                self.assign_stack(target, given, tree_digest).await;
                None
            }
            Instruction::RequestPlan { revision, .. } => {
                let span = tracing::info_span!(
                    "agent.plan",
                    buckle.host = %self.host_id,
                    buckle.stack = %stack,
                    buckle.revision = %revision.0,
                );
                async {
                    let _turn = self.gate.read().await;
                    let ready = self.stack_job(&stack, &revision).await;
                    self.plan_with(&about, revision, ready, interrupt).await;
                }
                .instrument(span)
                .await;
                None
            }
            Instruction::Apply {
                revision,
                plan_digest,
                approval_digest,
                rollout_id,
                phase,
                traceparent,
                run,
                ..
            } => {
                let span = tracing::info_span!(
                    "agent.apply",
                    buckle.host = %self.host_id,
                    buckle.stack = %stack,
                    buckle.revision = %revision.0,
                    buckle.rollout = rollout_id.as_deref().unwrap_or(""),
                    buckle.phase = phase.as_deref().unwrap_or(""),
                );
                set_parent_from_traceparent(&span, traceparent.as_deref());
                let approval = Approval {
                    intent: approval_digest,
                    plan: plan_digest,
                };
                async {
                    let _turn = self.gate.read().await;
                    let ready = self.stack_job(&stack, &revision).await;
                    let cx = Cx::apply(run, rollout_id, interrupt);
                    self.apply_with(&about, revision, ready, approval, cx).await
                }
                .instrument(span)
                .await
            }
            Instruction::RunHealth {
                request_id,
                scope,
                until,
                traceparent,
                revision,
                ..
            } => {
                let span = tracing::info_span!(
                    "agent.health",
                    buckle.host = %self.host_id,
                    buckle.stack = %stack,
                    scope = ?scope,
                    request = %request_id
                );
                set_parent_from_traceparent(&span, traceparent.as_deref());
                let sampling = Sampling {
                    request_id,
                    scope,
                    units: Vec::new(),
                    until,
                    revision,
                };
                let ready = async |revision: &RevisionId| self.stack_job(&stack, revision).await;
                self.check_with(&about, sampling, ready)
                    .instrument(span)
                    .await;
                None
            }
            other => {
                tracing::warn!(%target, instruction = ?std::mem::discriminant(&other), "a stack cannot do what the server asked");
                None
            }
        }
    }

    async fn assign_stack(&self, target: String, given: Given, tree_digest: Option<String>) {
        let revision = given.revision.clone();
        {
            let mut data = self.data.lock().await;
            let held = data.stacks.entry(target.clone()).or_default();
            held.retain(|g| g.revision != revision);
            held.push(given);
            if held.len() > Assignments::KEEP {
                held.remove(0);
            }
        }
        match self
            .ensure_revision(&revision, tree_digest.as_deref())
            .await
        {
            Ok(_) => {
                tracing::info!(%target, revision = %revision.short(), "stack revision assigned")
            }
            Err(e) => {
                let about = About::target(target);
                self.plan_failed(&about, revision, &e, None).await;
            }
        }
    }

    /// What the driver's calls about `stack` at `revision` take.
    async fn stack_job(&self, stack: &str, revision: &RevisionId) -> Ready<Terraform> {
        let rev = self.ensure_revision(revision, None).await?;
        let given = {
            let data = self.data.lock().await;
            let held = data.stacks.get(&buckle_core::stacks::target(stack));
            held.and_then(|held| held.iter().find(|g| g.revision == *revision).cloned())
        };
        let given = given.ok_or_else(|| {
            buckle_core::error::system(
                format!(
                    "This agent holds no assignment of {} for the stack {stack}.",
                    revision.short()
                ),
                &["The server sends one before each request; it re-sends both after a reconnect."],
            )
        })?;
        let host = host::Job {
            revision: rev,
            ctx: self.context(revision, None, Vec::new(), false).await,
        };
        let job = terraform::Job::new(stack, given.destroy, host, given.secrets);
        Ok((self.terraform.clone(), job))
    }

    /// Plans the stack's applied revision and reports what differs.
    async fn stack_drift(
        &self,
        about: &About,
        stack: &str,
        revision: RevisionId,
        interrupt: CancellationToken,
    ) {
        let span = tracing::info_span!(parent: None, "agent.drift", buckle.host = %self.host_id, buckle.stack = %stack, buckle.revision = %revision.0);
        self.follow_session(&span);
        let planned = async {
            let (driver, job) = self.stack_job(stack, &revision).await?;
            driver.plan(&job, &Cx::review(interrupt)).await
        }
        .instrument(span)
        .await;
        match planned {
            Ok(planned) => self.report_drift(about, planned.into_plan()).await,
            Err(e) => {
                tracing::warn!(target = %about.target, error = %e.description(), "the stack's drift check could not plan");
            }
        }
    }

    async fn watch_stack_health(&self, about: &About, stack: &str, revision: RevisionId) {
        // Most stacks have no checks, and then there is nothing to say.
        let rev = self.ensure_revision(&revision, None).await;
        if rev.is_ok_and(|r| r.stack(stack).is_some_and(|s| s.config.health.is_empty())) {
            return;
        }
        let read = async {
            let (driver, job) = self.stack_job(stack, &revision).await?;
            driver.check(&job, &Checks::all(HealthScope::Drift)).await
        }
        .await;
        let report = read.unwrap_or_else(|e| super::health_error_report(HealthScope::Drift, &e));
        let health = Report::Health {
            request_id: None,
            revision: Some(revision),
            report,
        };
        self.sink.send(about.report(health)).await;
    }
}
