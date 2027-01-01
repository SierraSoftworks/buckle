//! Terraform stacks, through the OpenTofu the host has installed
//! ([`buckle_tofu`]).
//!
//! An apply can take long and must not be cut off, since what it created is
//! only in the state it has yet to save. So where a run has to end early
//! ([`Cx::cancel`]), OpenTofu is interrupted: it finishes the resources in
//! hand and saves its state.
//!
//! An apply is over only once the server has every state it saved.

use super::host::{self, Host};
use super::{Checks, Covers, Cx, Driver, Planned};
use crate::stacks::{Left, RunState, StackRun, Stacks};
use async_trait::async_trait;
use buckle_core::engine::{ApplyOutcome, LoadedStack, ModuleStatus, Revision};
use buckle_core::error::ErrorReport;
use buckle_core::health::HealthReport;
use buckle_core::plan::Plan;
use buckle_core::secrets::{InstallKey, Secret, SecretStore};
use buckle_core::stacks::IDENTITY_TOKEN;
use std::sync::Arc;
use tokio::time::Instant;

/// One stack at one revision.
#[derive(Debug)]
pub struct Job {
    pub stack: String,
    /// The revision was given to remove the stack.
    pub destroy: bool,
    /// The revision, and this host as the stack's checks see it.
    pub host: host::Job,
    /// What the stack uses, as the server sent it with the work.
    pub secrets: Arc<SecretStore>,
}

impl Job {
    pub fn new(
        stack: impl Into<String>,
        destroy: bool,
        host: host::Job,
        secrets: Arc<SecretStore>,
    ) -> Self {
        Self {
            stack: stack.into(),
            destroy,
            host,
            secrets,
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

    /// The run that `cx` names, or one that only looks.
    fn run(&self, loaded: &LoadedStack, cx: &Cx) -> StackRun {
        let looks = || format!("run-{:016x}", rand::random::<u64>());
        StackRun {
            stack: self.stack.clone(),
            target: loaded.config.runner.clone(),
            revision: self.host.revision.id.clone(),
            run_id: cx.run.clone().unwrap_or_else(looks),
        }
    }
}

/// A stack's plan and the run of OpenTofu that made it, which alone can
/// apply it.
pub struct StackPlan {
    planned: buckle_tofu::Planned,
    session: buckle_tofu::Session,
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
            &["Check that the secret that `fleet.state.key` names has a value on the server, and that its `allow` selects this host."],
        )
    })
}

impl Terraform {
    pub fn new(stacks: Stacks, host: Arc<dyn Host>, install_key: InstallKey) -> Self {
        Self {
            stacks,
            host,
            install_key,
        }
    }

    /// Makes OpenTofu ready for `job`.
    async fn session(
        &self,
        job: &Job,
        run: StackRun,
        tofu: buckle_tofu::Tofu,
        cx: &Cx,
    ) -> buckle_core::Result<(buckle_tofu::Session, Arc<RunState>)> {
        let (loaded, revision) = (job.loaded()?, &job.host.revision);
        let mut secrets = job.secrets.clone();
        let apply = cx.run.is_some();
        if loaded.config.identity.is_some() {
            let token = self.stacks.identity(&run, apply).await?;
            let token = Secret::new(IDENTITY_TOKEN, token, &self.install_key);
            Arc::make_mut(&mut secrets).insert(token);
        }
        let state = match apply {
            true => self.stacks.applying(run),
            false => self.stacks.reading(run),
        };
        let settings = buckle_tofu::Settings {
            tofu,
            state_key: state_key(revision, &secrets)?,
            secrets: secrets.clone(),
            state: state.clone(),
            base: self.stacks.workspace()?,
            cancel: cx.cancel.clone(),
        };
        let inputs = loaded.inputs(revision, secrets)?;
        let session =
            buckle_tofu::Session::open(settings, loaded, revision.id.clone(), &inputs).await?;
        Ok((session, state))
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
        let tofu = buckle_tofu::Tofu::find().await?;
        let run = job.run(job.loaded()?, cx);
        let (session, state) = self.session(job, run, tofu, cx).await?;
        Ok(StackPlan {
            planned: session.plan(job.destroy).await?,
            session,
            state,
            started,
            started_at,
        })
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
        } = planned;
        state.begin()?;
        let applied = session.apply(planned, &cx.events).await;
        state.leave(Left {
            outputs: applied.outputs,
            resources: applied.resources,
        });
        // Before the result: whatever waits for the stack reads its outputs.
        let finished = state.finish().await;
        let error = applied.error.or(finished.err());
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

    async fn check(&self, job: &Job, checks: &Checks<'_>) -> buckle_core::Result<HealthReport> {
        let mut host = job.host.clone();
        host.ctx.secrets = job.secrets.clone();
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
        let stack = dir.path().join("repo/terraform/dns");
        std::fs::create_dir_all(&stack).expect("mkdir");
        for (path, content) in [
            (
                "../../buckle.yaml",
                "version: 3\nsecrets:\n  state_key: { file: state_key }\n  DB: { file: db }\nfleet:\n  targets:\n    home: { driver: terraform, served_by: 'true' }\n  state: { key: state_key }\n",
            ),
            (
                "unit.yaml",
                "vars: { db: '{{ secrets.DB }}' }\nhealth:\n  - file: { path: / }\n",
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
        let key = InstallKey::from_bytes([1; 32]);
        let secrets = [
            secret("state_key", "a passphrase that is long enough"),
            secret("DB", SECRET),
        ];
        let secrets = Arc::new(crate::session::import_secrets(&secrets, &key));
        let server = Arc::<Server>::default();
        let engine = EngineHost::new(
            Arc::new(buckle_core::system::RealSystem::new()),
            Arc::new(buckle_core::state::MemoryStateStore::default()),
        );
        let terraform = Terraform::new(
            Stacks::new(
                &dir.path().join("state"),
                server.clone(),
                Default::default(),
                Default::default(),
            ),
            Arc::new(engine),
            key,
        );
        let host = host::Job {
            revision: Arc::new(revision),
            ctx: RunContext::default(),
        };
        let job = Job::new("dns", false, host, secrets);

        let holds = || server.states().len().to_string();
        let broken = crate::driver::promises::broken(&terraform, &job, SECRET, holds).await;
        assert!(broken.is_empty(), "{broken:?}");
    }
}
