//! What the plugin that serves a unit asks for around a run of it: its secrets
//! and the identity its stack declares, its state read and kept, and its lock
//! where no Apply brought one.
//!
//! The server takes the lock of a run itself, before it sends the Apply, and
//! ends it here once the run is over. Terraform needs all of this; a driver
//! that does not come with Buckle may ask for the state, or the lock alone.

use super::service::{FleetService, internal};
use crate::identity::Issued;
use crate::stacks::{
    Fault, Holder, Lock, Seal, Sealed, StackGrant, StackIssuer, StateError, States, key,
};
use crate::store::NewAudit;
use crate::workload::takes;
use buckle_core::engine::{LoadedStack, Revision};
use buckle_core::error::ErrorReport;
use buckle_core::model::{Driver, UnitId};
use buckle_core::secrets::{Fingerprint, SecretStore};
use buckle_core::selectors::PluginIdentity;
use buckle_core::{Digest, stacks::of_target};
use buckle_proto::v1::{
    FetchSecretsRequest, IdentityPurpose, IssueIdentityRequest, IssuedIdentity, SecretBundle,
};
use buckle_proto::v3;
use futures::Stream;
use std::pin::Pin;
use std::sync::Arc;
use tonic::{Request, Response, Status, Streaming};

pub(super) type StateStream = Pin<Box<dyn Stream<Item = Result<v3::Chunk, Status>> + Send>>;

/// The largest state taken from a plugin.
const MAX_STATE: usize = 256 * 1024 * 1024;

/// How an import reads to operators, as what holds the lock.
const IMPORT: &str = "import";

/// An error with its causes and advice in one text: the plugin shows it as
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

/// A plugin's unit at a revision that lets it work on it.
struct Served {
    revision: Arc<Revision>,
    plugin: PluginIdentity,
    stack: String,
}

impl Served {
    fn stack(&self) -> Option<&LoadedStack> {
        self.revision.stack(&self.stack)
    }
}

/// The stack that `unit` is, where it is one.
fn stack_of(unit: &str) -> Option<&str> {
    unit.strip_prefix("terraform/")
        .filter(|name| !name.is_empty())
}

/// What only Terraform's units have.
fn not_a_stack(unit: &str, has: &str) -> Status {
    Status::failed_precondition(format!("The driver of '{unit}' has no {has}."))
}

/// What a plugin sent of a unit's outputs.
fn published(outputs: Vec<v3::Secret>) -> buckle_core::Result<SecretStore> {
    let values = outputs
        .into_iter()
        .map(|s| Ok((s.name, Fingerprint::parse(&s.fingerprint)?, s.value)))
        .collect::<buckle_core::Result<Vec<_>>>()?;
    SecretStore::import_fingerprinted(values)
}

/// All of a state that comes in parts, from its first on.
async fn whole(
    mut version: v3::Version,
    parts: &mut Streaming<v3::Part>,
) -> Result<v3::Version, Status> {
    while let Some(part) = parts.message().await? {
        let Some(v3::part::What::State(next)) = part.what else {
            return Err(Status::invalid_argument("A state comes alone."));
        };
        if version.data.len() + next.data.len() > MAX_STATE {
            return Err(Status::resource_exhausted("The state is too large."));
        }
        version.data.extend_from_slice(&next.data);
        if !next.digest.is_empty() {
            version.digest = next.digest;
        }
    }
    if version.digest.is_empty() {
        return Err(Status::invalid_argument(
            "The last part of a state says the digest of all its data.",
        ));
    }
    match Digest::of(&version.data).as_str() == version.digest {
        true => Ok(version),
        false => Err(Status::data_loss("The state did not arrive whole.")),
    }
}

/// A state as it is read: in parts, the first of which says which version it is.
fn in_parts(version: u64, state: &[u8]) -> StateStream {
    use futures::StreamExt;
    let digest = Digest::of(state).to_string();
    let chunks = super::service::chunks(state, digest).enumerate();
    Box::pin(chunks.map(move |(i, chunk)| {
        chunk.map(|c| v3::Chunk {
            data: c.data,
            total: c.total,
            digest: c.digest,
            version: if i == 0 { version } else { 0 },
        })
    }))
}

