//! The server that the plugin under test talks to: it does what it is told by
//! the suite, and keeps everything that the plugin says.

use crate::grpc::encoded;
use buckle_core::Digest;
use buckle_core::engine::Revision;
use buckle_core::secrets::SecretStore;
use buckle_core::selectors::{HostContext, HostIdentity};
use buckle_proto::v3::{
    self, from_plugin::Message as From, plugins_server, to_plugin::Message as To,
};
use futures::StreamExt;
use prost::Message as _;
use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::mpsc;
use tonic::{Request, Response, Status, Streaming};

pub const TOKEN: &str = "the-token-of-the-plugin-test";

/// What the plugin did.
#[derive(Debug)]
pub enum Event {
    Registered(Box<v3::Register>),
    Said(Box<From>),
    Gone,
}

type Stream<T> = Pin<Box<dyn futures::Stream<Item = Result<T, Status>> + Send>>;

#[derive(Default)]
pub struct State {
    /// The revision that the targets are on.
    pub current: String,
    /// The revision that each unit on a target was applied last from.
    applied: BTreeMap<(String, String), String>,
    /// What each run is for, and whether it removes that.
    runs: BTreeMap<String, ((String, String), String, bool)>,
    /// A unit that is asked for as it was applied last is as `current` has it,
    /// as if somebody had changed the system instead.
    pub as_current: bool,
    session: Option<mpsc::UnboundedSender<Result<v3::ToPlugin, Status>>>,
    /// Which session it is: what an older one still says is not heard.
    number: u64,
    /// The run that holds the lock of its unit.
    pub holds: Option<(String, String)>,
    /// Every version of the state of a unit on a target.
    pub states: BTreeMap<(String, String), Vec<Vec<u8>>>,
    /// Takes no state, as if another run had kept a newer one.
    pub outdated: bool,
    /// What was not taken while `outdated`.
    pub refused: Option<Vec<u8>>,
    /// How often a state was offered.
    pub offered: u32,
}

pub struct Server {
    pub state: Mutex<State>,
    events: mpsc::UnboundedSender<Event>,
    revisions: BTreeMap<String, Arc<Revision>>,
    secrets: Arc<SecretStore>,
}

impl Server {
    pub fn new(
        revisions: BTreeMap<String, Arc<Revision>>,
        secrets: Arc<SecretStore>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<Event>) {
        let (events, heard) = mpsc::unbounded_channel();
        let server = Arc::new(Self {
            state: Mutex::default(),
            events,
            revisions,
            secrets,
        });
        (server, heard)
    }

    pub fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn tell(&self, message: To) {
        let mut state = self.state();
        if let To::Apply(v3::Apply {
            run,
            scope: Some(scope),
            work: Some(work),
            ..
        }) = &message
        {
            let unit = scope.units.first().cloned().unwrap_or_default();
            let what = (scope.target.clone(), unit);
            let run = (run.clone(), (what, work.revision.clone(), work.remove));
            state.runs.extend([run]);
        }
        if let Some(session) = &state.session {
            let message = Some(message);
            let _ = session.send(Ok(v3::ToPlugin { message }));
        }
    }

    /// Ends the session, as a server that restarts does.
    pub fn hang_up(&self) {
        if let Some(session) = self.state().session.take() {
            let _ = session.send(Err(Status::unavailable("the server restarts")));
        }
    }

    /// What is on the targets once `done` is over.
    fn settle(&self, done: &v3::Finished) {
        let mut state = self.state();
        if done.succeeded
            && let Some((what, revision, removes)) = state.runs.get(&done.run).cloned()
        {
            match removes {
                true => state.applied.remove(&what),
                false => state.applied.insert(what, revision),
            };
        }
    }

    /// What holds for `target` in this revision.
    pub fn context(&self, revision: &Revision, target: &str) -> Option<HostContext> {
        let fleet = &revision.fleet;
        let declared = fleet.fleet.clusters.get(target)?;
        let host = HostIdentity {
            id: target.to_owned(),
            labels: buckle_core::model::selector_labels(&declared.labels),
        };
        let ctx = HostContext::for_cluster(host, declared.kind.into());
        let ctx = crate::fleet::with_groups(ctx, fleet);
        Some(ctx.with_secrets(self.secrets.clone()))
    }

    async fn rendered(&self, asked: &v3::Ref) -> Result<Vec<u8>, Status> {
        let named = match asked.revision.as_str() {
            "" => {
                let state = self.state();
                let what = (asked.target.clone(), asked.unit.clone());
                match state.as_current || asked.unit.is_empty() {
                    true => state.current.clone(),
                    false => state.applied.get(&what).cloned().ok_or_else(|| {
                        let text = format!("{} has not been applied to {} yet.", what.1, what.0);
                        Status::not_found(text)
                    })?,
                }
            }
            named => named.to_owned(),
        };
        let revision = self.revisions.get(&named);
        let revision = revision
            .ok_or_else(|| Status::not_found(format!("There is no revision '{named}'.")))?;
        let ctx = self
            .context(revision, &asked.target)
            .ok_or_else(|| Status::not_found(format!("There is no target '{}'.", asked.target)))?;
        let unit = match asked.unit.as_str() {
            "" => None,
            path => {
                let units = buckle_core::engine::selected_workloads(revision, &ctx);
                let found = units
                    .into_iter()
                    .find(|u| u.config.path().to_string() == path);
                Some(found.ok_or_else(|| {
                    Status::not_found(format!("{path} is not on the target {}.", asked.target))
                })?)
            }
        };
        let finished = revision.finished(&ctx, unit).await;
        let finished = finished.map_err(|e| Status::failed_precondition(e.to_string()))?;
        Ok(encoded(finished, unit.is_some()).encode_to_vec())
    }
}

