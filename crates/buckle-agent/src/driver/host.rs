//! The machine the agent runs on. [`EngineHost`] drives
//! [`buckle_core::engine::Engine`]; tests use the scripted
//! [`crate::testing::FakeHost`].

use super::{Act, Acted, Checks, Cx, Driver, Planned};
use async_trait::async_trait;
use buckle_core::engine::{ApplyOutcome, Engine, Inputs, Revision};
use buckle_core::facts::Facts;
use buckle_core::health::{HealthReport, HealthScope};
use buckle_core::plan::Plan;
use buckle_core::secrets::SecretStore;
use buckle_core::selectors::{HostIdentity, Labels, Vars};
use buckle_core::state::StateStore;
use buckle_core::system::System;
use std::sync::Arc;

/// Per-run inputs the agent supplies alongside a revision.
#[derive(Debug, Clone, Default)]
pub struct RunContext {
    /// The host identity with its seed labels.
    pub host: HostIdentity,
    /// Effective labels from the server, overlaid on the seed labels.
    pub server_labels: Labels,
    /// Secrets scoped to this host for the revision.
    pub secrets: Arc<SecretStore>,
    /// The facts collected so far (providers refresh per TTL).
    pub facts: Facts,
    /// Restrict the plan to tasks matching this filt-rs selector.
    pub select: Option<String>,
    /// Checks waived for this run (`module/check`).
    pub waived_checks: Vec<String>,
    /// The operator forced the run despite a failing baseline.
    pub force: bool,
    /// The cached stable revision the engine re-applies module by module when
    /// a module fails (design §04). `None` disables module-scoped rollback.
    pub stable_revision: Option<Arc<Revision>>,
    /// Agent-local var overrides from `agent.yaml`, the last vars layer (design §03).
    pub vars: Vars,
    /// A drift pass: plan (and correct) in drift mode, never running
    /// removals (an unattended pass must not remove on an uncertain
    /// selection; held modules are listed in `plan.held`).
    pub drift: bool,
    /// Cluster credentials for `command.run` `identity`.
    pub clusters: Option<Arc<dyn buckle_core::task::ClusterCredentials>>,
    /// The modules an operator suspended on this host: every run leaves
    /// them alone.
    pub paused: Vec<String>,
    /// Resumed modules a drift pass brings to the applied revision.
    pub catch_up: Vec<String>,
}

/// One run on the host: the modules of a revision that it selects.
#[derive(Debug, Clone)]
pub struct Job {
    pub revision: Arc<Revision>,
    pub ctx: RunContext,
}

/// A plan for the host, and the facts it was made with (providers refresh
/// theirs as they expire).
#[derive(Debug, Clone)]
pub struct HostPlan {
    pub plan: Plan,
    pub facts: Facts,
}

impl Planned for HostPlan {
    fn plan(&self) -> &Plan {
        &self.plan
    }

    fn into_plan(self) -> Plan {
        self.plan
    }
}

/// The driver of the machine the agent runs on. Beyond its modules the
/// session needs the machine itself: what it is, and its reboots. It asks
/// for every plan as for one that is only looked at: the agent does one thing
/// at a time to its machine, so there is no lock to take.
#[async_trait]
pub trait Host: Driver<Job = Job, Planned = HostPlan> {
    /// Collects (or refreshes, per TTL) the facts about this host.
    async fn facts(&self, previous: &Facts) -> buckle_core::Result<Facts>;

    /// Runs the health checks of a Terraform stack from this host.
    async fn stack_health(
        &self,
        _job: &Job,
        stack: &str,
        _scope: HealthScope,
    ) -> buckle_core::Result<HealthReport> {
        Err(buckle_core::error::system(
            format!("This agent cannot check the stack {stack}."),
            &["Upgrade the agent."],
        ))
    }

    /// The identity of the current boot, when the host exposes one.
    async fn boot_id(&self) -> Option<String> {
        None
    }

    /// Reboots the host, as a run asked for. Returns once the reboot has been
    /// started (the agent is normally stopped shortly after).
    async fn reboot(&self) -> buckle_core::Result<()> {
        Err(buckle_core::error::user(
            "This agent cannot reboot the host.",
            &["Reboot the host by hand."],
        ))
    }
}

/// The production driver: [`Engine`] against the real host.
pub struct EngineHost {
    system: Arc<dyn System>,
    state: Arc<dyn StateStore>,
    parallelism: usize,
    scratch_dir: Option<std::path::PathBuf>,
}

