//! Holds a driver to what every [`Driver`] promises. Each of ours runs
//! [`broken`] against a real or an in-memory system, beside its own tests; a
//! driver kept in memory here shows that it finds what it looks for.

use super::{Act, Checks, Cx, Driver, Planned};
use buckle_core::health::HealthScope;
use std::fmt::Debug;
use std::time::Duration;
use tokio::sync::mpsc;

/// The promises `driver` breaks with `job`, which has something to change,
/// has a check that then passes, and contains `secret`. `holds` reads the
/// whole of what the job changes in the system.
pub(crate) async fn broken<D: Driver + ?Sized>(
    driver: &D,
    job: &D::Job,
    secret: &str,
    holds: impl Fn() -> String,
) -> Vec<String> {
    let mut broken = Vec::new();
    if let Err(e) = walk(driver, job, secret, holds, &mut broken).await {
        broken.push(format!("a call failed: {}", e.description()));
    }
    broken
}

async fn walk<D: Driver + ?Sized>(
    driver: &D,
    job: &D::Job,
    secret: &str,
    holds: impl Fn() -> String,
    broken: &mut Vec<String>,
) -> buckle_core::Result<()> {
    let mut expect = |kept: bool, otherwise: &str| {
        if !kept {
            broken.push(otherwise.to_owned());
        }
    };
    let hides = |said: &dyn Debug| !format!("{said:?}").contains(secret);
    let applying = || Cx::apply(Some("rollout-1".into()), Default::default());

    let before = holds();
    let plan = driver.plan(job, &Cx::default()).await?.into_plan();
    let again = driver.plan(job, &Cx::default()).await?.into_plan();
    expect(!plan.is_empty(), "the job has nothing to change");
    expect(plan.digest == again.digest, "two plans differ");
    expect(hides(&plan), "a plan shows a secret");

    let unused = driver.plan(job, &applying()).await?;
    expect(
        unused.plan().digest == plan.digest,
        "a plan to apply is another plan",
    );
    driver.discard(unused).await;
    expect(holds() == before, "planning changed something");

    let (tx, mut rx) = mpsc::channel(1);
    let heard = tokio::spawn(async move {
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        events
    });
    let stop = heard.abort_handle();
    let cx = applying().reporting(tx);
    let planned = driver.plan(job, &cx).await?;
    let outcome = driver.apply(job, &planned, &cx).await?;
    drop((cx, planned));
    // Nothing is left to say, so this only takes long if it never ends.
    let heard = tokio::time::timeout(Duration::from_secs(5), heard).await;
    stop.abort();
    expect(heard.is_ok(), "an apply keeps its listener waiting");
    let why = outcome.error.as_deref().unwrap_or("it does not say why");
    expect(outcome.succeeded, &format!("the apply failed: {why}"));
    expect(outcome.changes > 0, "the apply says it changed nothing");
    expect(
        outcome.plan_digest == plan.digest,
        "the outcome is of another plan",
    );
    expect(holds() != before, "the apply changed nothing");
    if let Ok(Ok(events)) = heard {
        expect(!events.is_empty(), "the apply told nobody how it went");
        expect(hides(&events), "an apply shows a secret");
    }
    expect(hides(&outcome), "an outcome shows a secret");

    let rest = driver.plan(job, &Cx::default()).await?.into_plan();
    expect(
        rest.is_empty(),
        "an applied job still has something to change",
    );

    match driver.plan(job, &applying()).await {
        Ok(unused) => driver.discard(unused).await,
        Err(e) => expect(
            false,
            &format!("an apply keeps its lock: {}", e.description()),
        ),
    }

    let health = driver.check(job, &Checks::all(HealthScope::Bake)).await?;
    expect(!health.results.is_empty(), "a check checks nothing");
    expect(health.healthy(&[]), "an applied job is not healthy");
    expect(hides(&health), "a check shows a secret");

    let unknown = Act {
        unit: "nothing",
        action: "nowhere",
        instances: None,
    };
    let acted = driver.act(job, &unknown, &Cx::default()).await;
    expect(acted.is_err(), "an unknown action ran");
    Ok(())
}

mod tests {
    use super::*;
    use crate::testing::{health, plan_with_changes, succeeded};
    use async_trait::async_trait;
    use buckle_core::engine::{ApplyEvent, ApplyOutcome};
    use buckle_core::health::HealthReport;
    use buckle_core::plan::{Plan, RevisionId};
    use rstest::rstest;
    use std::sync::Mutex;

