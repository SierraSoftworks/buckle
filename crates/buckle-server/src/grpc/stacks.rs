//! What a runner asks for around a run of a stack: its secrets and lock,
//! and its state read and kept.

use super::service::{ChunkStream, FleetService, chunks, internal};
use crate::identity::Issued;
use crate::stacks::{Fault, Holder, StackGrant, StackIssuer, StateError, States};
use crate::store::NewAudit;
use buckle_core::error::ErrorReport;
use buckle_core::secrets::{Fingerprint, SecretStore};
use buckle_core::selectors::PluginIdentity;
use buckle_core::stacks::IDENTITY_TOKEN;
use buckle_core::{Digest, engine::Revision};
use buckle_proto::v1::{
    CloseStackRequest, ClosedStack, OpenStackRequest, OpenedStack, SecretBundle, StackOperation,
    StackRun, StackStateKept, StackStatePart,
};
use std::sync::Arc;
use tonic::{Request, Response, Status, Streaming};

/// The largest state taken from a runner.
const MAX_STATE: usize = 256 * 1024 * 1024;

/// How the lock's operations read to operators.
const APPLY: &str = "apply";
const IMPORT: &str = "import";

/// An error with its causes and advice in one text: the runner shows it as
/// its own.
fn refused(error: StateError) -> Status {
    let code = match error.fault {
        Fault::Unavailable => tonic::Code::Unavailable,
        Fault::Blocked => tonic::Code::FailedPrecondition,
        Fault::Internal => tonic::Code::Internal,
    };
    let report = ErrorReport::of(&error.error);
    let mut text = report.message;
    if !report.causes.is_empty() {
        text.push_str(&format!(" ({})", report.causes.join(": ")));
    }
    for advice in report.advice {
        text.push(' ');
        text.push_str(&advice);
    }
    Status::new(code, text)
}

fn holder(host: String, run: &StackRun) -> Holder {
    Holder {
        host,
        run: run.run_id.clone(),
    }
}

/// What a runner sent of a stack's outputs.
fn published(bundle: SecretBundle) -> buckle_core::Result<SecretStore> {
    let values = bundle
        .secrets
        .into_iter()
        .map(|s| Ok((s.name, Fingerprint::parse(&s.fingerprint)?, s.value)))
        .collect::<buckle_core::Result<Vec<_>>>()?;
    SecretStore::import_fingerprinted(values)
}

impl FleetService {
    fn states(&self) -> Result<&States, Status> {
        self.stacks.as_ref().ok_or_else(|| {
            refused(StateError::blocked(
                "The Buckle server has nowhere to keep the state of stacks.",
                &["Set `stacks.state` in server.yaml: a bucket, or `store: disk`."],
            ))
        })
    }

    fn stack_issuer(&self) -> Result<&StackIssuer, Status> {
        self.stack_identity.as_deref().ok_or_else(|| {
            refused(StateError::blocked(
                "The stack declares an `identity`, and the Buckle server signs none for stacks.",
                &["Set `stacks.identity` in server.yaml: the issuer's address, and the bucket its keys are published to."],
            ))
        })
    }

    async fn audit_token(&self, grant: &StackGrant<'_>, issued: &Issued) {
        let subject = grant.subject();
        tracing::info!(buckle.host = %grant.host, buckle.stack = %grant.stack, %subject, audience = %grant.audience, jti = %issued.id, "a stack's run was issued an identity");
        self.audit_entry(NewAudit {
            at: issued.issued_at,
            actor: grant.host.to_owned(),
            // Not `identity.issued`: a host's refused identities are read from
            // those, and one may have the stack's name.
            action: "stack.identity".into(),
            outcome: "ok".into(),
            subject: Some(grant.stack.to_owned()),
            message: format!(
                "{} was issued the identity {subject} for the audience {} until {}",
                grant.host,
                grant.audience,
                issued.expires_at.format("%H:%M:%S UTC")
            ),
            detail: Some(serde_json::json!({
                "jti": issued.id,
                "subject": subject,
                "audience": grant.audience,
                "revision": grant.revision,
                "expires_at": issued.expires_at,
            })),
            trace_id: None,
        })
        .await;
    }

