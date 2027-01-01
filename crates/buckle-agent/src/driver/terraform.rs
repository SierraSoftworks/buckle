//! Terraform stacks, through the OpenTofu the host has installed
//! ([`buckle_tofu`]).
//!
//! An apply can take long and must not be cut off, since what it created is
//! only in the state it has yet to save. So where a run has to end early
//! ([`Cx::cancel`]), OpenTofu is interrupted: it finishes the resources in
//! hand and saves its state.
//!
//! A plan made to be applied holds the stack's lock on the server, from
//! before OpenTofu reads the state until the apply has saved it.

use super::host::{self, Host};
use super::{Checks, Covers, Cx, Driver, Planned};
use crate::stacks::{Left, RunState, StackOperation, StackRun, Stacks};
use async_trait::async_trait;
use buckle_core::engine::{ApplyOutcome, LoadedStack, ModuleStatus, Revision};
use buckle_core::error::ErrorReport;
use buckle_core::health::HealthReport;
use buckle_core::plan::Plan;
use buckle_core::secrets::{InstallKey, Secret, SecretStore};
use std::sync::Arc;
use tokio::sync::OnceCell;
use tokio::time::Instant;

/// One stack at one revision.
#[derive(Debug)]
pub struct Job {
    pub stack: String,
    /// The revision was given to remove the stack.
    pub destroy: bool,
    /// The revision, and this host as the stack's checks see it.
    pub host: host::Job,
    /// The secrets the checks may read: asked for once, as a bake runs them
    /// again and again.
    secrets: OnceCell<Arc<SecretStore>>,
}

impl Job {
    pub fn new(stack: impl Into<String>, destroy: bool, host: host::Job) -> Self {
        Self {
            stack: stack.into(),
            destroy,
            host,
            secrets: OnceCell::new(),
        }
    }

    fn loaded(&self) -> buckle_core::Result<&LoadedStack> {
        let revision = &self.host.revision;
        revision.stack(&self.stack).ok_or_else(|| {
            buckle_core::error::system(
                format!(
                    "Revision {} has no stack {}.",
                    revision.id.short(),
                    self.stack
                ),
                &["Please report this."],
            )
        })
    }

    fn run(&self) -> StackRun {
        StackRun {
            stack: self.stack.clone(),
            revision: self.host.revision.id.clone(),
            run_id: format!("run-{:016x}", rand::random::<u64>()),
        }
    }
}

/// A stack's plan and the run of OpenTofu that made it, which alone can
/// apply it.
pub struct StackPlan {
    stack: String,
    planned: buckle_tofu::Planned,
    session: buckle_tofu::Session,
    /// Holds the lock, where the plan was made to be applied.
    state: Arc<RunState>,
    started: Instant,
    started_at: chrono::DateTime<chrono::Utc>,
}

impl Planned for StackPlan {
    fn plan(&self) -> &Plan {
        &self.planned.plan
    }

    fn into_plan(self) -> Plan {
        self.planned.plan
    }
}

pub struct Terraform {
    stacks: Stacks,
    host: Arc<dyn Host>,
    install_key: InstallKey,
}

/// The secret state is encrypted with, among those the server sent.
pub(crate) fn state_key(rev: &Revision, secrets: &SecretStore) -> buckle_core::Result<Secret> {
    let key = rev.state_key().and_then(|name| secrets.get(name)).cloned();
    key.ok_or_else(|| {
        buckle_core::error::user(
            "The server did not send the secret that the state of stacks is encrypted with.",
            &["Check that the secret `fleet.stacks.state_key` names has a value on the server, and that its `hosts` select this host."],
        )
    })
}

/// Ends a run that applied nothing.
async fn give_up(stack: &str, state: &RunState) {
    if let Err(e) = state.close().await {
        tracing::warn!(buckle.stack = %stack, error = %e.description(), "a stack run that applied nothing is still open");
    }
}

