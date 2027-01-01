//! A plugin's end: what the agent does over the plugin protocol.

use super::server::ServerStream;
use super::{LOCK, Names, UNLOCK, convert};
use crate::v3::plugins_client::PluginsClient;
use crate::{v1, v3};
use futures::{Stream, StreamExt};
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tokio::sync::{mpsc, oneshot};
use tonic::transport::Channel;
use tonic::{Code, Request, Response, Status};

/// What a plugin says in a session, in the words of v1.
pub type Said = Pin<Box<dyn Stream<Item = v1::AgentMessage> + Send>>;
type Chunks = Pin<Box<dyn Stream<Item = Result<v1::Chunk, Status>> + Send>>;
type Answered = oneshot::Sender<Result<v3::Answer, Status>>;

/// A type of its own, since the compiler cannot prove a future Send that
/// hands a boxed stream to tonic.
struct Outgoing(Pin<Box<dyn Stream<Item = v3::FromPlugin> + Send>>);

impl Stream for Outgoing {
    type Item = v3::FromPlugin;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.as_mut().poll_next(cx)
    }
}

/// Speaks to a server's [`Bridge`](super::Bridge).
#[derive(Clone)]
pub struct Client {
    inner: PluginsClient<Channel>,
    /// Of the newest session.
    asks: Arc<Mutex<Option<Arc<Asks>>>>,
}

/// What was asked in a session and not yet answered.
struct Asks {
    session: mpsc::UnboundedSender<v3::FromPlugin>,
    /// None once the session has ended.
    waiting: Mutex<Option<HashMap<String, Answered>>>,
    next: AtomicU64,
}

/// Ends with a session, and with it all that waits for an answer.
struct Session(Arc<Asks>);

impl Drop for Session {
    fn drop(&mut self) {
        super::locked(&self.0.waiting).take();
    }
}

impl Asks {
    fn answered(&self, answer: v3::Answer) {
        let waiting = super::locked(&self.waiting)
            .as_mut()
            .and_then(|all| all.remove(&answer.id));
        let Some(waiting) = waiting else {
            return;
        };
        let _ = waiting.send(match Code::from(answer.code) {
            Code::Ok => Ok(answer),
            code => Err(Status::new(code, answer.error)),
        });
    }
}

fn with<T, U>(request: Request<T>, change: impl FnOnce(T) -> U) -> Request<U> {
    let (metadata, extensions, message) = request.into_parts();
    Request::from_parts(metadata, extensions, change(message))
}

/// A refusal for good, as the only message of a session.
fn rejected(status: Status) -> Result<ServerStream, Status> {
    match status.code() {
        Code::PermissionDenied
        | Code::Unauthenticated
        | Code::InvalidArgument
        | Code::FailedPrecondition => {
            let rejected = v1::ServerMessage {
                msg: Some(v1::server_message::Msg::Rejected(v1::Rejected {
                    reason: status.message().to_owned(),
                    retry: false,
                })),
            };
            Ok(Box::pin(futures::stream::iter([Ok(rejected)])))
        }
        _ => Err(status),
    }
}

fn outgoing(
    names: Arc<Names>,
    hello: v1::AgentMessage,
    messages: Said,
    asked: mpsc::UnboundedReceiver<v3::FromPlugin>,
) -> Outgoing {
    let said = futures::stream::iter([hello])
        .chain(messages)
        .filter_map(move |m| std::future::ready(convert::to_server(&names, m)));
    // Nothing is asked before the Register, which is sent with the call.
    Outgoing(Box::pin(futures::stream::select(
        said,
        tokio_stream::wrappers::UnboundedReceiverStream::new(asked),
    )))
}

fn incoming_as_v1(
    names: Arc<Names>,
    session: Session,
    incoming: tonic::Streaming<v3::ToPlugin>,
) -> ServerStream {
    let messages = incoming
        .map(move |message| match message {
            Err(status) => vec![Err(status)],
            Ok(v3::ToPlugin {
                message: Some(v3::to_plugin::Message::Answer(answer)),
            }) => {
                session.0.answered(answer);
                Vec::new()
            }
            Ok(message) => convert::from_server(&names, message)
                .into_iter()
                .map(Ok)
                .collect(),
        })
        .flat_map(futures::stream::iter);
    Box::pin(messages)
}

impl Client {
    pub fn new(channel: Channel) -> Self {
        Self {
            inner: PluginsClient::new(channel),
            asks: Default::default(),
        }
    }

    pub fn max_decoding_message_size(self, limit: usize) -> Self {
        Self {
            inner: self.inner.max_decoding_message_size(limit),
            ..self
        }
    }

    /// Opens a session, which starts with Hello. A server that refuses the
    /// plugin for good answers with Rejected, as its only message.
    pub async fn session(&self, request: Request<Said>) -> Result<Response<ServerStream>, Status> {
        let (metadata, extensions, mut messages) = request.into_parts();
        let hello = messages
            .next()
            .await
            .ok_or_else(|| Status::invalid_argument("a session starts with Hello"))?;
        let name = match &hello.msg {
            Some(v1::agent_message::Msg::Hello(hello)) => hello.host_id.clone(),
            _ => String::new(),
        };
        let names = Arc::new(Names::new(&name));
        let (session, asked) = mpsc::unbounded_channel();
        let session = Session(Arc::new(Asks {
            session,
            waiting: Mutex::new(Some(HashMap::new())),
            next: Default::default(),
        }));
        *super::locked(&self.asks) = Some(session.0.clone());
        let outgoing = outgoing(names.clone(), hello, messages, asked);
        let request = Request::from_parts(metadata, extensions, outgoing);
        let incoming = match self.inner.clone().connect(request).await {
            Ok(response) => response.into_inner(),
            Err(status) => return rejected(status).map(Response::new),
        };
        Ok(Response::new(incoming_as_v1(names, session, incoming)))
    }