    /// The revision a run is of, once `host` may work on its stack: the
    /// runner's selector takes the host's trust context, so nothing an agent
    /// says about itself makes it a runner. Refusals are audited.
    async fn runner(
        &self,
        host: &str,
        run: &StackRun,
    ) -> Result<(Arc<Revision>, PluginIdentity), Status> {
        if run.run_id.is_empty() {
            return Err(Status::invalid_argument("name the run"));
        }
        let (h, asked) = (host.to_owned(), run.revision.clone());
        let (record, stable) = self
            .store
            .call(move |db| {
                Ok((
                    db.hosts().get(&h)?,
                    db.kv().get(crate::store::kv::keys::STABLE_REVISION)?,
                ))
            })
            .await
            .map_err(internal)?;
        let revision = Some(asked)
            .filter(|r| !r.is_empty())
            .or(stable)
            .ok_or_else(|| Status::failed_precondition("the fleet has no stable revision"))?;
        self.entitled_to(host, &revision).await?;
        let record = record.ok_or_else(|| Status::unauthenticated("unknown host"))?;
        let loaded = self
            .revisions
            .load(&revision)
            .await
            .map_err(|_| Status::not_found("no such revision"))?;
        let trusted = crate::fleet::trust_context(&record, &loaded.fleet);
        let reason = match loaded.stack(&run.stack) {
            None => format!("revision {revision} has no stack {}", run.stack),
            Some(stack) => {
                let runner = &stack.config.runner;
                match loaded.fleet.fleet.runners.get(runner) {
                    // Only an enrolled host runs stacks, as when one is chosen.
                    Some(decl)
                        if record.executor_of().is_none()
                            && decl.served_by.as_ref().is_some_and(|f| trusted.matches(f)) =>
                    {
                        return Ok((loaded, trusted));
                    }
                    _ => format!("the `served_by` of the target {runner} does not select the host"),
                }
            }
        };
        tracing::warn!(buckle.host = %host, buckle.stack = %run.stack, reason, "a stack was refused");
        self.audit_entry(NewAudit {
            at: self.now(),
            actor: host.to_owned(),
            action: "stack.denied".into(),
            outcome: "denied".into(),
            subject: Some(run.stack.clone()),
            message: format!("{host} was refused the stack {}: {reason}", run.stack),
            detail: Some(serde_json::json!({ "revision": revision })),
            trace_id: None,
        })
        .await;
        Err(Status::permission_denied(reason))
    }

    pub(super) async fn open_stack_run(
        &self,
        request: Request<OpenStackRequest>,
    ) -> Result<Response<OpenedStack>, Status> {
        let host = self.caller(&request).await?;
        let request = request.into_inner();
        let operation = request.operation();
        let (run, user) = (request.run.unwrap_or_default(), request.user);
        let states = self.states()?;
        let (revision, trusted) = self.runner(&host, &run).await?;
        let lock = match operation {
            StackOperation::Unspecified => {
                return Err(Status::invalid_argument("name the operation"));
            }
            StackOperation::Plan => None,
            StackOperation::Apply => Some(APPLY),
            StackOperation::Import => Some(IMPORT),
        };
        let stack = revision.stack(&run.stack);
        // An import moves state only. What can fail here does so before the
        // lock is taken.
        let token = match stack.and_then(|s| Some((s, s.config.identity.as_ref()?))) {
            Some((stack, identity)) if lock != Some(IMPORT) => {
                let grant = StackGrant {
                    stack: &run.stack,
                    host: &host,
                    revision: &revision.id.0,
                    audience: &identity.audience,
                    apply: lock == Some(APPLY),
                    timeouts: &stack.config.timeouts,
                };
                let issued = self
                    .stack_issuer()?
                    .issue(&grant, self.now())
                    .map_err(|e| refused(StateError::from(e)))?;
                Some((grant, issued))
            }
            _ => None,
        };
        if let Some(operation) = lock {
            // The state is written to the same place at the end, so a store
            // that cannot be read now is no place to begin. An import may
            // be there to mend a state that cannot be read.
            if operation == APPLY {
                states.read(&run.stack).await.map_err(refused)?;
            }
            let by = holder(host.clone(), &run);
            states
                .lock(&run.stack, &by, operation, self.now())
                .await
                .map_err(refused)?;
            self.events.stack_changed(&run.stack);
            if operation == IMPORT {
                self.audit_entry(NewAudit {
                    at: self.now(),
                    actor: host.clone(),
                    action: "stack.import".into(),
                    outcome: "ok".into(),
                    subject: Some(run.stack.clone()),
                    message: format!(
                        "{} on {host} began to import a state into {}",
                        if user.is_empty() { "somebody" } else { &user },
                        run.stack
                    ),
                    detail: None,
                    trace_id: None,
                })
                .await;
            }
        }
        let (mut names, reads) = stack
            .map(|s| (s.secret_names(&revision), s.reads()))
            .unwrap_or_default();
        crate::secrets::ServerSecrets::cap(&revision, &trusted, &mut names);
        let mut secrets = self.secrets.bundle(&revision, &names, &reads).await;
        if let Some((grant, issued)) = token {
            self.audit_token(&grant, &issued).await;
            let entry = self.secrets.entry(IDENTITY_TOKEN, issued.token);
            secrets.secrets.push(entry);
        }
        tracing::info!(buckle.host = %host, buckle.stack = %run.stack, run = %run.run_id, ?operation, secrets = secrets.secrets.len(), "a stack was opened");
        Ok(Response::new(OpenedStack {
            secrets: Some(secrets),
        }))
    }