impl EngineHost {
    /// A driver over `system`, persisting resources in `state`.
    pub fn new(system: Arc<dyn System>, state: Arc<dyn StateStore>) -> Self {
        Self {
            system,
            state,
            parallelism: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1),
            scratch_dir: None,
        }
    }

    /// The directory planning may write to (`<state_dir>/tmp`); every other
    /// write in plan mode is refused by the engine's plan guard.
    pub fn with_scratch_dir(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        self.scratch_dir = Some(dir.into());
        self
    }

    fn inputs(&self, job: &Job) -> buckle_core::Result<Inputs> {
        let Job { revision, ctx } = job;
        let select = match &ctx.select {
            Some(text) => Some(buckle_core::Filter::new(text.clone()).map_err(|e| {
                buckle_core::error::wrap_user(
                    e,
                    format!("The task selector '{text}' is not a valid filt-rs expression."),
                    &["Check the selector sent with the plan request, e.g. 'task.tags contains \"network\"'."],
                )
            })?),
            None => None,
        };
        let mut inputs = Inputs::new(
            revision.clone(),
            ctx.host.clone(),
            self.system.clone(),
            ctx.secrets.clone(),
            self.state.clone(),
        );
        if let Some(dir) = &self.scratch_dir {
            inputs = inputs.with_scratch_dir(dir.clone());
        }
        Ok(inputs
            .with_server_labels(ctx.server_labels.clone())
            .with_facts(ctx.facts.clone())
            .with_select(select)
            .with_waived_checks(ctx.waived_checks.clone())
            .with_parallelism(self.parallelism)
            .with_stable_revision(ctx.stable_revision.clone())
            .with_agent_vars(ctx.vars.clone())
            .with_drift(ctx.drift)
            .with_clusters(ctx.clusters.clone())
            .with_paused(ctx.paused.iter().cloned())
            .with_catch_up(ctx.catch_up.iter().cloned())
            .with_removals(!ctx.drift))
    }
}

#[async_trait]
impl Driver for EngineHost {
    type Job = Job;
    type Planned = HostPlan;

    fn name(&self) -> &'static str {
        "host"
    }

    async fn plan(&self, job: &Job, _cx: &Cx) -> buckle_core::Result<HostPlan> {
        let inputs = self.inputs(job)?;
        let (plan, facts) = match job.ctx.drift {
            true => Engine::drift(&inputs).await?,
            false => Engine::plan(&inputs).await?,
        };
        Ok(HostPlan { plan, facts })
    }

    /// The engine plans once more as it starts, and refuses with
    /// [`buckle_core::engine::StalePlan`] if the host changed since.
    async fn apply(
        &self,
        job: &Job,
        planned: &HostPlan,
        cx: &Cx,
    ) -> buckle_core::Result<ApplyOutcome> {
        Engine::apply(&self.inputs(job)?, &planned.plan, cx.events.clone()).await
    }

    async fn check(&self, job: &Job, checks: &Checks<'_>) -> buckle_core::Result<HealthReport> {
        Engine::health(&self.inputs(job)?, checks.scope, checks.units).await
    }

    async fn act(&self, job: &Job, act: &Act<'_>, cx: &Cx) -> buckle_core::Result<Acted> {
        let inputs = self.inputs(job)?;
        let started = tokio::time::Instant::now();
        let (plan, facts) = Engine::plan_action(&inputs, act.unit, act.action).await?;
        let ran = Engine::run_action(&inputs, act.unit, act.action, &plan, cx.events.clone()).await;
        let outcome = ran.unwrap_or_else(|err| {
            tracing::error!(error = %err.description(), "the action failed");
            super::failed_outcome(&plan, &err, started)
        });
        Ok(Acted {
            outcome,
            facts: Some(facts),
        })
    }
}

#[async_trait]
impl Host for EngineHost {
    async fn facts(&self, previous: &Facts) -> buckle_core::Result<Facts> {
        let cx = buckle_core::task::Cx {
            mode: buckle_core::task::Mode::Plan,
            system: self.system.clone(),
            host: Arc::new(buckle_core::selectors::HostContext::default()),
            templater: Arc::new(buckle_core::template::Templater::new()),
            source: Arc::new(buckle_core::task::DirSource::new(std::env::temp_dir())),
            module: String::new(),
            secrets: Arc::new(SecretStore::new()),
            waived_checks: Arc::new(Vec::new()),
            previous: None,
            clusters: None,
            progress: Default::default(),
        };
        let mut facts = previous.clone();
        if facts.tree.is_null() {
            facts = Facts::new();
        }
        for error in buckle_core::facts::collect(&cx, &mut facts, None, false).await {
            tracing::debug!(provider = %error.provider, error = %error.message, "fact provider failed");
        }
        Ok(facts)
    }

