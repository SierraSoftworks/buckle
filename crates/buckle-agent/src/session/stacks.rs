//! The Terraform stacks this agent runs: a lane each, beside those of the
//! clusters it speaks for ([`super::lanes`]).
//!
//! A stack's work runs one at a time: OpenTofu plans or applies it, or its
//! checks run. Only a bake goes on beside the rest. While the stack is leased
//! to this agent, the lane also reads its checks and looks for drift by
//! itself; it reports drift, and corrects none.
//!
//! An apply can take long and must not be cut off, since what it created is
//! only in the state it has yet to save. So where a run has to end early (the
//! server says so, or the agent stops), OpenTofu is interrupted: it finishes
//! the resources in hand and saves its state.

use super::lanes::{Decrement, LaneHandle, LaneOp, LeaseTerms, SETTLE, is_bake, may_start};
use super::{Report, RunContext, Shared, failed_outcome};
use crate::cluster::Assignments;
use crate::stacks::{Left, RunState, StackOperation, StackRun};
use crate::transport::grpc::set_parent_from_traceparent;
use crate::transport::{Instruction, WatchConfig};
use buckle_core::engine::{ApplyOutcome, ModuleStatus, Revision};
use buckle_core::health::{HealthReport, HealthScope};
use buckle_core::plan::{Plan, RevisionId};
use buckle_core::secrets::{Secret, SecretStore};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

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

/// A run of OpenTofu that has begun.
struct Opened {
    session: buckle_tofu::Session,
    state: Arc<RunState>,
    destroy: bool,
}

/// What reading a stack's health takes.
pub(super) struct Checks {
    stack: String,
    revision: Arc<Revision>,
    ctx: RunContext,
}

/// The secret state is encrypted with, among those the server sent.
pub(super) fn state_key(rev: &Revision, secrets: &SecretStore) -> buckle_core::Result<Secret> {
    let key = rev.state_key().and_then(|name| secrets.get(name)).cloned();
    key.ok_or_else(|| {
        buckle_core::error::user(
            "The server did not send the secret that the state of stacks is encrypted with.",
            &["Check that the secret `fleet.stacks.state_key` names has a value on the server, and that its `hosts` select this host."],
        )
    })
}

