//! What the session does with any driver's target: plan, hold the plan
//! against its approval, apply it, run an action, sample the checks. One
//! way for all of them, each report naming the target, and the unit when
//! the work was for one alone.
//!
//! The host's own modules go through the same [`Driver`], but the session
//! keeps more around them (what is applied, the local rollback, reboots, runs
//! from the command line), so their flow is in [`super`].

use super::{Report, Shared, health_error_report};
use crate::driver::{Act, Approval, Checks, Cx, Driver, Planned};
use buckle_core::engine::ApplyOutcome;
use buckle_core::error::ErrorReport;
use buckle_core::health::{HealthReport, HealthScope};
use buckle_core::plan::{Plan, RevisionId};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// How often a bake checks a target again.
const BAKE_INTERVAL: Duration = Duration::from_secs(10);

/// The driver a piece of work is for and what its calls take, unless this
/// agent does not hold what that needs.
pub(super) type Ready<D> = buckle_core::Result<(Arc<D>, <D as Driver>::Job)>;

/// What a piece of work is about.
#[derive(Debug, Clone)]
pub(super) struct About {
    pub target: String,
    /// The one unit of the target the work is for; `None`: all of them.
    pub unit: Option<String>,
}

impl About {
    pub(super) fn target(target: impl Into<String>) -> Self {
        Self {
            target: target.into(),
            unit: None,
        }
    }

    fn unit(&self) -> &str {
        self.unit.as_deref().unwrap_or("")
    }

    pub(super) fn report(&self, report: Report) -> Report {
        report.about_placement(Some(&self.target), self.unit.as_deref())
    }
}

/// A request for health.
pub(super) struct Sampling {
    pub request_id: String,
    pub scope: HealthScope,
    /// Only these units (empty: all of the target's).
    pub units: Vec<String>,
    /// Keep checking until then.
    pub until: Option<chrono::DateTime<chrono::Utc>>,
    /// What is applied; `None`: nothing yet, so nothing to check.
    pub revision: Option<RevisionId>,
}

impl Shared {
    pub(super) async fn plan_failed(
        &self,
        about: &About,
        revision: RevisionId,
        error: &buckle_core::Error,
    ) {
        // The report has one line for it, and that a tool failed says little
        // without what it said.
        let error = ErrorReport::of(error).explained();
        tracing::error!(target = %about.target, unit = about.unit(), %error, "the target could not be planned");
        let failed = Report::PlanFailed {
            revision,
            error,
            target: Some(about.target.clone()),
        };
        self.sink.send(about.report(failed)).await;
    }

    /// Plans `job` and reports the plan.
    pub(super) async fn plan_with<D: Driver + ?Sized>(
        &self,
        about: &About,
        revision: RevisionId,
        ready: Ready<D>,
        cancel: CancellationToken,
    ) {
        let planned = match ready {
            Ok((driver, job)) => driver.plan(&job, &Cx::review(cancel)).await,
            Err(e) => Err(e),
        };
        match planned {
            Ok(planned) => {
                let plan = planned.into_plan();
                tracing::info!(target = %about.target, unit = about.unit(), digest = %plan.digest.short(), changes = plan.changes(), "planned the target");
                self.sink.send(about.report(Report::Plan(plan))).await;
            }
            Err(e) => self.plan_failed(about, revision, &e).await,
        }
    }