    const SECRET: &str = "hunter2-SENTINEL";

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Fault {
        None,
        PlansWrite,
        PlansWander,
        KeepsTheLock,
        KeepsTheLockOnceApplied,
        KeepsListenersWaiting,
        ChecksNothing,
        NeverDone,
        TellsSecrets,
    }

    /// Sets one value, under a lock.
    struct Memory {
        fault: Fault,
        value: Mutex<String>,
        locked: Mutex<bool>,
        plans: Mutex<usize>,
        events: Mutex<Option<mpsc::Sender<ApplyEvent>>>,
    }

    #[async_trait]
    impl Driver for Memory {
        type Job = String;
        type Planned = Plan;

        fn name(&self) -> &'static str {
            "memory"
        }

        async fn plan(&self, job: &String, cx: &Cx) -> buckle_core::Result<Plan> {
            if cx.applying && std::mem::replace(&mut *self.locked.lock().unwrap(), true) {
                return Err(buckle_core::error::user("It is locked.", &[]));
            }
            let mut plans = self.plans.lock().unwrap();
            *plans += 1;
            let mut value = self.value.lock().unwrap();
            let changes = match self.fault {
                Fault::PlansWander => *plans,
                _ if *value == *job => 0,
                _ => 1,
            };
            if self.fault == Fault::PlansWrite {
                value.push('.');
            }
            Ok(plan_with_changes(&RevisionId::new("r1"), changes))
        }

        async fn apply(
            &self,
            job: &String,
            planned: &Plan,
            cx: &Cx,
        ) -> buckle_core::Result<ApplyOutcome> {
            let message = match self.fault {
                Fault::TellsSecrets => format!("set {SECRET}"),
                _ => "set the value".to_owned(),
            };
            let told = ApplyEvent::RemovalRun {
                resource: "value".into(),
                summary: message,
            };
            let _ = cx.events.send(told).await;
            *self.value.lock().unwrap() = match self.fault {
                Fault::NeverDone => "halfway".into(),
                _ => job.clone(),
            };
            *self.locked.lock().unwrap() = self.fault == Fault::KeepsTheLockOnceApplied;
            if self.fault == Fault::KeepsListenersWaiting {
                *self.events.lock().unwrap() = Some(cx.events.clone());
            }
            Ok(succeeded(planned))
        }

        async fn discard(&self, _: Plan) {
            *self.locked.lock().unwrap() = self.fault == Fault::KeepsTheLock;
        }

        async fn check(&self, _: &String, c: &Checks<'_>) -> buckle_core::Result<HealthReport> {
            Ok(match self.fault {
                Fault::ChecksNothing => HealthReport {
                    scope: c.scope,
                    results: Vec::new(),
                },
                _ => health(c.scope, true),
            })
        }
    }

    #[rstest]
    #[case::keeps_them(Fault::None, &[])]
    #[case::plans_write(Fault::PlansWrite, &["planning changed something"])]
    #[case::keeps_the_lock(Fault::KeepsTheLock, &["a call failed: It is locked."])]
    #[case::keeps_the_lock_once_applied(
        Fault::KeepsTheLockOnceApplied,
        &["an apply keeps its lock: It is locked."]
    )]
    #[case::keeps_listeners_waiting(
        Fault::KeepsListenersWaiting,
        &["an apply keeps its listener waiting"]
    )]
    #[case::checks_nothing(Fault::ChecksNothing, &["a check checks nothing"])]
    #[case::tells_secrets(Fault::TellsSecrets, &["an apply shows a secret"])]
    #[case::is_never_done(Fault::NeverDone, &["an applied job still has something to change"])]
    #[case::plans_wander(Fault::PlansWander, &[
        "two plans differ",
        "a plan to apply is another plan",
        "the outcome is of another plan",
        "an applied job still has something to change",
    ])]
    #[tokio::test(start_paused = true)]
    async fn a_broken_promise_is_found(#[case] fault: Fault, #[case] found: &[&str]) {
        let memory = Memory {
            fault,
            value: Default::default(),
            locked: Default::default(),
            plans: Default::default(),
            events: Default::default(),
        };
        let holds = || memory.value.lock().unwrap().clone();
        let job = SECRET.to_owned();
        assert_eq!(broken(&memory, &job, SECRET, holds).await, found);
    }
}