fn known<T>(request: &Request<T>) -> Result<(), Status> {
    let token = request.metadata().get("x-buckle-token");
    match token.is_some_and(|t| t.as_encoded_bytes() == TOKEN.as_bytes()) {
        true => Ok(()),
        false => Err(Status::unauthenticated(
            "A call beside the session needs the token in its metadata `x-buckle-token`.",
        )),
    }
}

#[tonic::async_trait]
impl plugins_server::Plugins for Served {
    type ConnectStream = Stream<v3::ToPlugin>;
    type ReadStream = Stream<v3::Chunk>;

    async fn connect(
        &self,
        request: Request<Streaming<v3::FromPlugin>>,
    ) -> Result<Response<Self::ConnectStream>, Status> {
        let mut said = request.into_inner();
        let first = said.message().await?.and_then(|m| m.message);
        let Some(From::Register(hello)) = first else {
            return Err(Status::invalid_argument("The first message is Register."));
        };
        if hello.token != TOKEN {
            return Err(Status::permission_denied(
                "Register has another token than BUCKLE_TOKEN.",
            ));
        }
        let (session, messages) = mpsc::unbounded_channel();
        let number = {
            let mut state = self.0.state();
            state.number += 1;
            state.session = Some(session);
            state.number
        };
        self.0.tell(To::Welcome(v3::Welcome {
            session: format!("test-{number}"),
            server_version: env!("CARGO_PKG_VERSION").to_owned(),
            standing: "active".into(),
            ..Default::default()
        }));
        let _ = self.0.events.send(Event::Registered(Box::new(hello)));
        let server = self.0.clone();
        tokio::spawn(async move {
            loop {
                let heard = said.message().await;
                if server.state().number != number {
                    return;
                }
                let event = match heard {
                    Ok(Some(v3::FromPlugin { message: Some(m) })) => Event::Said(Box::new(m)),
                    Ok(Some(_)) => continue,
                    Ok(None) | Err(_) => Event::Gone,
                };
                let gone = matches!(event, Event::Gone);
                if let Event::Said(said) = &event
                    && let From::Finished(done) = said.as_ref()
                {
                    server.settle(done);
                }
                if server.events.send(event).is_err() || gone {
                    return;
                }
            }
        });
        let messages = tokio_stream::wrappers::UnboundedReceiverStream::new(messages);
        Ok(Response::new(Box::pin(messages)))
    }

    async fn read(&self, request: Request<v3::Ref>) -> Result<Response<Self::ReadStream>, Status> {
        known(&request)?;
        let asked = request.into_inner();
        let (data, version) = match &asked.what {
            Some(v3::r#ref::What::Rendered(_)) => (self.0.rendered(&asked).await?, 0),
            Some(v3::r#ref::What::State(_)) => {
                let state = self.0.state();
                let kept = state.states.get(&(asked.target, asked.unit));
                let newest = kept.and_then(|v| v.last()).cloned().unwrap_or_default();
                (newest, kept.map_or(0, Vec::len) as u64)
            }
            _ => {
                return Err(Status::unimplemented(
                    "`buckle plugin test` gives a plugin `rendered` and `state`, which is all that a driver of its own needs.",
                ));
            }
        };
        let digest = Digest::of(&data).to_string();
        let mut version = Some(version);
        let all = crate::grpc::chunks(&data, digest).map(move |chunk| {
            chunk.map(|c| v3::Chunk {
                data: c.data,
                total: c.total,
                digest: c.digest,
                version: version.take().unwrap_or_default(),
            })
        });
        Ok(Response::new(Box::pin(all)))
    }

    async fn write(
        &self,
        request: Request<Streaming<v3::Part>>,
    ) -> Result<Response<v3::Kept>, Status> {
        known(&request)?;
        let mut parts = request.into_inner();
        let (mut data, mut digest, mut first) = (Vec::new(), String::new(), None);
        while let Some(part) = parts.message().await? {
            let about = (part.run, part.target, part.unit);
            let Some(v3::part::What::State(version)) = part.what else {
                return Err(Status::unimplemented("Only a state can be kept here."));
            };
            data.extend(version.data);
            digest = version.digest;
            first.get_or_insert((about, version.replaces));
        }
        let Some(((run, target, unit), replaces)) = first else {
            return Err(Status::invalid_argument("nothing was sent"));
        };
        let mut state = self.0.state();
        state.offered += 1;
        if state.holds.as_ref() != Some(&(run, unit.clone())) {
            return Err(Status::permission_denied(format!(
                "Only the run that holds the lock of {unit} may keep its state."
            )));
        }
        if digest != Digest::of(&data).to_string() {
            return Err(Status::data_loss("the state does not match its digest"));
        }
        let outdated = state.outdated;
        if outdated {
            state.refused = Some(data);
            return Err(Status::failed_precondition(
                "Another run has kept a newer state (this is part of the test).",
            ));
        }
        let kept = state.states.entry((target, unit)).or_default();
        if replaces != kept.len() as u64 {
            return Err(Status::failed_precondition(format!(
                "The state offered would replace version {replaces}, and the newest is another."
            )));
        }
        kept.push(data);
        let version = kept.len() as u64;
        Ok(Response::new(v3::Kept { version }))
    }

    async fn credential(&self, _: Request<v3::Claim>) -> Result<Response<v3::Token>, Status> {
        Err(Status::unimplemented(
            "`buckle plugin test` has no tokens to give.",
        ))
    }
}

/// The server as tonic serves it.
pub struct Served(pub Arc<Server>);