    /// Plans `job` afresh and applies that if it is what was approved.
    /// Returns the revision when it is now applied.
    pub(super) async fn apply_with<D: Driver + ?Sized>(
        &self,
        about: &About,
        revision: RevisionId,
        ready: Ready<D>,
        approval: Approval,
        cx: Cx,
    ) -> Option<RevisionId> {
        let planned = async {
            let (driver, job) = ready?;
            let planned = driver.plan(&job, &cx).await?;
            Ok((driver, job, planned))
        };
        let (driver, job, planned) = match planned.await {
            Ok(planned) => planned,
            Err(e) => {
                self.plan_failed(about, revision, &e).await;
                return None;
            }
        };
        let plan = planned.plan().clone();
        if let Err(approved) = approval.check(&plan, driver.approval_covers()) {
            tracing::warn!(target = %about.target, unit = about.unit(), %approved, fresh = %plan.digest, "refusing a stale plan");
            driver.discard(planned).await;
            let stale = Report::StalePlan {
                plan,
                approved_digest: approved.to_owned(),
            };
            self.sink.send(about.report(stale)).await;
            return None;
        }
        // Record what really runs when it is not the plan the server holds.
        if !approval.is_exactly(&plan) {
            self.sink
                .send(about.report(Report::Plan(plan.clone())))
                .await;
        }
        let started = Instant::now();
        let applied = self
            .following(
                about,
                &revision,
                plan.digest.to_string(),
                None,
                async |tx| driver.apply(&job, &planned, &cx.reporting(tx)).await,
            )
            .await;
        let outcome = match applied {
            Ok(outcome) => outcome,
            Err(e) => {
                driver.discard(planned).await;
                crate::driver::failed_outcome(&plan, &e, started)
            }
        };
        tracing::info!(driver = driver.name(), target = %about.target, unit = about.unit(), succeeded = outcome.succeeded, changes = outcome.changes, "the target's apply finished");
        let applied = outcome.succeeded.then(|| revision.clone());
        let report_id = self.next_report_id().await;
        let result = Report::ApplyResult {
            report_id,
            revision,
            outcome,
            applied_revision: applied.clone(),
        };
        self.send_durable(about.report(result)).await;
        applied
    }

    /// Runs `action` of a unit and reports it (durably).
    pub(super) async fn act_with<D: Driver + ?Sized>(
        &self,
        about: &About,
        revision: RevisionId,
        ready: Ready<D>,
        action_id: String,
        act: Act<'_>,
    ) {
        let (started, started_at) = (Instant::now(), chrono::Utc::now());
        let acted = match ready {
            Ok((driver, job)) => {
                self.following(
                    about,
                    &revision,
                    String::new(),
                    Some(&action_id),
                    async |tx| {
                        driver
                            .act(&job, &act, &Cx::default().reporting(tx))
                            .await
                            .map(|acted| acted.outcome)
                    },
                )
                .await
            }
            Err(e) => Err(e),
        };
        let outcome = acted.unwrap_or_else(|e| ApplyOutcome {
            started_at: Some(started_at),
            finished_at: Some(chrono::Utc::now()),
            ..crate::driver::action_failed(&e, started)
        });
        tracing::info!(target = %about.target, unit = about.unit(), succeeded = outcome.succeeded, changes = outcome.changes, "the target's action finished");
        let report_id = self.next_report_id().await;
        let result = Report::ActionResult(crate::transport::ActionRun {
            report_id,
            action_id,
            module: act.unit.to_owned(),
            action: act.action.to_owned(),
            revision,
            outcome,
        });
        self.send_durable(about.report(result)).await;
    }

    /// Runs `work`, passing on the events it sends as they happen; returns
    /// once the last of them is on its way.
    async fn following<T>(
        &self,
        about: &About,
        revision: &RevisionId,
        plan_digest: String,
        action_id: Option<&str>,
        work: impl AsyncFnOnce(mpsc::Sender<buckle_core::engine::ApplyEvent>) -> T,
    ) -> T {
        let (tx, rx) = mpsc::channel(256);
        let forwarder = tokio::spawn(crate::coalesce::forward_for(
            rx,
            self.sink.clone(),
            revision.clone(),
            plan_digest,
            self.options.event_spacing,
            crate::coalesce::EventScope {
                target: Some(about.target.clone()),
                workload: about.unit.clone(),
                action_id: action_id.map(str::to_owned),
                local: None,
            },
        ));
        let done = work(tx).await;
        let _ = forwarder.await;
        done
    }

