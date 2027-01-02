//! The server's end: the plugin protocol in front of a [`Backend`].

use super::convert::{self, Assigned};
use super::{LOCK, Names, UNLOCK, locked};
use crate::{TOKEN_METADATA_KEY, v1, v3};
use futures::{Stream, StreamExt};
use prost::Message;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tonic::{Code, Request, Response, Status, Streaming};

type Boxed<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;
pub type AgentStream = Boxed<v1::AgentMessage>;
pub type ServerStream = Boxed<v1::ServerMessage>;

/// What a server does, in the words of v1.
#[tonic::async_trait]
pub trait Backend: Clone + Send + Sync + 'static {
    /// How long a plugin has to say who it is.
    fn patience(&self) -> Duration {
        Duration::from_secs(30)
    }

    /// Starts with Hello, and with Welcome or Rejected.
    async fn session(
        &self,
        request: Request<AgentStream>,
    ) -> Result<Response<ServerStream>, Status>;

    async fn revision(
        &self,
        request: Request<v1::FetchRevisionRequest>,
    ) -> Result<Response<Boxed<v1::Chunk>>, Status>;

    async fn secrets(
        &self,
        request: Request<v1::FetchSecretsRequest>,
    ) -> Result<Response<v1::SecretBundle>, Status>;

    async fn identity(
        &self,
        request: Request<v1::IssueIdentityRequest>,
    ) -> Result<Response<v1::IssuedIdentity>, Status>;

    async fn node(
        &self,
        request: Request<v1::NodeOperationRequest>,
    ) -> Result<Response<v1::NodeOperationResult>, Status>;

    /// Puts what a driver of somebody else's says in `steps` into the JSON that
    /// the built-in ones send.
    async fn explained(&self, request: Request<v3::FromPlugin>) -> v3::FromPlugin {
        request.into_inner()
    }

    /// What the server answers itself, in which case the plugin is not asked.
    async fn answered(&self, _request: Request<v3::ToPlugin>) -> Option<v3::FromPlugin> {
        None
    }

    /// What a plugin is given of its target and a unit on it.
    async fn rendered(&self, _request: Request<v3::Ref>) -> Result<v3::RenderedUnit, Status> {
        Err(Status::unimplemented("This server renders nothing."))
    }

    /// The newest state of the unit that the request names.
    async fn state(&self, request: Request<v3::Ref>) -> Result<Response<Boxed<v3::Chunk>>, Status>;

    /// Keeps what a run wrote.
    async fn write(
        &self,
        request: Request<Streaming<v3::Part>>,
    ) -> Result<Response<v3::Kept>, Status>;

    /// Takes a unit's lock, or gives it back.
    async fn hold(
        &self,
        request: Request<v3::Ask>,
        release: bool,
    ) -> Result<Response<v3::Held>, Status>;
}

/// How much of an answer one message holds.
const PART: usize = 256 * 1024;

/// An answer that is at hand as a whole.
fn in_parts(data: Vec<u8>) -> Boxed<v3::Chunk> {
    let total = data.len() as u64;
    let parts: Vec<_> = data.chunks(PART).map(<[u8]>::to_vec).collect();
    let first = parts.is_empty().then(Vec::new);
    let parts = first.into_iter().chain(parts).enumerate();
    Box::pin(futures::stream::iter(parts.map(move |(i, data)| {
        Ok(v3::Chunk {
            data,
            total: if i == 0 { total } else { 0 },
            ..Default::default()
        })
    })))
}

/// Serves plugins.
#[derive(Clone)]
pub struct Bridge<B>(pub B);

/// `message` as if it came with `like`: from the same peer, with the same
/// token.
fn request<T, U>(like: &Request<T>, message: U) -> Request<U> {
    Request::from_parts(like.metadata().clone(), like.extensions().clone(), message)
}

/// What is asked from now on comes with `token`, if there is one.
fn present(asking: &Mutex<Request<()>>, token: &str) {
    if !token.is_empty()
        && let Ok(token) = token.parse()
    {
        super::locked(asking)
            .metadata_mut()
            .insert(TOKEN_METADATA_KEY, token);
    }
}

fn refusal(r: v1::Rejected) -> Status {
    let code = match r.retry {
        true => Code::Unavailable,
        false => Code::PermissionDenied,
    };
    Status::new(code, r.reason)
}

#[tonic::async_trait]
impl<B: Backend> v3::plugins_server::Plugins for Bridge<B> {
    type ConnectStream = Boxed<v3::ToPlugin>;
    type ReadStream = Boxed<v3::Chunk>;