impl Shared {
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
        let instruction = match work {
            Work::Asked { instruction, .. } => *instruction,
            Work::Health => {
                self.watch_stack_health(target, &stack, applied?).await;
                return None;
            }
            Work::Drift => {
                self.stack_drift(&target, &stack, applied?, interrupt).await;
                return None;
            }
        };
        match instruction {
            Instruction::Assign {
                revision,
                tree_digest,
                destroy,
                ..
            } => {
                self.assign_stack(target, revision, tree_digest, destroy)
                    .await;
                None
            }
            Instruction::RequestPlan { revision, .. } => {
                let span = tracing::info_span!(
                    "agent.plan",
                    buckle.host = %self.host_id,
                    buckle.stack = %stack,
                    buckle.revision = %revision.0,
                );
                self.plan_stack(&target, &stack, revision, interrupt)
                    .instrument(span)
                    .await;
                None
            }
            Instruction::Apply {
                revision,
                plan_digest,
                rollout_id,
                phase,
                traceparent,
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
                self.apply_stack(&target, &stack, revision, plan_digest, interrupt)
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
                self.target_health(target, None, request_id, scope, Vec::new(), until, revision)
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

    async fn assign_stack(
        &self,
        target: String,
        revision: RevisionId,
        tree_digest: Option<String>,
        destroy: bool,
    ) {
        {
            let mut data = self.data.lock().await;
            let held = data.stacks.entry(target.clone()).or_default();
            held.retain(|(id, _)| *id != revision);
            held.push((revision.clone(), destroy));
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
            Err(e) => self.stack_failed(&target, revision, &e).await,
        }
    }

    async fn stack_failed(&self, target: &str, revision: RevisionId, e: &buckle_core::Error) {
        let error = buckle_core::error::ErrorReport::of(e).explained();
        tracing::error!(%target, %error, "the stack could not be planned");
        let failed = Report::PlanFailed {
            revision,
            error,
            target: Some(target.to_owned()),
        };
        self.sink.send(failed.about(Some(target))).await;
    }

    /// Begins a run: its secrets and, for an apply, the stack's lock come
    /// from the server, and OpenTofu is made ready.
    async fn open_stack(
        &self,
        stack: &str,
        revision: &RevisionId,
        operation: StackOperation,
        cancel: CancellationToken,
    ) -> buckle_core::Result<Opened> {
        // What can fail here does so before the lock is taken.
        let tofu = buckle_tofu::Tofu::find().await?;
        let rev = self.ensure_revision(revision, None).await?;
        let loaded = rev.stack(stack).ok_or_else(|| {
            buckle_core::error::system(
                format!("Revision {} has no stack {stack}.", rev.id.short()),
                &["Please report this."],
            )
        })?;
        let destroy = {
            let data = self.data.lock().await;
            let held = data.stacks.get(&buckle_core::stacks::target(stack));
            held.is_some_and(|held| held.contains(&(revision.clone(), true)))
        };
        let run = StackRun {
            stack: stack.to_owned(),
            revision: revision.clone(),
            run_id: format!("run-{:016x}", rand::random::<u64>()),
        };
        let (secrets, state) = self.stacks.open(run, operation, false, "").await?;
        let opened = async {
            let secrets = Arc::new(self.import_secrets(&secrets));
            let settings = buckle_tofu::Settings {
                tofu,
                state_key: state_key(&rev, &secrets)?,
                secrets: secrets.clone(),
                state: state.clone(),
                base: self.stacks.workspace()?,
                cancel,
            };
            let inputs = loaded.inputs(&rev, secrets)?;
            buckle_tofu::Session::open(settings, loaded, rev.id.clone(), &inputs).await
        }
        .await;
        match opened {
            Ok(session) => Ok(Opened {
                session,
                state,
                destroy,
            }),
            Err(e) => {
                if let Err(e) = state.close().await {
                    tracing::warn!(buckle.stack = %stack, error = %e.description(), "a stack run that did not begin is still open");
                }
                Err(e)
            }
        }
    }

    async fn fresh_plan(
        &self,
        stack: &str,
        revision: &RevisionId,
        interrupt: CancellationToken,
    ) -> buckle_core::Result<Plan> {
        let _turn = self.gate.read().await;
        let opened = self
            .open_stack(stack, revision, StackOperation::Plan, interrupt)
            .await?;
        Ok(opened.session.plan(opened.destroy).await?.plan)
    }

    async fn plan_stack(
        &self,
        target: &str,
        stack: &str,
        revision: RevisionId,
        interrupt: CancellationToken,
    ) {
        match self.fresh_plan(stack, &revision, interrupt).await {
            Ok(plan) => {
                tracing::info!(%target, digest = %plan.digest.short(), changes = plan.changes(), "planned the stack");
                self.sink.send(Report::Plan(plan).about(Some(target))).await;
            }
            Err(e) => self.stack_failed(target, revision, &e).await,
        }
    }

    /// Plans the stack's applied revision and reports what differs.
    async fn stack_drift(
        &self,
        target: &str,
        stack: &str,
        revision: RevisionId,
        interrupt: CancellationToken,
    ) {
        let span = tracing::info_span!(parent: None, "agent.drift", buckle.host = %self.host_id, buckle.stack = %stack, buckle.revision = %revision.0);
        self.follow_session(&span);
        match self
            .fresh_plan(stack, &revision, interrupt)
            .instrument(span)
            .await
        {
            Ok(plan) => {
                let drifted = !plan.is_empty();
                if drifted {
                    tracing::warn!(%target, changes = plan.changes(), "stack drift detected");
                }
                let drift = Report::Drift {
                    revision,
                    plan: drifted.then_some(plan),
                    corrected: false,
                };
                self.sink.send(drift.about(Some(target))).await;
            }
            Err(e) => {
                tracing::warn!(%target, error = %e.description(), "the stack's drift check could not plan");
            }
        }
    }

    /// Plans the stack afresh, under its lock, and applies that if it is what
    /// was approved: `approved` is the plan's full digest, which covers every
    /// attribute; without one, an operator forced the apply.
    async fn apply_stack(
        &self,
        target: &str,
        stack: &str,
        revision: RevisionId,
        approved: Option<String>,
        interrupt: CancellationToken,
    ) -> Option<RevisionId> {
        let _turn = self.gate.read().await;
        let started = Instant::now();
        let started_at = chrono::Utc::now();
        let opened = self
            .open_stack(stack, &revision, StackOperation::Apply, interrupt)
            .await;
        let Opened {
            session,
            state,
            destroy,
        } = match opened {
            Ok(opened) => opened,
            Err(e) => {
                self.stack_failed(target, revision, &e).await;
                return None;
            }
        };
        let give_up = async || {
            if let Err(e) = state.close().await {
                tracing::warn!(%target, error = %e.description(), "the stack is still locked");
            }
        };
        let planned = match session.plan(destroy).await {
            Ok(planned) => planned,
            Err(e) => {
                give_up().await;
                self.stack_failed(target, revision, &e).await;
                return None;
            }
        };
        let plan = &planned.plan;
        match approved {
            Some(approved) if !crate::bundle::digests_match(&approved, plan.digest.as_str()) => {
                give_up().await;
                tracing::warn!(%target, %approved, fresh = %plan.digest, "refusing a stale stack plan");
                let stale = Report::StalePlan {
                    plan: planned.plan,
                    approved_digest: approved,
                };
                self.sink.send(stale.about(Some(target))).await;
                return None;
            }
            Some(_) => {}
            // Record what really runs.
            None => {
                let report = Report::Plan(plan.clone()).about(Some(target));
                self.sink.send(report).await;
            }
        }

        let (tx, rx) = mpsc::channel(256);
        let forwarder = tokio::spawn(crate::coalesce::forward_for(
            rx,
            self.sink.clone(),
            revision.clone(),
            plan.digest.to_string(),
            self.options.event_spacing,
            crate::coalesce::EventScope {
                target: Some(target.to_owned()),
                ..Default::default()
            },
        ));
        let applied = session.apply(&planned, &tx).await;
        drop(tx);
        let _ = forwarder.await;
        state.leave(Left {
            outputs: applied.outputs,
            resources: applied.resources,
        });
        // Before the result: whatever waits for the stack reads its outputs.
        let closed = state.close().await;
        let error = applied.error.or(closed.err());
        let mut outcome = ApplyOutcome {
            succeeded: true,
            changes: applied.outcome.changes,
            not_started: Vec::new(),
            error: None,
            error_detail: None,
            started_at: Some(started_at),
            finished_at: Some(chrono::Utc::now()),
            module_results: vec![applied.outcome],
            ..failed_outcome(plan, &buckle_core::error::system("", &[]), started)
        };
        if let Some(e) = error {
            outcome.succeeded = false;
            outcome.failed_module = Some(stack.to_owned());
            outcome.error = Some(e.description());
            outcome.error_detail = Some(buckle_core::error::ErrorReport::of(&e));
            for module in &mut outcome.module_results {
                module.status = ModuleStatus::Failed;
            }
        }
        tracing::info!(%target, succeeded = outcome.succeeded, changes = outcome.changes, "stack apply finished");
        let applied = outcome.succeeded.then(|| revision.clone());
        let report_id = self.next_report_id().await;
        let result = Report::ApplyResult {
            report_id,
            revision,
            outcome,
            applied_revision: applied.clone(),
        };
        self.send_durable(result.about(Some(target))).await;
        applied
    }

    /// Makes ready to read the checks of `stack` at `revision`: they may read
    /// its secrets and the outputs it is given.
    pub(super) async fn checked_stack(
        &self,
        stack: &str,
        revision: &RevisionId,
    ) -> buckle_core::Result<Checks> {
        let rev = self.ensure_revision(revision, None).await?;
        let checks = rev
            .stack(stack)
            .is_some_and(|s| !s.config.health.is_empty());
        let mut ctx = self.context(revision, None, Vec::new(), false).await;
        if checks {
            let run = StackRun {
                stack: stack.to_owned(),
                revision: revision.clone(),
                run_id: format!("run-{:016x}", rand::random::<u64>()),
            };
            let (secrets, _) = self
                .stacks
                .open(run, StackOperation::Plan, false, "")
                .await?;
            ctx.secrets = Arc::new(self.import_secrets(&secrets));
        }
        Ok(Checks {
            stack: stack.to_owned(),
            revision: rev,
            ctx,
        })
    }

    pub(super) async fn read_stack_health(
        &self,
        checks: &Checks,
        scope: HealthScope,
    ) -> buckle_core::Result<HealthReport> {
        let (revision, ctx) = (checks.revision.clone(), &checks.ctx);
        let report = self
            .runner
            .stack_health(revision, ctx, &checks.stack, scope)
            .await?;
        Ok(super::scrub_health(&ctx.secrets, report))
    }

    async fn watch_stack_health(&self, target: String, stack: &str, revision: RevisionId) {
        // Most stacks have no checks, and then there is nothing to say.
        let rev = self.ensure_revision(&revision, None).await;
        if rev.is_ok_and(|r| r.stack(stack).is_some_and(|s| s.config.health.is_empty())) {
            return;
        }
        let read = async {
            let checks = self.checked_stack(stack, &revision).await?;
            self.read_stack_health(&checks, HealthScope::Drift).await
        }
        .await;
        let report = read.unwrap_or_else(|e| super::health_error_report(HealthScope::Drift, &e));
        let health = Report::Health {
            request_id: None,
            revision: Some(revision),
            report,
        };
        self.sink.send(health.about(Some(&target))).await;
    }
}
