//! What the agent asks of the systems it changes.
//!
//! A [`Driver`] turns units (modules, workloads, stacks) into changes of one
//! kind of system. The session asks it for a plan, holds that against what
//! was approved, applies it and samples its checks: in one way for clusters
//! and stacks (`session::work`), while the host's own modules keep a flow of
//! their own around the same calls. Moving a stack's state by hand goes past
//! its driver.
//!
//! * [`host`]: the machine the agent runs on, through the engine.
//! * [`crate::cluster`]: Nomad and Kubernetes clusters.
//! * [`terraform`]: Terraform stacks, through OpenTofu.
//!
//! What every driver promises:
//!
//! * [`Driver::plan`] changes nothing, and plans the same thing the same way
//!   twice: the digest of its plan is what gets approved.
//! * [`Driver::apply`] does what the plan it is given says and nothing else.
//!   The caller plans afresh and compares before it applies.
//! * Once an apply is done, planning again finds nothing to change.
//! * Neither returns a secret's value.
//!
//! [`promises`] holds a driver to them; each of the four runs it.

pub mod host;
#[cfg(test)]
pub(crate) mod promises;
pub mod terraform;

use async_trait::async_trait;
use buckle_core::engine::task_actions::Instances;
use buckle_core::engine::{ApplyEvent, ApplyOutcome};
use buckle_core::facts::Facts;
use buckle_core::health::{HealthReport, HealthScope};
use buckle_core::model::Traits;
use buckle_core::plan::Plan;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// One kind of system Buckle changes.
#[async_trait]
pub trait Driver: Send + Sync + 'static {
    /// Which units of which revision, on which target.
    type Job: Send + Sync;
    /// A plan, with what it takes to apply exactly that.
    type Planned: Planned;

    /// What errors and logs call the driver.
    fn name(&self) -> &'static str;

    /// What the server does differently for it.
    fn traits(&self) -> Traits {
        let ours = self.name().parse::<buckle_core::model::Driver>();
        ours.map(|driver| driver.traits()).unwrap_or_default()
    }

    /// How much of a plan its approval covers.
    fn approval_covers(&self) -> Covers {
        match self.traits().exact_approval {
            true => Covers::Everything,
            false => Covers::Intent,
        }
    }

    /// What applying `job` now would change.
    ///
    /// With [`Cx::run`] the plan is about to be applied, and the server holds
    /// the unit's lock for that run, where the driver has one.
    async fn plan(&self, job: &Self::Job, cx: &Cx) -> buckle_core::Result<Self::Planned>;

    /// Carries out `planned`. A change that fails is part of the outcome; an
    /// error means that nothing was attempted.
    async fn apply(
        &self,
        job: &Self::Job,
        planned: &Self::Planned,
        cx: &Cx,
    ) -> buckle_core::Result<ApplyOutcome>;

    /// Runs the health checks of `job`'s units.
    async fn check(
        &self,
        job: &Self::Job,
        checks: &Checks<'_>,
    ) -> buckle_core::Result<HealthReport>;

    /// Runs an operator's action, such as a restart. Records nothing.
    async fn act(&self, _job: &Self::Job, act: &Act<'_>, _cx: &Cx) -> buckle_core::Result<Acted> {
        Err(buckle_core::error::user(
            format!(
                "{} has no action '{}': the {} driver runs none.",
                act.unit,
                act.action,
                self.name()
            ),
            &["Pick an action from the unit's page."],
        ))
    }
}

/// What [`Driver::plan`] returns.
pub trait Planned: Send + Sync {
    fn plan(&self) -> &Plan;
    fn into_plan(self) -> Plan;
}

/// For a driver that applies from the plan alone.
impl Planned for Plan {
    fn plan(&self) -> &Plan {
        self
    }

    fn into_plan(self) -> Plan {
        self
    }
}

/// How much of a plan an approval covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Covers {
    /// What is created, changed and removed ([`Plan::intent_digest`]): a
    /// file's text may still change under it.
    Intent,
    /// All of it, each value included.
    Everything,
}

/// How a call goes about its work.
#[derive(Debug, Clone)]
pub struct Cx {
    /// Where an apply or an action says how far it is. Nothing fails when
    /// nobody listens. Drop every clone before the call returns: whoever
    /// listens waits for the last one.
    pub events: mpsc::Sender<ApplyEvent>,
    /// Ends the work, where the driver can, as soon as that leaves nothing
    /// half-done.
    pub cancel: CancellationToken,
    /// The run that an Apply began: what is planned gets applied if it is
    /// what was approved. `None` when it is only looked at.
    pub run: Option<String>,
    /// The rollout the work is for, if any.
    pub rollout: Option<String>,
}

impl Default for Cx {
    fn default() -> Self {
        Self {
            events: mpsc::channel(1).0,
            cancel: CancellationToken::new(),
            run: None,
            rollout: None,
        }
    }
}

impl Cx {
    /// For a plan that is only looked at.
    pub fn review(cancel: CancellationToken) -> Self {
        Self {
            cancel,
            ..Self::default()
        }
    }

    /// For a plan that is about to be applied, and then its apply.
    pub fn apply(run: Option<String>, rollout: Option<String>, cancel: CancellationToken) -> Self {
        Self {
            run,
            rollout,
            ..Self::review(cancel)
        }
    }

    /// The same, telling `events` how it goes.
    pub fn reporting(self, events: mpsc::Sender<ApplyEvent>) -> Self {
        Self { events, ..self }
    }
}