    async fn connect(
        &self,
        request: Request<Streaming<v3::FromPlugin>>,
    ) -> Result<Response<Self::ConnectStream>, Status> {
        let asking = Arc::new(Mutex::new(self::request(&request, ())));
        let (metadata, extensions, mut inbound) = request.into_parts();
        let first = tokio::time::timeout(self.0.patience(), inbound.message())
            .await
            .map_err(|_| Status::unavailable("The plugin did not send Register in time."))??;
        let Some(v3::FromPlugin {
            message: Some(v3::from_plugin::Message::Register(register)),
        }) = first
        else {
            return Err(Status::invalid_argument("A plugin sends Register first."));
        };
        present(&asking, &register.token);
        let names = Arc::new(Names::new(&register.name));
        let hello = convert::from_plugin(
            &names,
            v3::FromPlugin {
                message: Some(v3::from_plugin::Message::Register(register)),
            },
        );

        let (answers, answered) = mpsc::unbounded_channel();
        let asked = Asked {
            backend: self.0.clone(),
            like: asking.clone(),
            answers,
        };
        let (own, owned) = mpsc::unbounded_channel();
        let (server, whom) = (self.0.clone(), asking.clone());
        // It ends with the plugin's messages.
        let inbound = futures::stream::select(
            inbound
                .map(Some)
                .chain(futures::stream::once(async { None })),
            UnboundedReceiverStream::new(owned).map(|message| Some(Ok(message))),
        )
        .take_while(|message| futures::future::ready(message.is_some()))
        .filter_map(futures::future::ready);
        let incoming = {
            let names = names.clone();
            let (backend, like) = (self.0.clone(), asking.clone());
            futures::stream::iter(hello.into_iter().map(Ok)).chain(
                inbound
                    .then(move |message| {
                        let backend = backend.clone();
                        let message = message.map(|message| self::request(&locked(&like), message));
                        async move { Ok(backend.explained(message?).await) }
                    })
                    .map(move |message| match message {
                        Err(status) => vec![Err(status)],
                        Ok(v3::FromPlugin {
                            message: Some(v3::from_plugin::Message::Ask(ask)),
                        }) => {
                            asked.clone().answer(ask);
                            Vec::new()
                        }
                        Ok(message) => convert::from_plugin(&names, message)
                            .into_iter()
                            .map(Ok)
                            .collect(),
                    })
                    .flat_map(futures::stream::iter),
            )
        };
        let incoming: AgentStream = Box::pin(incoming);
        let mut outgoing = self
            .0
            .session(Request::from_parts(metadata, extensions, incoming))
            .await?
            .into_inner();

        let first = match outgoing.next().await {
            None => return Err(Status::unavailable("The server is stopping.")),
            Some(first) => first?,
        };
        match &first.msg {
            Some(v1::server_message::Msg::Rejected(r)) => return Err(refusal(r.clone())),
            // What it asks from now on, it asks as the host it became.
            Some(v1::server_message::Msg::Welcome(w)) => present(&asking, &w.issued_token),
            _ => {}
        }

        let mut assigned = Assigned::default();
        let messages = futures::stream::once(async move { Ok(first) })
            .chain(outgoing)
            .filter_map(move |message| {
                let message = match message {
                    Err(status) => Some(Err(status)),
                    Ok(v1::ServerMessage {
                        msg: Some(v1::server_message::Msg::Rejected(r)),
                    }) => Some(Err(refusal(r))),
                    Ok(message) => assigned.carry(&names, message).map(Ok),
                };
                let (server, own) = (server.clone(), own.clone());
                let whom = self::request(&locked(&whom), ());
                async move {
                    let message = match message? {
                        Ok(message) => message,
                        refused => return Some(refused),
                    };
                    let asked = self::request(&whom, message.clone());
                    match server.answered(asked).await {
                        Some(answer) => own.send(answer).err().map(|_| Ok(message)),
                        None => Some(Ok(message)),
                    }
                }
            });
        let ended = Arc::new(tokio::sync::Notify::new());
        let end = ended.clone();
        // The session ends with its messages, whoever still waits for an
        // answer.
        let messages = messages.chain(
            futures::stream::once(async move {
                end.notify_one();
                None
            })
            .filter_map(|nothing: Option<Result<v3::ToPlugin, Status>>| async move { nothing }),
        );
        let answers = UnboundedReceiverStream::new(answered)
            .map(Ok)
            .take_until(async move { ended.notified().await });
        Ok(Response::new(Box::pin(futures::stream::select(
            messages, answers,
        ))))
    }

    async fn write(
        &self,
        request: Request<Streaming<v3::Part>>,
    ) -> Result<Response<v3::Kept>, Status> {
        self.0.write(request).await
    }