impl Terraform {
    pub fn new(stacks: Stacks, host: Arc<dyn Host>, install_key: InstallKey) -> Self {
        Self {
            stacks,
            host,
            install_key,
        }
    }

    /// Makes OpenTofu ready for `job`, with the secrets the server gave.
    async fn session(
        &self,
        job: &Job,
        tofu: buckle_tofu::Tofu,
        secrets: SecretStore,
        state: Arc<RunState>,
        cx: &Cx,
    ) -> buckle_core::Result<buckle_tofu::Session> {
        let (loaded, revision) = (job.loaded()?, &job.host.revision);
        let secrets = Arc::new(secrets);
        let settings = buckle_tofu::Settings {
            tofu,
            state_key: state_key(revision, &secrets)?,
            secrets: secrets.clone(),
            state,
            base: self.stacks.workspace()?,
            cancel: cx.cancel.clone(),
        };
        let inputs = loaded.inputs(revision, secrets)?;
        buckle_tofu::Session::open(settings, loaded, revision.id.clone(), &inputs).await
    }

    /// The secrets `job`'s checks may read, and the outputs it is given.
    async fn check_secrets(&self, job: &Job) -> buckle_core::Result<Arc<SecretStore>> {
        let fetch = async || {
            let plan = StackOperation::Plan;
            let (secrets, _) = self.stacks.open(job.run(), plan, false, "").await?;
            Ok(Arc::new(crate::session::import_secrets(
                &secrets,
                &self.install_key,
            )))
        };
        job.secrets.get_or_try_init(fetch).await.cloned()
    }
}

#[async_trait]
impl Driver for Terraform {
    type Job = Job;
    type Planned = StackPlan;