    /// Checks `job`'s units once or, with [`Sampling::until`], every
    /// [`BAKE_INTERVAL`] until then.
    pub(super) async fn check_with<D: Driver + ?Sized>(
        &self,
        about: &About,
        sampling: Sampling,
        ready: impl AsyncFnOnce(&RevisionId) -> Ready<D>,
    ) {
        let Sampling {
            request_id,
            scope,
            units,
            until,
            revision,
        } = sampling;
        let send = async |report: HealthReport| {
            let health = Report::Health {
                request_id: Some(request_id.clone()),
                revision: revision.clone(),
                report,
            };
            self.sink.send(about.report(health)).await;
        };
        let Some(applied) = &revision else {
            let results = Vec::new();
            return send(HealthReport { scope, results }).await;
        };
        let (driver, job) = match ready(applied).await {
            Ok(ready) => ready,
            Err(e) => return send(health_error_report(scope, &e)).await,
        };
        let deadline = until.map(|until| {
            Instant::now()
                + (until - chrono::Utc::now())
                    .to_std()
                    .unwrap_or(Duration::ZERO)
        });
        let cancel = self
            .session_cancel
            .lock()
            .map(|t| t.clone())
            .unwrap_or_default();
        let superseded = match (scope, until) {
            (HealthScope::Bake, Some(_)) => {
                self.bakes
                    .token(Some(&about.target), about.unit.as_deref(), &request_id)
            }
            _ => CancellationToken::new(),
        };
        let checks = Checks {
            scope,
            units: (!units.is_empty()).then_some(&units),
        };
        loop {
            let report = driver.check(&job, &checks).await;
            send(report.unwrap_or_else(|e| health_error_report(scope, &e))).await;
            let Some(deadline) = deadline else { break };
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep_until((now + BAKE_INTERVAL).min(deadline)) => {}
                _ = cancel.cancelled() => break,
                _ = superseded.cancelled() => {
                    tracing::info!(target = %about.target, request = %request_id, "the server moved past this bake; ending it");
                    break;
                }
            }
        }
    }

    /// Reports what `plan`, of the applied revision, found to differ.
    /// Nothing is put back.
    pub(super) async fn report_drift(&self, about: &About, plan: Plan) {
        let drifted = !plan.is_empty();
        if drifted {
            tracing::warn!(target = %about.target, unit = about.unit(), changes = plan.changes(), removals = plan.removals.len(), "drift detected");
        }
        let drift = Report::Drift {
            revision: plan.revision.clone(),
            plan: drifted.then_some(plan),
            repaired: Vec::new(),
        };
        self.sink.send(about.report(drift)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::Checks;
    use crate::testing::{FakeHost, FakeUpdater, plan_with_changes};
    use crate::{Agent, AgentConfig, AgentOptions};
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Locks to plan, and then cannot reach its system.
    #[derive(Default)]
    struct Away {
        locked: AtomicBool,
    }

    #[async_trait]
    impl Driver for Away {
        type Job = ();
        type Planned = Plan;

        fn name(&self) -> &'static str {
            "away"
        }

        async fn plan(&self, (): &(), _: &Cx) -> buckle_core::Result<Plan> {
            self.locked.store(true, Ordering::SeqCst);
            Ok(plan_with_changes(&RevisionId::new("r1"), 1))
        }

        async fn apply(&self, (): &(), _: &Plan, _: &Cx) -> buckle_core::Result<ApplyOutcome> {
            Err(buckle_core::error::system("The system is away.", &[]))
        }

        async fn discard(&self, _: Plan) {
            self.locked.store(false, Ordering::SeqCst);
        }

        async fn check(&self, (): &(), _: &Checks<'_>) -> buckle_core::Result<HealthReport> {
            unreachable!("nothing was applied")
        }
    }

    #[tokio::test]
    async fn an_apply_that_was_not_attempted_fails_and_gives_its_plan_up() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config: AgentConfig = serde_yaml::from_str(&format!(
            "server: http://localhost\nhost_id: h\nstate_dir: {:?}\ntls: {{ insecure_plaintext: true }}\n",
            dir.path().join("state")
        ))
        .expect("config");
        let agent = Agent::new(
            config,
            Arc::new(crate::transport::local::LocalTransport::new(dir.path())),
            FakeHost::new(),
            Arc::new(FakeUpdater::default()),
            AgentOptions::default(),
        )
        .expect("agent");
        let (tx, mut reports) = mpsc::channel(8);
        agent.shared.sink.attach(tx);

        let away = Arc::new(Away::default());
        let revision = RevisionId::new("r1");
        let applied = agent
            .shared
            .apply_with(
                &About::target("box"),
                revision,
                Ok((away.clone(), ())),
                Approval::default(),
                Cx::apply(None, Default::default()),
            )
            .await;

        assert_eq!(applied, None);
        assert!(!away.locked.load(Ordering::SeqCst), "the lock is kept");
        let mut said = String::new();
        while let Ok(report) = reports.try_recv() {
            said += &format!("{report:?}");
        }
        assert!(said.contains("The system is away."), "{said}");
    }
}