    pub(super) async fn read_state(
        &self,
        request: Request<StackRun>,
    ) -> Result<Response<ChunkStream>, Status> {
        let host = self.caller(&request).await?;
        let run = request.into_inner();
        let states = self.states()?;
        self.runner(&host, &run).await?;
        let state = states.read(&run.stack).await.map_err(refused)?;
        let (bytes, digest) =
            state.map_or_else(Default::default, |(version, bytes)| (bytes, version.digest));
        Ok(Response::new(chunks(&bytes, digest)))
    }

    /// The lock is what allows a write: a run that got it may save what it
    /// did, even if the stack or the runner changed since.
    pub(super) async fn write_state(
        &self,
        request: Request<Streaming<StackStatePart>>,
    ) -> Result<Response<StackStateKept>, Status> {
        let host = self.caller(&request).await?;
        let mut parts = request.into_inner();
        let mut run: Option<(StackRun, bool)> = None;
        let (mut state, mut digest) = (Vec::new(), String::new());
        while let Some(part) = parts.message().await? {
            if let Some(first) = part.run {
                run = Some((first, part.replace));
            }
            if state.len() + part.data.len() > MAX_STATE {
                return Err(Status::resource_exhausted("the state is too large"));
            }
            state.extend_from_slice(&part.data);
            if !part.digest.is_empty() {
                digest = part.digest;
            }
        }
        let (run, replace) = run.ok_or_else(|| Status::invalid_argument("name the run"))?;
        if Digest::of(&state).as_str() != digest {
            return Err(Status::data_loss("the state did not arrive whole"));
        }
        let states = self.states()?;
        let by = holder(host, &run);
        let lock = states.held_by(&run.stack, &by).await.map_err(refused)?;
        let replace = replace && lock.operation == IMPORT;
        states
            .write(&run.stack, state, replace)
            .await
            .map_err(refused)?;
        let stored = states.flush(&run.stack).await.is_ok();
        Ok(Response::new(StackStateKept { stored }))
    }

    pub(super) async fn close_stack_run(
        &self,
        request: Request<CloseStackRequest>,
    ) -> Result<Response<ClosedStack>, Status> {
        let host = self.caller(&request).await?;
        let request = request.into_inner();
        let run = request.run.unwrap_or_default();
        let states = self.states()?;
        let by = holder(host, &run);
        // A run whose lock was taken away has nothing to say about the stack
        // any more; one that asks again has had its outputs taken already.
        if let Ok(lock) = states.held_by(&run.stack, &by).await {
            if let Some(outputs) = request.outputs {
                let outputs = published(outputs).map_err(internal)?;
                self.secrets
                    .outputs
                    .save(&run.stack, &outputs)
                    .map_err(internal)?;
            }
            let resources = request.resources.map(|r| r.addresses);
            states
                .note(&run.stack, &lock, &run.revision, resources, self.now())
                .await
                .map_err(refused)?;
        }
        let stored = states.unlock(&run.stack, &by).await.map_err(refused)?;
        self.events.stack_changed(&run.stack);
        Ok(Response::new(ClosedStack { stored }))
    }
}