    fn name(&self) -> &'static str {
        "terraform"
    }

    /// An attribute's value is what a resource is, so each was approved.
    fn approval_covers(&self) -> Covers {
        Covers::Everything
    }

    async fn plan(&self, job: &Job, cx: &Cx) -> buckle_core::Result<StackPlan> {
        let (started, started_at) = (Instant::now(), chrono::Utc::now());
        // What can fail here does so before the lock is taken.
        let tofu = buckle_tofu::Tofu::find().await?;
        job.loaded()?;
        let operation = match cx.applying {
            true => StackOperation::Apply,
            false => StackOperation::Plan,
        };
        let (secrets, state) = self.stacks.open(job.run(), operation, false, "").await?;
        let secrets = crate::session::import_secrets(&secrets, &self.install_key);
        let planned = async {
            let session = self.session(job, tofu, secrets, state.clone(), cx).await?;
            let planned = session.plan(job.destroy).await?;
            Ok((session, planned))
        }
        .await;
        match planned {
            Ok((session, planned)) => Ok(StackPlan {
                stack: job.stack.clone(),
                planned,
                session,
                state,
                started,
                started_at,
            }),
            Err(e) => {
                give_up(&job.stack, &state).await;
                Err(e)
            }
        }
    }

    async fn apply(
        &self,
        job: &Job,
        planned: &StackPlan,
        cx: &Cx,
    ) -> buckle_core::Result<ApplyOutcome> {
        let StackPlan {
            planned,
            session,
            state,
            started,
            started_at,
            ..
        } = planned;
        let applied = session.apply(planned, &cx.events).await;
        state.leave(Left {
            outputs: applied.outputs,
            resources: applied.resources,
        });
        // Before the result: whatever waits for the stack reads its outputs.
        let closed = state.close().await;
        let error = applied.error.or(closed.err());
        let mut outcome = ApplyOutcome {
            plan_digest: planned.plan.digest.clone(),
            succeeded: true,
            changes: applied.outcome.changes,
            removals: 0,
            duration_ms: started.elapsed().as_millis() as u64,
            module_results: vec![applied.outcome],
            failed_module: None,
            rolled_back_modules: Vec::new(),
            not_started: Vec::new(),
            health: None,
            error: None,
            error_detail: None,
            removals_run: Vec::new(),
            started_at: Some(*started_at),
            finished_at: Some(chrono::Utc::now()),
            reboot: None,
        };
        if let Some(e) = error {
            outcome.succeeded = false;
            outcome.failed_module = Some(job.stack.clone());
            outcome.error = Some(e.description());
            outcome.error_detail = Some(ErrorReport::of(&e));
            for module in &mut outcome.module_results {
                module.status = ModuleStatus::Failed;
            }
        }
        Ok(outcome)
    }

    async fn discard(&self, planned: StackPlan) {
        give_up(&planned.stack, &planned.state).await;
    }

    async fn check(&self, job: &Job, checks: &Checks<'_>) -> buckle_core::Result<HealthReport> {
        let mut host = job.host.clone();
        let declares = |s: &LoadedStack| !s.config.health.is_empty();
        if host.revision.stack(&job.stack).is_some_and(declares) {
            host.ctx.secrets = self.check_secrets(job).await?;
        }
        let report = self
            .host
            .stack_health(&host, &job.stack, checks.scope)
            .await?;
        Ok(crate::session::scrub_health(&host.ctx.secrets, report))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::host::{EngineHost, RunContext};
    use crate::stacks::tests::Server;
    use crate::transport::WireSecret;

    #[tokio::test]
    async fn terraform_keeps_every_drivers_promises() {
        if std::env::var_os("BUCKLE_TOFU").is_none() {
            eprintln!("BUCKLE_TOFU is not set; skipping (run scripts/opentofu.sh)");
            return;
        }
        const SECRET: &str = "hunter2-SENTINEL";
        let dir = tempfile::tempdir().expect("tempdir");
        // OpenTofu runs as a user of its own where the tests run as root.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let all = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(dir.path(), all).expect("chmod");
        }
        let stack = dir.path().join("repo/stacks/dns");
        std::fs::create_dir_all(&stack).expect("mkdir");
        for (path, content) in [
            (
                "../../buckle.yaml",
                "version: 2\nsecrets:\n  state_key: { file: state_key }\n  DB: { file: db }\nfleet:\n  runners: { home: { hosts: 'true' } }\n  stacks: { state_key: state_key }\n",
            ),
            (
                "stack.yaml",
                "name: dns\nrunner: home\nvars: { db: '{{ secrets.DB }}' }\nhealth:\n  - file: { path: / }\n",
            ),
            (
                "main.tf",
                "variable \"db\" { sensitive = true }\nresource \"terraform_data\" \"record\" { input = var.db }\n",
            ),
        ] {
            std::fs::write(stack.join(path), content).expect("write");
        }
        let id = buckle_core::plan::RevisionId::new("r1");
        let revision =
            buckle_core::engine::loader::load_dir(&dir.path().join("repo"), id).expect("loads");

        let secret = |name: &str, value: &str| WireSecret {
            name: name.into(),
            value: value.as_bytes().to_vec(),
            fingerprint: "0a1b2c3d".into(),
        };
        let server = Server::giving(vec![
            secret("state_key", "a passphrase that is long enough"),
            secret("DB", SECRET),
        ]);
        let engine = EngineHost::new(
            Arc::new(buckle_core::system::RealSystem::new()),
            Arc::new(buckle_core::state::MemoryStateStore::default()),
        );
        let terraform = Terraform::new(
            Stacks::new(&dir.path().join("state"), server.clone()),
            Arc::new(engine),
            InstallKey::from_bytes([1; 32]),
        );
        let host = host::Job {
            revision: Arc::new(revision),
            ctx: RunContext::default(),
        };
        let job = Job::new("dns", false, host);

        let holds = || format!("{} {}", server.states().len(), server.locked());
        let broken = crate::driver::promises::broken(&terraform, &job, SECRET, holds).await;
        assert!(broken.is_empty(), "{broken:?}");
    }
}