impl FleetService {
    fn states(&self) -> Result<&States, Status> {
        self.stacks.as_ref().ok_or_else(|| {
            refused(StateError::blocked(
                "The Buckle server has nowhere to keep the state of units.",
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

    /// What `host` may work on: its unit at `revision` (empty: the stable
    /// one), as long as the `served_by` of the unit's target selects the host,
    /// both there and in a revision that is in force.
    /// That takes the host's trust context, so nothing a plugin says about
    /// itself lets it in. Refusals are audited.
    async fn served(
        &self,
        host: &str,
        unit: &str,
        target: &str,
        revision: &str,
    ) -> Result<Served, Status> {
        let stack = stack_of(unit).ok_or_else(|| not_a_stack(unit, "secrets or identity"))?;
        let (h, asked) = (host.to_owned(), revision.to_owned());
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
        let plugin = crate::fleet::trust_context(&record, &loaded.fleet);
        let selects = |r: &Revision| {
            r.fleet.fleet.runners.get(target).is_some_and(|decl| {
                let by = decl.served_by.as_ref();
                takes(by, Driver::Terraform, &record, &r.fleet)
            })
        };
        let in_force = crate::views::revisions_in_force(&self.store, &self.revisions).await;
        let reason = match loaded.stack(stack) {
            None => format!("revision {revision} has no {unit}"),
            Some(s) if s.config.runner != target => {
                format!(
                    "{unit} is on the target {}, not on '{target}'",
                    s.config.runner
                )
            }
            Some(_) if selects(&loaded) && in_force.iter().any(|r| selects(r)) => {
                return Ok(Served {
                    stack: stack.to_owned(),
                    revision: loaded,
                    plugin,
                });
            }
            Some(_) => format!("the `served_by` of the target {target} does not select {host}"),
        };
        tracing::warn!(buckle.host = %host, buckle.unit = %unit, reason, "a unit was refused");
        self.audit_entry(NewAudit {
            at: self.now(),
            actor: host.to_owned(),
            action: "stack.denied".into(),
            outcome: "denied".into(),
            subject: Some(stack.to_owned()),
            message: format!("{host} was refused {unit}: {reason}"),
            detail: Some(serde_json::json!({ "revision": revision })),
            trace_id: None,
        })
        .await;
        Err(Status::permission_denied(reason))
    }

    /// The revision at which `host` may work on the state of `unit`, which its
    /// driver has to keep.
    async fn stateful(
        &self,
        host: &str,
        unit: &str,
        target: &str,
        revision: &str,
    ) -> Result<Arc<Revision>, Status> {
        if stack_of(unit).is_some() {
            let served = self.served(host, unit, target, revision).await?;
            return Ok(served.revision);
        }
        let named = UnitId::known(unit)
            .ok_or_else(|| Status::not_found(format!("There is no unit '{unit}'.")))?;
        let h = host.to_owned();
        let plugin = self.store.read(move |db| db.hosts().get(&h)).await;
        let plugin = plugin.map_err(internal)?;
        if !plugin.is_some_and(|plugin| plugin.traits(named.driver).locks()) {
            return Err(Status::failed_precondition(format!(
                "The driver of '{unit}' did not say in Register that it keeps state or locks."
            )));
        }
        let revision = self.or_stable(revision.to_owned()).await?;
        self.entitled_to(host, &revision).await?;
        self.must_serve(host, target, &revision).await?;
        let loaded = self.revisions.load(&revision).await;
        loaded.map_err(|_| Status::not_found("no such revision"))
    }

    /// All the secrets that the unit of `asked` uses.
    pub(super) async fn unit_secrets(
        &self,
        host: String,
        asked: FetchSecretsRequest,
    ) -> Result<Response<SecretBundle>, Status> {
        let served = self
            .served(&host, &asked.unit, &asked.target, &asked.revision)
            .await?;
        let Some(stack) = served.stack() else {
            return Err(Status::not_found("no such unit"));
        };
        let bundle = self
            .secrets
            .for_stack(&served.revision, stack, &served.plugin)
            .await;
        tracing::info!(buckle.host = %host, buckle.unit = %asked.unit, granted = bundle.secrets.len(), "a unit's secrets fetched");
        Ok(Response::new(bundle))
    }

    /// The identity that a stack declares. Only a run that holds the stack's
    /// lock gets the one that may change things.
    pub(super) async fn stack_token(
        &self,
        host: String,
        asked: IssueIdentityRequest,
    ) -> Result<Response<IssuedIdentity>, Status> {
        let apply = asked.purpose() == IdentityPurpose::Apply;
        let served = self
            .served(&host, &asked.unit, &asked.target, &asked.revision)
            .await?;
        if apply {
            let by = Holder {
                host: host.clone(),
                run: asked.run_id,
            };
            let states = self.states()?;
            let key = key(&asked.unit, &asked.target);
            states.held_by(&key, &by).await.map_err(refused)?;
        }
        let declared = served
            .stack()
            .and_then(|s| Some((s, s.config.identity.as_ref()?)));
        let Some((stack, identity)) = declared else {
            return Err(Status::failed_precondition(format!(
                "{} declares no `identity`.",
                asked.unit
            )));
        };
        let grant = StackGrant {
            stack: &served.stack,
            host: &host,
            revision: &served.revision.id.0,
            audience: &identity.audience,
            apply,
            timeouts: &stack.config.timeouts,
        };
        let issuer = self.stack_issuer()?;
        let issued = issuer
            .issue(&grant, self.now())
            .map_err(|e| refused(StateError::from(e)))?;
        self.audit_token(&grant, &issued).await;
        Ok(Response::new(IssuedIdentity {
            expires_at: Some(prost_types::Timestamp {
                seconds: issued.expires_at.timestamp(),
                nanos: issued.expires_at.timestamp_subsec_nanos() as i32,
            }),
            token: issued.token,
            issuer: issuer.issuer().to_owned(),
            audience: identity.audience.clone(),
            id: issued.id,
        }))
    }

    /// What the server encrypts the states of `revision`'s units with.
    pub(super) async fn seal(&self, revision: &Revision) -> Result<Seal, Status> {
        let name = revision.state_key().map(str::to_owned);
        let names = name.iter().cloned().collect();
        let none = Default::default();
        let secrets = self.secrets.store(revision, &names, &none).await;
        let secret = name.and_then(|name| secrets.get(&name).cloned());
        let secret = secret.ok_or_else(|| {
            refused(StateError::blocked(
                "The secret that state is encrypted with has no value.",
                &["Name one in `fleet.state.key`, and give it a value on the server."],
            ))
        })?;
        Seal::new(&secret).map_err(refused)
    }

    pub(super) async fn read_state(
        &self,
        request: Request<v3::Ref>,
    ) -> Result<Response<StateStream>, Status> {
        let host = self.caller(&request).await?;
        let asked = request.into_inner();
        let states = self.states()?;
        let revision = self
            .stateful(&host, &asked.unit, &asked.target, &asked.revision)
            .await?;
        let key = key(&asked.unit, &asked.target);
        let Some((version, object)) = states.read(&key).await.map_err(refused)? else {
            return Ok(Response::new(Box::pin(futures::stream::empty())));
        };
        let state = match Seal::is_on(&object) {
            false => object,
            true => {
                let seal = self.seal(&revision).await?;
                tokio::task::spawn_blocking(move || seal.open(&key, &object))
                    .await
                    .map_err(|e| Status::internal(e.to_string()))?
                    .map_err(refused)?
            }
        };
        Ok(Response::new(in_parts(version.serial, &state)))
    }

    /// The lock is what allows a write: a run that got it may save what it
    /// did, even if the unit or its target changed since.
    pub(super) async fn keep(
        &self,
        request: Request<Streaming<v3::Part>>,
    ) -> Result<Response<v3::Kept>, Status> {
        use v3::part::What;
        let host = self.caller(&request).await?;
        let mut parts = request.into_inner();
        let first = parts.message().await?.unwrap_or_default();
        let key = key(&first.unit, &first.target);
        let states = self.states()?;
        let run = first.run;
        let lock = states
            .held_by(&key, &Holder { host, run })
            .await
            .map_err(refused)?;
        let version = match first.what {
            None => return Err(Status::invalid_argument("Say what to keep.")),
            Some(What::Outputs(outputs)) => {
                let stack = stack_of(&first.unit);
                let stack = stack.ok_or_else(|| not_a_stack(&first.unit, "outputs"))?;
                let outputs = published(outputs.outputs)
                    .map_err(|e| Status::invalid_argument(e.description()))?;
                self.secrets
                    .outputs
                    .save(stack, &outputs)
                    .map_err(internal)?;
                0
            }
            Some(What::Resources(resources)) => {
                states
                    .manages(&key, lock, resources.addresses)
                    .await
                    .map_err(refused)?;
                0
            }
            Some(What::State(version)) => {
                let version = whole(version, &mut parts).await?;
                let sealed = self.sealed(&key, &lock, version.encrypted, version.data);
                let sealed = sealed.await?;
                let begins = states.begins(&key, &lock.holder);
                begins.await.map_err(refused)?;
                let kept = states.write(&key, version.replaces, sealed).await;
                kept.map_err(refused)?.serial
            }
        };
        Ok(Response::new(v3::Kept { version }))
    }

    /// `state` as the store gets it: encrypted, whatever the plugin says of it.
    async fn sealed(
        &self,
        key: &str,
        lock: &Lock,
        encrypted: bool,
        state: Vec<u8>,
    ) -> Result<Sealed, Status> {
        // Only OpenTofu encrypts its own, and says so in the open.
        #[derive(serde::Deserialize)]
        struct Encrypted {
            #[serde(rename = "encrypted_data")]
            _data: serde::de::IgnoredAny,
        }
        if encrypted && serde_json::from_slice::<Encrypted>(&state).is_ok() {
            return Ok(Sealed::by_driver(state));
        }
        let revision = self
            .revisions
            .load(&lock.revision)
            .await
            .map_err(internal)?;
        let seal = self.seal(&revision).await?;
        let key = key.to_owned();
        tokio::task::spawn_blocking(move || seal.close(&key, state))
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .map_err(refused)
    }

    /// The lock of a unit for a run that somebody began on `host` itself: it
    /// imports a state. With `release`, the run is over.
    pub(super) async fn hold_unit(
        &self,
        request: Request<v3::Ask>,
        release: bool,
    ) -> Result<Response<v3::Held>, Status> {
        let host = self.caller(&request).await?;
        let asked = request.into_inner();
        let scope = asked.scope.unwrap_or_default();
        let [unit] = scope.units.as_slice() else {
            return Err(Status::invalid_argument("Name one unit."));
        };
        if asked.run.is_empty() {
            return Err(Status::invalid_argument("Name the run."));
        }
        let states = self.states()?;
        let key = key(unit, &scope.target);
        let by = Holder {
            host: host.clone(),
            run: asked.run,
        };
        if release {
            states
                .finish(&key, &by, self.now())
                .await
                .map_err(refused)?;
        } else if states.held_by(&key, &by).await.is_err() {
            let revision = self
                .stateful(&host, unit, &scope.target, &asked.revision)
                .await?;
            let revision = &revision.id.0;
            states
                .lock(&key, &by, IMPORT, revision, self.now())
                .await
                .map_err(refused)?;
            let user = match asked.user.as_str() {
                "" => "somebody",
                user => user,
            };
            self.audit_entry(NewAudit {
                at: self.now(),
                actor: host.clone(),
                action: "stack.import".into(),
                outcome: "ok".into(),
                subject: Some(stack_of(unit).unwrap_or(unit).to_owned()),
                message: format!("{user} on {host} began to import a state into {unit}"),
                detail: None,
                trace_id: None,
            })
            .await;
        }
        self.events.stack_changed(&key);
        let version = states.newest(&key).await.map_err(refused)?;
        Ok(Response::new(v3::Held { version }))
    }

    /// What the lock of `unit` on `target` (as the controller calls them) goes
    /// by, where its driver may have one.
    async fn lock_key(&self, target: &str, unit: &str) -> Option<String> {
        if let Some(stack) = of_target(target) {
            return Some(stack.to_owned());
        }
        if target.is_empty() || unit.is_empty() {
            return None;
        }
        let id = target.to_owned();
        let record = self.store.read(move |db| db.hosts().target(&id)).await;
        let record = record.ok().flatten()?;
        match crate::targets::core_kind(&record.cluster?.spec.kind).into() {
            driver @ Driver::Outside(_) => Some(key(&format!("{driver}/{unit}"), target)),
            _ => None,
        }
    }

    /// A step of the run that holds the lock of `unit`: it has begun.
    pub(super) async fn run_begins(&self, host: &str, target: &str, unit: &str) {
        if of_target(target).is_some() {
            return;
        }
        let (Some(key), Some(states)) = (self.lock_key(target, unit).await, &self.stacks) else {
            return;
        };
        if let Ok(Some(lock)) = states.locked(&key).await
            && lock.holder.host == host
            && !lock.begun
            && let Err(error) = states.begins(&key, &lock.holder).await
        {
            tracing::warn!(buckle.unit = %key, %error, "that a run had begun could not be kept");
        }
    }

    /// The Apply that `run` names is over, or was refused: its lock goes back,
    /// before anybody hears of it.
    pub(super) async fn run_over(&self, host: &str, target: &str, unit: &str, run: &str) {
        let (Some(stack), Some(states)) = (self.lock_key(target, unit).await, &self.stacks) else {
            return;
        };
        let stack = stack.as_str();
        let by = Holder {
            host: host.to_owned(),
            run: run.to_owned(),
        };
        match states.finish(stack, &by, self.now()).await {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(buckle.stack = %stack, run, "a run is over, and its state is not in the store yet; the unit stays locked until it is")
            }
            Err(error) => {
                tracing::error!(buckle.stack = %stack, run, %error, "the lock of a run that is over could not be released")
            }
        }
        self.events.stack_changed(stack);
    }

    /// The same where the plugin ended before the run did: what had begun
    /// leaves its unit locked until somebody has looked.
    pub(super) async fn run_cut(&self, host: &str, target: &str, unit: &str, run: &str) {
        let (Some(stack), Some(states)) = (self.lock_key(target, unit).await, &self.stacks) else {
            return;
        };
        let stack = stack.as_str();
        let by = Holder {
            host: host.to_owned(),
            run: run.to_owned(),
        };
        if let Err(error) = states.lose(stack, &by, self.now()).await {
            tracing::error!(buckle.stack = %stack, run, %error, "the lock of a run that was cut could not be settled")
        }
        self.events.stack_changed(stack);
    }
}