    async fn stack_health(
        &self,
        job: &Job,
        stack: &str,
        scope: HealthScope,
    ) -> buckle_core::Result<HealthReport> {
        Engine::stack_health(&self.inputs(job)?, stack, scope).await
    }

    async fn boot_id(&self) -> Option<String> {
        buckle_core::reboot::boot_id(self.system.as_ref()).await
    }

    async fn reboot(&self) -> buckle_core::Result<()> {
        buckle_core::reboot::reboot(self.system.as_ref()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // The task kinds register themselves.
    use buckle_std as _;

    #[test]
    fn drift_runs_never_remove_and_planning_may_only_write_the_scratch_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("buckle.yaml"), "version: 2\n").expect("write");
        let revision = Arc::new(
            buckle_core::engine::loader::load_dir(
                dir.path(),
                buckle_core::plan::RevisionId::new("r"),
            )
            .expect("loads"),
        );
        let host = EngineHost::new(
            Arc::new(buckle_core::system::RealSystem::new()),
            Arc::new(buckle_core::state::MemoryStateStore::default()),
        )
        .with_scratch_dir(dir.path().join("tmp"));
        let drift = host
            .inputs(&Job {
                revision: revision.clone(),
                ctx: RunContext {
                    drift: true,
                    ..Default::default()
                },
            })
            .expect("inputs");
        assert!(drift.drift);
        assert!(!drift.removals, "drift correction never removes");
        assert_eq!(drift.scratch_dirs, vec![dir.path().join("tmp")]);
        let assigned = host
            .inputs(&Job {
                revision,
                ctx: RunContext::default(),
            })
            .expect("inputs");
        assert!(!assigned.drift);
        assert!(assigned.removals);
        assert_eq!(assigned.scratch_dirs, vec![dir.path().join("tmp")]);
    }

    #[tokio::test]
    async fn the_host_keeps_every_drivers_promises() {
        const SECRET: &str = "hunter2-SENTINEL";
        let dir = tempfile::tempdir().expect("tempdir");
        let (repo, file) = (dir.path().join("repo"), dir.path().join("app.conf"));
        std::fs::create_dir_all(repo.join("modules/app")).expect("mkdir");
        std::fs::write(
            repo.join("buckle.yaml"),
            "version: 2\nsecrets:\n  DB: { env: DB }\n",
        )
        .expect("write");
        let module = format!(
            "name: app\ntasks:\n  - file.template: {{ dest: {file:?}, src: app.conf.j2 }}\nhealth:\n  - file: {{ path: {file:?} }}\n"
        );
        std::fs::write(repo.join("modules/app/module.yaml"), module).expect("write");
        std::fs::create_dir_all(repo.join("modules/app/files")).expect("mkdir");
        std::fs::write(
            repo.join("modules/app/files/app.conf.j2"),
            "password={{ secrets.DB }}\n",
        )
        .expect("write");
        let id = buckle_core::plan::RevisionId::new("r1");
        let revision = buckle_core::engine::loader::load_dir(&repo, id).expect("loads");
        let mut secrets = SecretStore::new();
        secrets.insert(buckle_core::secrets::Secret::new(
            "DB",
            SECRET.into(),
            &buckle_core::secrets::InstallKey::from_bytes([1; 32]),
        ));
        let job = Job {
            revision: Arc::new(revision),
            ctx: RunContext {
                secrets: Arc::new(secrets),
                ..Default::default()
            },
        };
        let host = EngineHost::new(
            Arc::new(buckle_core::system::RealSystem::new()),
            Arc::new(buckle_core::state::MemoryStateStore::default()),
        )
        .with_scratch_dir(dir.path().join("tmp"));

        let holds = || std::fs::read_to_string(&file).unwrap_or_default();
        let broken = crate::driver::promises::broken(&host, &job, SECRET, holds).await;
        assert!(broken.is_empty(), "{broken:?}");
    }
}