    pub async fn fetch_revision(
        &self,
        request: Request<v1::FetchRevisionRequest>,
    ) -> Result<Response<Chunks>, Status> {
        let request = with(request, |r| v3::Ref {
            revision: r.revision,
            what: Some(v3::r#ref::What::Files(v3::Files {})),
            ..Default::default()
        });
        let chunks = self.inner.clone().read(request).await?.into_inner();
        Ok(Response::new(Box::pin(chunks.map(|chunk| {
            chunk.map(|c| v1::Chunk {
                data: c.data,
                total: c.total,
                digest: c.digest,
            })
        }))))
    }

    pub async fn fetch_secrets(
        &self,
        request: Request<v1::FetchSecretsRequest>,
    ) -> Result<Response<v1::SecretBundle>, Status> {
        let request = with(request, |r| v3::Ref {
            revision: r.revision,
            what: Some(v3::r#ref::What::Secrets(v3::SecretNames { names: r.names })),
            target: r.target,
            unit: r.unit,
        });
        let mut chunks = self.inner.clone().read(request).await?.into_inner();
        let mut data = Vec::new();
        while let Some(chunk) = chunks.message().await? {
            data.extend(chunk.data);
        }
        convert::decode_secrets(&data)
            .map(Response::new)
            .map_err(|_| Status::data_loss("the secrets did not arrive whole"))
    }

    pub async fn issue_identity(
        &self,
        request: Request<v1::IssueIdentityRequest>,
    ) -> Result<Response<v1::IssuedIdentity>, Status> {
        use v1::IdentityPurpose;
        let request = with(request, |r| v3::Claim {
            purpose: match r.purpose() {
                IdentityPurpose::Unspecified => "",
                IdentityPurpose::Read => "read",
                IdentityPurpose::Deploy => "deploy",
                IdentityPurpose::Drain => "drain",
                IdentityPurpose::Acl => "acl",
                IdentityPurpose::Node => "node",
                IdentityPurpose::Plan => "plan",
                IdentityPurpose::Apply => "apply",
            }
            .to_owned(),
            target: r.target,
            revision: r.revision,
            rollout: r.rollout_id,
            audience: r.audience,
            unit: r.unit,
            run: r.run_id,
        });
        let token = self.inner.clone().credential(request).await?.into_inner();
        Ok(Response::new(v1::IssuedIdentity {
            token: token.token,
            expires_at: token.expires_at,
            issuer: token.issuer,
            audience: token.audience,
            id: token.id,
        }))
    }

    /// The newest state of a unit.
    pub async fn state(
        &self,
        request: Request<v3::Ref>,
    ) -> Result<Response<tonic::Streaming<v3::Chunk>>, Status> {
        self.inner.clone().read(request).await
    }

    /// Hands over what a run keeps with the server.
    pub async fn write(
        &self,
        request: Request<Vec<v3::Part>>,
    ) -> Result<Response<v3::Kept>, Status> {
        let request = with(request, futures::stream::iter);
        self.inner.clone().write(request).await
    }

    /// Takes a unit's lock for a run that no Apply asked for.
    pub async fn lock(&self, ask: v3::Ask) -> Result<v3::Held, Status> {
        let action = LOCK.to_owned();
        let answer = self.ask(v3::Ask { action, ..ask }).await?;
        Ok(answer.held.unwrap_or_default())
    }

    /// Ends the hold of such a run.
    pub async fn unlock(&self, ask: v3::Ask) -> Result<v3::Held, Status> {
        let action = UNLOCK.to_owned();
        let answer = self.ask(v3::Ask { action, ..ask }).await?;
        Ok(answer.held.unwrap_or_default())
    }

    /// Asks the plugin that serves a cluster for an operation on one of its
    /// nodes.
    pub async fn node_operation(
        &self,
        request: v1::NodeOperationRequest,
    ) -> Result<v1::NodeOperationResult, Status> {
        let ask = v3::Ask {
            action: convert::node_action(request.op()),
            scope: Some(v3::Scope {
                target: request.cluster,
                ..Default::default()
            }),
            revision: request.revision,
            deadline: request.deadline,
            ..Default::default()
        };
        let answer = self.ask(ask).await?;
        Ok(convert::node_v1(answer.node.unwrap_or_default()))
    }

    /// Asks in the current session, and waits for the answer.
    async fn ask(&self, ask: v3::Ask) -> Result<v3::Answer, Status> {
        let away = || Status::unavailable("The server is away.");
        let asks = super::locked(&self.asks).clone().ok_or_else(away)?;
        let id = asks.next.fetch_add(1, Ordering::Relaxed).to_string();
        let (tx, rx) = oneshot::channel();
        super::locked(&asks.waiting)
            .as_mut()
            .ok_or_else(away)?
            .insert(id.clone(), tx);
        let ask = v3::FromPlugin {
            message: Some(v3::from_plugin::Message::Ask(v3::Ask { id, ..ask })),
        };
        asks.session.send(ask).map_err(|_| away())?;
        rx.await.map_err(|_| away())?
    }
}