/// Which checks to run.
#[derive(Debug, Clone, Copy)]
pub struct Checks<'a> {
    pub scope: HealthScope,
    /// Only these units'; `None`: every unit of the job.
    pub units: Option<&'a [String]>,
}

impl Checks<'_> {
    /// Every unit's.
    pub fn all(scope: HealthScope) -> Self {
        Self { scope, units: None }
    }
}

/// An operator's action on a unit.
#[derive(Debug, Clone, Copy)]
pub struct Act<'a> {
    pub unit: &'a str,
    pub action: &'a str,
    /// For an action inside running instances: in one of them or in all;
    /// `None`: as the action is declared.
    pub instances: Option<Instances>,
}

/// How an action went.
#[derive(Debug)]
pub struct Acted {
    pub outcome: ApplyOutcome,
    /// The host's facts as of the action, where it read them.
    pub facts: Option<Facts>,
}

impl From<ApplyOutcome> for Acted {
    fn from(outcome: ApplyOutcome) -> Self {
        Self {
            outcome,
            facts: None,
        }
    }
}

/// What was approved, as the server names it. With neither digest an
/// operator forced the apply, or it is a rollback: anything goes.
#[derive(Debug, Clone, Default)]
pub struct Approval {
    /// The approved plan's intent digest (none when an operator forces it).
    pub intent: Option<String>,
    /// The approved plan's full digest.
    pub plan: Option<String>,
}

impl Approval {
    /// Whether `plan` may be applied; if not, the digest that was approved.
    pub fn check(&self, plan: &Plan, covers: Covers) -> Result<(), &str> {
        let (approved, fresh) = match (covers, &self.intent, &self.plan) {
            (Covers::Intent, Some(intent), _) => (intent, plan.intent_digest()),
            (_, _, Some(full)) => (full, plan.digest.clone()),
            // Only an intent was approved, where that is not enough.
            (Covers::Everything, Some(intent), None) => return Err(intent),
            (_, None, None) => return Ok(()),
        };
        match crate::bundle::digests_match(approved, fresh.as_str()) {
            true => Ok(()),
            false => Err(approved),
        }
    }

    /// Whether the server holds exactly `plan`, so that it need not be told
    /// what is about to run.
    pub fn is_exactly(&self, plan: &Plan) -> bool {
        self.plan
            .as_deref()
            .is_some_and(|d| crate::bundle::digests_match(d, plan.digest.as_str()))
    }
}

pub(crate) fn failed_outcome(
    plan: &Plan,
    error: &buckle_core::Error,
    started: Instant,
) -> ApplyOutcome {
    ApplyOutcome {
        plan_digest: plan.digest.clone(),
        succeeded: false,
        changes: 0,
        removals: 0,
        duration_ms: started.elapsed().as_millis() as u64,
        module_results: Vec::new(),
        failed_module: None,
        rolled_back_modules: Vec::new(),
        not_started: plan.modules.iter().map(|m| m.module.clone()).collect(),
        health: None,
        error: Some(error.description()),
        error_detail: Some(buckle_core::error::ErrorReport::of(error)),
        removals_run: Vec::new(),
        started_at: None,
        finished_at: None,
        reboot: None,
        cut: false,
    }
}

/// The outcome of an action that failed before it ran.
pub(crate) fn action_failed(error: &buckle_core::Error, started: Instant) -> ApplyOutcome {
    ApplyOutcome {
        plan_digest: buckle_core::Digest::of(b""),
        not_started: Vec::new(),
        ..failed_outcome(
            &Plan::new(
                buckle_core::plan::RevisionId::new(""),
                "",
                vec![],
                vec![],
                vec![],
            ),
            error,
            started,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::plan_with_changes;
    use buckle_core::plan::RevisionId;
    use rstest::rstest;

    /// What was approved: the plan at hand, another one, or nothing.
    #[derive(Clone, Copy)]
    enum Was {
        This,
        Other,
        Absent,
    }
    use Was::*;

    #[rstest]
    #[case::the_intent_is_enough(Covers::Intent, This, Other, true)]
    #[case::another_intent(Covers::Intent, Other, This, false)]
    #[case::an_older_server_sends_the_plan_alone(Covers::Intent, Absent, This, true)]
    #[case::and_it_must_match(Covers::Intent, Absent, Other, false)]
    #[case::every_value_counts(Covers::Everything, This, Other, false)]
    #[case::whatever_the_intent(Covers::Everything, Other, This, true)]
    #[case::an_intent_alone_is_not_enough(Covers::Everything, This, Absent, false)]
    #[case::forced(Covers::Intent, Absent, Absent, true)]
    #[case::forced_where_every_value_counts(Covers::Everything, Absent, Absent, true)]
    fn a_plan_is_applied_only_as_approved(
        #[case] covers: Covers,
        #[case] intent: Was,
        #[case] full: Was,
        #[case] allowed: bool,
    ) {
        let plan = plan_with_changes(&RevisionId::new("r1"), 1);
        let digest = |was: Was, this: String| match was {
            This => Some(this),
            Other => Some("sha256:00".to_owned()),
            Absent => None,
        };
        let approval = Approval {
            intent: digest(intent, plan.intent_digest().to_string()),
            plan: digest(full, plan.digest.to_string()),
        };
        assert_eq!(approval.check(&plan, covers).is_ok(), allowed);
    }
}