    async fn read(&self, request: Request<v3::Ref>) -> Result<Response<Self::ReadStream>, Status> {
        let reference = request.get_ref().clone();
        let revision = reference.revision;
        match reference.what {
            None => Err(Status::invalid_argument("Say what to read.")),
            Some(v3::r#ref::What::State(_)) => self.0.state(request).await,
            Some(v3::r#ref::What::Rendered(_)) => {
                let data = self.0.rendered(request).await?.encode_to_vec();
                Ok(Response::new(in_parts(data)))
            }
            Some(v3::r#ref::What::Files(_)) => {
                let ask = self::request(&request, v1::FetchRevisionRequest { revision });
                let chunks = self.0.revision(ask).await?.into_inner();
                let chunks = chunks.map(|chunk| {
                    chunk.map(|c| v3::Chunk {
                        data: c.data,
                        total: c.total,
                        digest: c.digest,
                        version: 0,
                    })
                });
                Ok(Response::new(Box::pin(chunks)))
            }
            Some(v3::r#ref::What::Secrets(v3::SecretNames { names })) => {
                let ask = self::request(
                    &request,
                    v1::FetchSecretsRequest {
                        revision,
                        names,
                        target: reference.target,
                        unit: reference.unit,
                    },
                );
                let bundle = self.0.secrets(ask).await?.into_inner();
                let data = convert::secrets(bundle).encode_to_vec();
                Ok(Response::new(in_parts(data)))
            }
        }
    }

    async fn credential(&self, request: Request<v3::Claim>) -> Result<Response<v3::Token>, Status> {
        use v1::IdentityPurpose;
        let claim = request.get_ref().clone();
        let purpose = match claim.purpose.as_str() {
            "" if !claim.audience.is_empty() => IdentityPurpose::Unspecified,
            "read" => IdentityPurpose::Read,
            "deploy" => IdentityPurpose::Deploy,
            "drain" => IdentityPurpose::Drain,
            "acl" => IdentityPurpose::Acl,
            "node" => IdentityPurpose::Node,
            "plan" => IdentityPurpose::Plan,
            "apply" => IdentityPurpose::Apply,
            other => {
                return Err(Status::invalid_argument(format!(
                    "There is no purpose '{other}'."
                )));
            }
        };
        let ask = self::request(
            &request,
            v1::IssueIdentityRequest {
                target: claim.target,
                purpose: purpose as i32,
                revision: claim.revision,
                rollout_id: claim.rollout,
                audience: claim.audience,
                unit: claim.unit,
                run_id: claim.run,
            },
        );
        let issued = self.0.identity(ask).await?.into_inner();
        Ok(Response::new(v3::Token {
            token: issued.token,
            expires_at: issued.expires_at,
            issuer: issued.issuer,
            audience: issued.audience,
            id: issued.id,
        }))
    }
}

/// Answers what a plugin asks for during its session.
#[derive(Clone)]
struct Asked<B> {
    backend: B,
    like: Arc<Mutex<Request<()>>>,
    answers: mpsc::UnboundedSender<v3::ToPlugin>,
}

impl<B: Backend> Asked<B> {
    /// Beside the session, which goes on meanwhile.
    fn answer(self, ask: v3::Ask) {
        tokio::spawn(async move {
            let mut answer = self
                .answered(&ask)
                .await
                .unwrap_or_else(|status| v3::Answer {
                    code: status.code() as i32,
                    error: status.message().to_owned(),
                    ..Default::default()
                });
            answer.id = ask.id;
            let _ = self.answers.send(v3::ToPlugin {
                message: Some(v3::to_plugin::Message::Answer(answer)),
            });
        });
    }

    async fn answered(&self, ask: &v3::Ask) -> Result<v3::Answer, Status> {
        let release = match ask.action.as_str() {
            LOCK => false,
            UNLOCK => true,
            _ => {
                return Ok(v3::Answer {
                    node: Some(self.node(ask).await?),
                    ..Default::default()
                });
            }
        };
        let request = request(&super::locked(&self.like), ask.clone());
        let held = self.backend.hold(request, release).await?.into_inner();
        Ok(v3::Answer {
            held: Some(held),
            ..Default::default()
        })
    }

    async fn node(&self, ask: &v3::Ask) -> Result<v3::Node, Status> {
        let Some(op) = convert::node_op(&ask.action) else {
            return Err(Status::invalid_argument(format!(
                "A plugin cannot ask for '{}'.",
                ask.action
            )));
        };
        let message = v1::NodeOperationRequest {
            cluster: ask.scope.clone().unwrap_or_default().target,
            op: op as i32,
            revision: ask.revision.clone(),
            deadline: ask.deadline,
        };
        let request = request(&super::locked(&self.like), message);
        let done = self.backend.node(request).await?;
        Ok(convert::node(done.into_inner()))
    }
}
