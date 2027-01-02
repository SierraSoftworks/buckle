//! The gRPC front end to end with an in-process tonic client.

use super::*;
use crate::clock::TokioClock;
use crate::config::{AgentAuth, AgentsConfig, Registration};
use crate::events::EventBus;
use crate::grpc::SessionGuard;
use crate::rollout::{ControllerDeps, ControllerOptions, Sessions};
use crate::secrets::ServerSecrets;
use crate::source::cache::RevisionCache;
use crate::source::{CommitInfo, RevisionBuilder};
use crate::store::{NewHost, Store};
use async_trait::async_trait;
use buckle_api::HostStatus;
use buckle_core::secrets::InstallKey;
use buckle_proto::bridge::{Client, Said, ServerStream};
use buckle_proto::v1::fleet_client::FleetClient;
use buckle_proto::v1::{
    AgentMessage, Facts, FetchRevisionRequest, FetchSecretsRequest, Hello, IdentityPurpose,
    IssueIdentityRequest, ServerMessage, agent_message, server_message,
};
use buckle_proto::v3;
use futures::StreamExt;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;

/// Says every peer is `tail-1`, carrying `tags` and owned by `user`.
struct FakeWhois {
    tags: Vec<String>,
    user: Option<String>,
}

impl FakeWhois {
    fn tagged(tag: &str) -> Arc<dyn Whois> {
        Arc::new(Self {
            tags: vec![tag.into()],
            user: None,
        })
    }

    fn owned_by(user: &str) -> Arc<dyn Whois> {
        Arc::new(Self {
            tags: vec![],
            user: Some(user.into()),
        })
    }
}

#[async_trait]
impl Whois for FakeWhois {
    fn covers(&self, _peer: &SocketAddr) -> bool {
        true
    }
    async fn whois(&self, _peer: &SocketAddr) -> buckle_core::Result<Option<WhoisIdentity>> {
        Ok(Some(WhoisIdentity {
            node: "tail-1".into(),
            dns_name: Some("tail-1.tail1234.ts.net".into()),
            user: self.user.clone(),
            tags: self.tags.clone(),
        }))
    }
}

fn trusting(tags: &[&str], users: &[&str]) -> crate::config::TailscaleConfig {
    crate::config::TailscaleConfig {
        allowed_tags: tags.iter().map(|s| s.to_string()).collect(),
        allowed_users: users.iter().map(|s| s.to_string()).collect(),
        provisioning: None,
    }
}

struct Server {
    addr: SocketAddr,
    store: Store,
    events: EventBus,
    data: tempfile::TempDir,
    revisions: Arc<RevisionCache>,
    guard: Arc<SessionGuard>,
    upgrades: Arc<crate::upgrades::AgentUpgrades>,
    joins: Arc<crate::join::Joins>,
    node_ops: Arc<crate::node_ops::NodeOps>,
    stacks: crate::stacks::States,
    cancel: CancellationToken,
}

impl Server {
    /// Locks the stack `dns` for a run of `pi-1`, as before an Apply.
    async fn holds(&self, run: &str) {
        let holder = crate::stacks::Holder {
            host: "pi-1".into(),
            run: run.into(),
        };
        let at = chrono::Utc::now();
        let locked = self.stacks.lock("dns", &holder, "apply", "abc", at).await;
        locked.unwrap();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

async fn server(
    registration: Registration,
    whois: Option<Arc<dyn Whois>>,
    auth: Vec<AgentAuth>,
) -> Server {
    server_with(registration, whois, auth, SessionGuard::default()).await
}

async fn server_with(
    registration: Registration,
    whois: Option<Arc<dyn Whois>>,
    auth: Vec<AgentAuth>,
    guard: SessionGuard,
) -> Server {
    server_full(
        registration,
        whois,
        auth,
        guard,
        AgentsConfig {
            tailscale: trusting(&["tag:buckle"], &[]),
            ..Default::default()
        },
    )
    .await
}

async fn server_full(
    registration: Registration,
    whois: Option<Arc<dyn Whois>>,
    auth: Vec<AgentAuth>,
    guard: SessionGuard,
    agents: AgentsConfig,
) -> Server {
    server_signing(registration, whois, auth, guard, agents, None).await
}

/// A server that signs the tokens of stacks' runs with `stack_identity`.
async fn server_signing(
    registration: Registration,
    whois: Option<Arc<dyn Whois>>,
    auth: Vec<AgentAuth>,
    guard: SessionGuard,
    agents: AgentsConfig,
    stack_identity: Option<Arc<crate::stacks::StackIssuer>>,
) -> Server {
    let guard = Arc::new(guard);
    let node_ops = Arc::new(crate::node_ops::NodeOps::default());
    let data = tempfile::tempdir().unwrap();
    let store = Store::in_memory().await.unwrap();
    let sessions = Arc::new(Sessions::new());
    let revisions = Arc::new(RevisionCache::new(data.path()));
    let clock = Arc::new(TokioClock::new());
    let from_files = crate::config::SecretsConfig {
        providers: crate::config::ProvidersConfig {
            file: Some(crate::config::FileProviderConfig {
                root: Some(data.path().join("secrets")),
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let secrets = ServerSecrets::new(&from_files, InstallKey::from_bytes([1; 32]));
    let events = EventBus::default();
    let cancel = CancellationToken::new();
    let (controller, _task) = crate::rollout::spawn(
        ControllerDeps {
            store: store.clone(),
            link: sessions.clone(),
            clock: clock.clone(),
            events: events.clone(),
            revisions: revisions.clone(),
            secrets: secrets.clone(),
            states: None,
            approval_key: [1; 32],
            options: ControllerOptions::default(),
        },
        cancel.clone(),
    )
    .await
    .unwrap();
    let stacks = crate::stacks::States::from_config(
        &crate::config::StacksConfig {
            state: Some(crate::config::StateStoreConfig::Disk {}),
            identity: None,
        },
        store.clone(),
        data.path(),
    )
    .unwrap()
    .unwrap();
    let joins = Arc::new(crate::join::Joins::default());
    let upgrades = Arc::new(crate::upgrades::AgentUpgrades::new(
        sessions.clone(),
        "2.3.0",
    ));
    let service = FleetService {
        schemas_changed: Default::default(),
        store: store.clone(),
        sessions: sessions.clone(),
        controller,
        revisions: revisions.clone(),
        secrets,
        agents: AgentsConfig {
            auth,
            bootstrap_token: Some("boot".into()),
            registration,
            minimum_agent_version: Some("2.0.0".into()),
            ..agents
        },
        whois,
        events: events.clone(),
        clock,
        server_version: "2.0.0-test".into(),
        guard: guard.clone(),
        upgrades: upgrades.clone(),
        joins: joins.clone(),
        identity: Arc::new(
            crate::identity::Issuer::load(
                &data.path().join("identity"),
                &Default::default(),
                "buckle".into(),
            )
            .unwrap(),
        ),
        workload: Default::default(),
        node_ops: node_ops.clone(),
        stacks: Some(stacks.clone()),
        stack_identity,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve(service, listener, None, cancel.clone()));
    Server {
        addr,
        store,
        events,
        data,
        revisions,
        guard,
        upgrades,
        joins,
        node_ops,
        stacks,
        cancel,
    }
}

fn hello(host: &str, token: &str, version: &str) -> AgentMessage {
    AgentMessage {
        msg: Some(agent_message::Msg::Hello(Hello {
            host_id: host.into(),
            agent_version: version.into(),
            token: token.into(),
            platform: "linux".into(),
            arch: "aarch64".into(),
            ..Default::default()
        })),
    }
}

async fn channel(addr: SocketAddr) -> tonic::transport::Channel {
    tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect()
        .await
        .unwrap()
}

async fn client(addr: SocketAddr) -> Client {
    Client::new(channel(addr).await)
}

/// What the server says in a session, read as it comes, as an agent does.
struct Inbound(tokio::sync::mpsc::UnboundedReceiver<Result<ServerMessage, tonic::Status>>);

impl Inbound {
    fn read(mut stream: ServerStream) -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let next = tokio::select! {
                    next = stream.next() => next,
                    _ = tx.closed() => None,
                };
                let Some(next) = next else { break };
                let _ = tx.send(next);
            }
        });
        Self(rx)
    }

    async fn message(&mut self) -> Result<Option<ServerMessage>, tonic::Status> {
        self.0.recv().await.transpose()
    }
}

/// A session of `client` that begins with `first`, and the server's answer.
async fn open_with(
    client: &Client,
    first: AgentMessage,
) -> (
    tokio::sync::mpsc::Sender<AgentMessage>,
    Inbound,
    server_message::Msg,
) {
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    tx.send(first).await.unwrap();
    let request = tonic::Request::new(Box::pin(ReceiverStream::new(rx)) as Said);
    let mut stream = Inbound::read(match client.session(request).await {
        Ok(response) => response.into_inner(),
        Err(status) if status.code() == tonic::Code::Unavailable => {
            let later = buckle_proto::v1::Rejected {
                reason: status.message().to_owned(),
                retry: true,
            };
            Box::pin(futures::stream::iter([Ok(ServerMessage {
                msg: Some(server_message::Msg::Rejected(later)),
            })]))
        }
        Err(status) => panic!("{status:?}"),
    });
    let reply = stream.message().await.unwrap().unwrap().msg.unwrap();
    (tx, stream, reply)
}

async fn open(
    addr: SocketAddr,
    first: AgentMessage,
) -> (
    tokio::sync::mpsc::Sender<AgentMessage>,
    Inbound,
    server_message::Msg,
) {
    open_with(&client(addr).await, first).await
}

fn expect_welcome(m: server_message::Msg) -> buckle_proto::v1::Welcome {
    match m {
        server_message::Msg::Welcome(w) => w,
        other => panic!("expected Welcome, got {other:?}"),
    }
}

fn expect_rejected(m: server_message::Msg) -> buckle_proto::v1::Rejected {
    match m {
        server_message::Msg::Rejected(r) => r,
        other => panic!("expected Rejected, got {other:?}"),
    }
}

#[tokio::test]
async fn bootstrap_enrolment_issues_a_per_host_token() {
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    let (tx, _stream, reply) = open(s.addr, hello("pi-1", "boot", "2.0.0")).await;
    let welcome = expect_welcome(reply);
    assert_eq!(welcome.status, "active");
    assert_eq!(welcome.issued_token.len(), 64);
    let hash = auth::hash_token(&welcome.issued_token);
    let stored = s
        .store
        .call(move |db| db.hosts().by_token_hash(&hash))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.id, "pi-1");
    assert_eq!(stored.platform.as_deref(), Some("linux"));

    // Reports are routed to the store.
    tx.send(AgentMessage {
        msg: Some(agent_message::Msg::Facts(Facts {
            target: String::new(),
            json: br#"{"os":{"family":"debian"}}"#.to_vec(),
            collected_at: None,
        })),
    })
    .await
    .unwrap();
    let mut facts = None;
    for _ in 0..100 {
        facts = s
            .store
            .call(|db| db.hosts().latest_facts("pi-1"))
            .await
            .unwrap();
        if facts.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(facts.unwrap().0["os"]["family"], "debian");
    drop(tx);

    // The issued token identifies the host from then on.
    let (_tx, _s2, reply) = open(s.addr, hello("pi-1", &welcome.issued_token, "2.0.1")).await;
    let again = expect_welcome(reply);
    assert!(again.issued_token.is_empty());
    // The bootstrap token cannot take over an enrolled identity.
    let (_tx, _s3, reply) = open(s.addr, hello("pi-1", "boot", "2.0.0")).await;
    assert!(!expect_rejected(reply).retry);
}

#[tokio::test]
async fn approve_registration_leaves_new_hosts_pending() {
    let s = server(Registration::Approve, None, vec![AgentAuth::Token]).await;
    let (_tx, _stream, reply) = open(s.addr, hello("pi-2", "boot", "2.0.0")).await;
    assert_eq!(expect_welcome(reply).status, "pending");
}

/// A join token from a command for `host` (any host when `None`).
async fn join_token(s: &Server, method: buckle_api::JoinMethod, host: Option<&str>) -> String {
    join_token_with(s, method, host, &[]).await
}

/// [`join_token`], for a command whose host the server gives `server_labels`.
async fn join_token_with(
    s: &Server,
    method: buckle_api::JoinMethod,
    host: Option<&str>,
    server_labels: &[(&str, &str)],
) -> String {
    let ticket = s
        .joins
        .create(
            buckle_api::JoinRequest {
                platform: buckle_api::JoinPlatform::Linux,
                method,
                host_id: host.map(str::to_owned),
                labels: Default::default(),
                server_labels: server_labels
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                tailscale_tags: vec![],
            },
            "ada@example.com",
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let buckle_api::JoinState::Ready { command } = ticket.state else {
        panic!("a token join is ready at once");
    };
    let rest = command.split("--token ").nth(1).unwrap();
    rest.split_whitespace().next().unwrap().to_owned()
}

/// While the fleet reserves a label, a new host is held as pending until
/// the server has a value for it: one from its join command, or one an
/// operator sets. What the host says about itself never counts.
#[rstest::rstest]
#[case::bootstrap_token(None, "pending")]
#[case::join_command_with_the_label(Some(&[("role", "server")][..]), "active")]
#[case::join_command_without_it(Some(&[][..]), "pending")]
#[tokio::test]
async fn a_new_host_waits_for_its_reserved_labels(
    #[case] join: Option<&[(&str, &str)]>,
    #[case] status: &str,
) {
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    build_revision_with(&s, "abc", CLUSTERS).await;
    let token = match join {
        Some(labels) => join_token_with(&s, buckle_api::JoinMethod::Token, None, labels).await,
        None => "boot".to_owned(),
    };
    let mut first = hello("pi-7", &token, "2.0.0");
    if let Some(agent_message::Msg::Hello(h)) = &mut first.msg {
        h.labels = [("role".to_owned(), "server".to_owned())].into();
    }
    let (_tx, _stream, reply) = open(s.addr, first).await;
    let welcome = expect_welcome(reply);
    assert_eq!(welcome.status, status);
    let expected: std::collections::HashMap<String, String> = join
        .unwrap_or_default()
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    assert_eq!(
        welcome.labels, expected,
        "the agent is told what the server set, not its own report back"
    );
}

#[tokio::test]
async fn a_join_token_enrols_its_host_once_without_approval() {
    let s = server(Registration::Approve, None, vec![AgentAuth::Token]).await;
    let token = join_token(&s, buckle_api::JoinMethod::Token, Some("pi-3")).await;
    let (_tx, _stream, reply) = open(s.addr, hello("pi-9", &token, "2.0.0")).await;
    assert!(
        expect_rejected(reply).reason.contains("not recognised"),
        "another host"
    );
    let (_tx, _stream, reply) = open(s.addr, hello("pi-3", &token, "2.0.0")).await;
    let welcome = expect_welcome(reply);
    assert_eq!(
        welcome.status, "active",
        "the admin who made the command approved it"
    );
    assert_eq!(welcome.issued_token.len(), 64);
    let (_tx, _stream, reply) = open(s.addr, hello("pi-4", &token, "2.0.0")).await;
    assert!(!expect_rejected(reply).retry, "used once");
}

#[tokio::test]
async fn a_tailnet_node_with_a_join_token_skips_approval() {
    let s = server(
        Registration::Approve,
        Some(FakeWhois::tagged("tag:buckle")),
        vec![AgentAuth::Tailscale],
    )
    .await;
    let token = join_token(&s, buckle_api::JoinMethod::Token, None).await;
    let (_tx, _stream, reply) = open(s.addr, hello("tail-1", &token, "2.0.0")).await;
    assert_eq!(expect_welcome(reply).status, "active");
}

#[tokio::test]
async fn a_bad_token_is_rejected() {
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    let (_tx, _stream, reply) = open(s.addr, hello("pi-1", "not-a-token", "2.0.0")).await;
    let r = expect_rejected(reply);
    assert!(!r.retry);
    assert!(r.reason.contains("not recognised"));
}

#[tokio::test]
async fn an_agent_older_than_the_minimum_is_rejected_and_can_enrol_once_upgraded() {
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    let (_tx, _stream, reply) = open(s.addr, hello("pi-1", "boot", "1.9.0")).await;
    let r = expect_rejected(reply);
    assert!(!r.retry);
    assert!(r.reason.contains("older"));
    let stored = s.store.call(|db| db.hosts().get("pi-1")).await.unwrap();
    assert!(stored.is_none(), "a refused agent leaves no record behind");

    let (_tx, _stream, reply) = open(s.addr, hello("pi-1", "boot", "2.0.0")).await;
    assert_eq!(expect_welcome(reply).issued_token.len(), 64);
}

#[tokio::test]
async fn the_bootstrap_token_cannot_claim_a_host_registered_over_the_tailnet() {
    // A host the tailnet registered, then the same name over token auth.
    let plain = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    let store = plain.store.clone();
    store
        .call(|db| {
            db.hosts().create(&NewHost {
                id: "tail-1".into(),
                status: HostStatus::Active,
                token_hash: None,
                auth_method: "tailscale".into(),
                at: chrono::Utc::now(),
            })?;
            Ok(())
        })
        .await
        .unwrap();
    let (_tx, _stream, reply) = open(plain.addr, hello("tail-1", "boot", "2.0.0")).await;
    let r = expect_rejected(reply);
    assert!(r.reason.contains("already registered"), "{}", r.reason);
    let host = store
        .call(|db| db.hosts().get("tail-1"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(host.token_hash, None, "no token was issued for it");
}

#[tokio::test]
async fn bootstrap_guesses_are_throttled_per_address() {
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    for _ in 0..crate::grpc::guard::ENROLMENT_ATTEMPTS_PER_MINUTE {
        let (_tx, _stream, reply) = open(s.addr, hello("pi-1", "guess", "2.0.0")).await;
        assert!(expect_rejected(reply).reason.contains("not recognised"));
    }
    // Even the right token waits now.
    let (_tx, _stream, reply) = open(s.addr, hello("pi-1", "boot", "2.0.0")).await;
    let r = expect_rejected(reply);
    assert!(r.retry);
    assert!(r.reason.contains("Too many"), "{}", r.reason);
}

#[tokio::test]
async fn a_stream_that_never_registers_is_closed() {
    let s = server_with(
        Registration::Auto,
        None,
        vec![AgentAuth::Token],
        SessionGuard {
            hello_timeout: std::time::Duration::from_millis(100),
            ..Default::default()
        },
    )
    .await;
    let (_tx, rx) = tokio::sync::mpsc::channel::<buckle_proto::v3::FromPlugin>(1);
    let mut plugins = buckle_proto::v3::plugins_client::PluginsClient::new(channel(s.addr).await);
    let refused = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        plugins.connect(ReceiverStream::new(rx)),
    )
    .await
    .expect("the server answers without a Register")
    .unwrap_err();
    assert_eq!(refused.code(), tonic::Code::Unavailable);
}

#[tokio::test]
async fn closing_a_host_ends_its_live_session() {
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    let (_tx, mut stream, reply) = open(s.addr, hello("pi-1", "boot", "2.0.0")).await;
    expect_welcome(reply);
    assert!(s.guard.sessions.is_live("pi-1"));
    assert!(s.guard.sessions.close("pi-1"));
    assert!(ends(&mut stream).await);
}

async fn fetch_revision_code(addr: SocketAddr, token: &str, revision: &str) -> tonic::Code {
    let client = client(addr).await;
    let mut request = tonic::Request::new(FetchRevisionRequest {
        revision: revision.into(),
    });
    request
        .metadata_mut()
        .insert(buckle_proto::TOKEN_METADATA_KEY, token.parse().unwrap());
    match client.fetch_revision(request).await {
        Ok(mut s) => match s.get_mut().next().await.transpose() {
            Ok(_) => tonic::Code::Ok,
            Err(e) => e.code(),
        },
        Err(e) => e.code(),
    }
}

async fn build_revision(s: &Server, id: &str) -> crate::store::RevisionRecord {
    build_revision_with(s, id, "version: 3\n").await
}

async fn build_revision_with(
    s: &Server,
    id: &str,
    buckle_yaml: &str,
) -> crate::store::RevisionRecord {
    let tree = s.data.path().join(format!("tree-{id}"));
    std::fs::create_dir_all(tree.join("host/m")).unwrap();
    std::fs::write(tree.join("buckle.yaml"), buckle_yaml).unwrap();
    std::fs::write(tree.join("host/m/unit.yaml"), format!("# {id}\n")).unwrap();
    RevisionBuilder::new(s.store.clone(), s.revisions.clone(), EventBus::default())
        .build(
            CommitInfo {
                id: id.into(),
                author: "a".into(),
                message: "m".into(),
                time: chrono::Utc::now(),
            },
            tree,
            "git",
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn only_active_hosts_fetch_and_only_revisions_meant_for_them() {
    let s = server(Registration::Approve, None, vec![AgentAuth::Token]).await;
    let (_tx, _stream, reply) = open(s.addr, hello("pi-1", "boot", "2.0.0")).await;
    let welcome = expect_welcome(reply);
    assert_eq!(welcome.status, "pending");
    let token = welcome.issued_token;
    build_revision(&s, "aaa").await;
    build_revision(&s, "bbb").await;
    s.store
        .call(|db| db.kv().set(crate::store::kv::keys::STABLE_REVISION, "aaa"))
        .await
        .unwrap();

    assert_eq!(
        fetch_revision_code(s.addr, &token, "aaa").await,
        tonic::Code::PermissionDenied,
        "a pending host fetches nothing"
    );
    s.store
        .call(|db| db.hosts().set_status("pi-1", HostStatus::Active))
        .await
        .unwrap();
    assert_eq!(
        fetch_revision_code(s.addr, &token, "aaa").await,
        tonic::Code::Ok
    );
    assert_eq!(
        fetch_revision_code(s.addr, &token, "").await,
        tonic::Code::Ok,
        "none means the one the fleet has settled on"
    );
    assert_eq!(
        fetch_revision_code(s.addr, &token, "bbb").await,
        tonic::Code::PermissionDenied,
        "a revision nobody assigned it"
    );
    s.store
        .call(|db| db.hosts().set_status("pi-1", HostStatus::Paused))
        .await
        .unwrap();
    assert_eq!(
        fetch_revision_code(s.addr, &token, "aaa").await,
        tonic::Code::PermissionDenied,
        "a paused host fetches nothing"
    );
}

/// A tailscaled that cannot be reached (restarted, stale socket).
struct FailingWhois;

#[async_trait]
impl Whois for FailingWhois {
    fn covers(&self, _peer: &SocketAddr) -> bool {
        true
    }
    async fn whois(&self, _peer: &SocketAddr) -> buckle_core::Result<Option<WhoisIdentity>> {
        Err(buckle_core::error::wrap_system(
            std::io::Error::from(std::io::ErrorKind::ConnectionRefused),
            "The local tailscaled could not be asked who a peer is.",
            &[],
        ))
    }
}

#[rstest::rstest]
#[case::tailnet_only(vec![AgentAuth::Tailscale])]
#[case::token_fallback_without_token(vec![AgentAuth::Tailscale, AgentAuth::Token])]
#[tokio::test]
async fn a_failed_whois_is_retried_not_refused(#[case] auth: Vec<AgentAuth>) {
    let s = server(Registration::Auto, Some(Arc::new(FailingWhois)), auth).await;
    let (_tx, _stream, reply) = open(s.addr, hello("tail-1", "", "2.0.0")).await;
    let rejected = expect_rejected(reply);
    assert!(rejected.retry, "a server-side whois failure is retryable");
    assert!(
        rejected.reason.contains("tailscaled"),
        "{}",
        rejected.reason
    );
}

/// A call that cannot be told from whom it comes may be made again; the agent
/// keeps what it has to say.
#[tokio::test]
async fn a_call_is_not_refused_for_good_when_whois_fails() {
    let auth = vec![AgentAuth::Tailscale];
    let s = server(Registration::Auto, Some(Arc::new(FailingWhois)), auth).await;
    let code = fetch_revision_code(s.addr, "", "abc").await;
    assert_eq!(code, tonic::Code::Unavailable);
}

#[rstest::rstest]
#[case::short_name("tail-1")]
#[case::magic_dns("tail-1.tail1234.ts.net")]
#[tokio::test]
async fn whois_authenticates_by_node_name(#[case] claimed: &str) {
    let s = server(
        Registration::Auto,
        Some(FakeWhois::tagged("tag:buckle")),
        vec![AgentAuth::Tailscale, AgentAuth::Token],
    )
    .await;
    let (_tx, _stream, reply) = open(s.addr, hello(claimed, "", "2.0.0")).await;
    assert_eq!(expect_welcome(reply).status, "active");
    let host = s
        .store
        .call(|db| db.hosts().get("tail-1"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(host.auth_method.as_deref(), Some("tailscale"));
    let (_tx, _stream, reply) = open(s.addr, hello("impostor", "", "2.0.0")).await;
    assert!(expect_rejected(reply).reason.contains("tail-1"));
}

#[tokio::test]
async fn a_tailnet_node_cannot_take_over_a_token_enrolled_host_by_name() {
    let s = server(
        Registration::Auto,
        Some(FakeWhois::tagged("tag:buckle")),
        vec![AgentAuth::Tailscale, AgentAuth::Token],
    )
    .await;
    s.store
        .call(|db| {
            db.hosts().create(&NewHost {
                id: "tail-1".into(),
                status: HostStatus::Active,
                token_hash: Some(auth::hash_token("the-host-token")),
                auth_method: "token".into(),
                at: chrono::Utc::now(),
            })?;
            Ok(())
        })
        .await
        .unwrap();
    let (_tx, _stream, reply) = open(s.addr, hello("tail-1", "", "2.0.0")).await;
    assert!(
        expect_rejected(reply).reason.contains("No token"),
        "the node name alone is not enough"
    );
    let (_tx, _stream, reply) = open(s.addr, hello("tail-1", "the-host-token", "2.0.0")).await;
    assert_eq!(expect_welcome(reply).status, "active");
}

#[rstest::rstest]
#[case::tag_without_prefix(FakeWhois::tagged("tag:buckle"), trusting(&["buckle"], &[]), Some("active"))]
#[case::listed_owner(FakeWhois::owned_by("ada@example.com"), trusting(&[], &["ada@example.com"]), Some("active"))]
#[case::other_tag(FakeWhois::tagged("tag:laptop"), trusting(&["tag:buckle"], &[]), None)]
#[case::shared_in_user(FakeWhois::owned_by("eve@elsewhere.example"), trusting(&["tag:buckle"], &["ada@example.com"]), None)]
#[case::nothing_configured(FakeWhois::tagged("tag:buckle"), trusting(&[], &[]), Some("pending"))]
#[tokio::test]
async fn tailnet_nodes_are_trusted_only_by_tag_or_owner(
    #[case] whois: Arc<dyn Whois>,
    #[case] trust: crate::config::TailscaleConfig,
    #[case] expected: Option<&str>,
) {
    let s = server_full(
        Registration::Auto,
        Some(whois),
        vec![AgentAuth::Tailscale],
        SessionGuard::default(),
        AgentsConfig {
            tailscale: trust,
            ..Default::default()
        },
    )
    .await;
    let (_tx, _stream, reply) = open(s.addr, hello("tail-1", "", "2.0.0")).await;
    match expected {
        Some(status) => assert_eq!(expect_welcome(reply).status, status),
        None => {
            assert!(expect_rejected(reply).reason.contains("not trusted"));
            let host = s.store.call(|db| db.hosts().get("tail-1")).await.unwrap();
            assert!(host.is_none(), "an untrusted node is not registered");
        }
    }
}

#[tokio::test]
async fn revisions_stream_in_chunks_with_total_and_digest() {
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    let (_tx, _stream, reply) = open(s.addr, hello("pi-1", "boot", "2.0.0")).await;
    let token = expect_welcome(reply).issued_token;

    let tree = s.data.path().join("tree");
    std::fs::create_dir_all(tree.join("host/m")).unwrap();
    std::fs::write(tree.join("buckle.yaml"), "version: 3\n").unwrap();
    std::fs::write(tree.join("host/m/unit.yaml"), "").unwrap();
    let big: Vec<u8> = (0u64..(2 * 1024 * 1024 + 17))
        .map(|i| (i * 7919 % 251) as u8)
        .collect();
    std::fs::write(tree.join("host/m/blob.bin"), &big).unwrap();
    let builder = RevisionBuilder::new(s.store.clone(), s.revisions.clone(), EventBus::default());
    let rec = builder
        .build(
            CommitInfo {
                id: "abc".into(),
                author: "a".into(),
                message: "m".into(),
                time: chrono::Utc::now(),
            },
            tree,
            "git",
        )
        .await
        .unwrap();
    s.store
        .call(|db| db.kv().set(crate::store::kv::keys::STABLE_REVISION, "abc"))
        .await
        .unwrap();

    let client = client(s.addr).await;
    let mut request = tonic::Request::new(FetchRevisionRequest {
        revision: "abc".into(),
    });
    request
        .metadata_mut()
        .insert(buckle_proto::TOKEN_METADATA_KEY, token.parse().unwrap());
    let mut stream = client.fetch_revision(request).await.unwrap().into_inner();
    let mut bytes = Vec::new();
    let mut first_total = None;
    let mut last_digest = String::new();
    while let Some(chunk) = stream.next().await.transpose().unwrap() {
        first_total.get_or_insert(chunk.total);
        last_digest = chunk.digest.clone();
        bytes.extend_from_slice(&chunk.data);
    }
    assert_eq!(first_total, Some(bytes.len() as u64));
    assert_eq!(last_digest, rec.tarball_digest.clone().unwrap());
    assert_eq!(buckle_core::Digest::of(&bytes).to_string(), last_digest);

    let anonymous = client
        .fetch_revision(tonic::Request::new(FetchRevisionRequest {
            revision: "abc".into(),
        }))
        .await
        .err()
        .unwrap();
    assert_eq!(anonymous.code(), tonic::Code::Unauthenticated);
}

/// The next Ack on `stream`, skipping other messages.
async fn next_ack(stream: &mut Inbound) -> Vec<u64> {
    loop {
        let m = tokio::time::timeout(std::time::Duration::from_secs(10), stream.message())
            .await
            .expect("an ack in time")
            .unwrap()
            .expect("the stream is open");
        if let Some(server_message::Msg::Ack(a)) = m.msg {
            return a.report_ids;
        }
    }
}

fn apply_event(digest: &str, event: buckle_core::engine::ApplyEvent) -> AgentMessage {
    AgentMessage {
        msg: Some(agent_message::Msg::Apply(buckle_proto::v1::ApplyEvent {
            revision: "r1".into(),
            plan_digest: digest.into(),
            event_json: serde_json::to_vec(&event).unwrap(),
            ..Default::default()
        })),
    }
}

async fn next_progress(
    rx: &mut tokio::sync::broadcast::Receiver<buckle_api::LiveEvent>,
) -> buckle_api::RunProgress {
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("a live event")
            .expect("the bus is open");
        if let buckle_api::LiveEvent::RunProgress { progress } = event {
            return progress;
        }
    }
}

#[tokio::test]
async fn apply_events_open_a_run_that_the_result_completes() {
    use buckle_core::engine::ApplyEvent;
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    let mut live = s.events.subscribe();
    let (tx, mut stream, reply) = open(s.addr, hello("pi-1", "boot", "2.0.0")).await;
    expect_welcome(reply);
    tx.send(apply_event(
        "d1",
        ApplyEvent::ModuleStarted { module: "m".into() },
    ))
    .await
    .unwrap();
    let first = next_progress(&mut live).await;
    assert_eq!(first.module.as_deref(), Some("m"));
    assert_eq!(first.module_state, Some(buckle_api::ModuleState::Running));
    tx.send(apply_event(
        "d1",
        ApplyEvent::StepStarted {
            module: "m".into(),
            task_id: "t".into(),
            id: "file.copy[/x]".into(),
            kind: "file.copy".into(),
        },
    ))
    .await
    .unwrap();
    let step = next_progress(&mut live).await;
    assert_eq!(step.run_id, first.run_id, "one run for the apply");
    assert_eq!(step.step.as_deref(), Some("file.copy[/x]"));
    assert_eq!(step.step_state, Some(buckle_api::StepState::Running));

    let run_id = first.run_id.clone();
    let open_run = s
        .store
        .call(|db| db.runs().open_for_host("pi-1"))
        .await
        .unwrap()
        .expect("a running run");
    assert_eq!(open_run.id, run_id);
    let events = s
        .store
        .call(move |db| db.runs().events(&open_run.id))
        .await
        .unwrap();
    assert_eq!(events.len(), 2);

    tx.send(AgentMessage {
        msg: Some(agent_message::Msg::Result(buckle_proto::v1::ApplyResult {
            revision: "r1".into(),
            plan_digest: "d1".into(),
            succeeded: false,
            error: "boom".into(),
            report_id: 9,
            outcome_json: br#"{"plan_digest":"d1","succeeded":false,"changes":0,"removals":0,"duration_ms":5,"module_results":[],"failed_module":"m","rolled_back_modules":[],"not_started":[],"health":null,"error":"boom","error_detail":{"kind":"user","message":"boom","advice":["try again"]}}"#.to_vec(),
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    assert_eq!(next_ack(&mut stream).await, vec![9]);
    let done = next_progress(&mut live).await;
    assert_eq!(done.run_id, run_id);
    assert_eq!(done.run_state, buckle_api::RunState::Failed);
    assert_eq!(
        done.error.map(|e| e.advice),
        Some(vec!["try again".to_string()])
    );
    let (open, runs) = s
        .store
        .call(|db| {
            Ok((
                db.runs().open_for_host("pi-1")?,
                db.runs().for_host("pi-1", 10)?,
            ))
        })
        .await
        .unwrap();
    assert!(open.is_none(), "the result closed the run");
    assert_eq!(runs.len(), 1, "the result completed the open run");
    assert_eq!(runs[0].id, run_id);
    assert!(runs[0].outcome_json.is_some());

    // The next apply of another plan is a new run.
    tx.send(apply_event(
        "d2",
        ApplyEvent::ModuleStarted { module: "m".into() },
    ))
    .await
    .unwrap();
    assert_ne!(next_progress(&mut live).await.run_id, run_id);
}

#[tokio::test]
async fn health_readings_belong_to_the_rollout_that_applied_their_revision() {
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    let mut live = s.events.subscribe();
    let (tx, _stream, reply) = open(s.addr, hello("pi-1", "boot", "2.0.0")).await;
    expect_welcome(reply);
    tx.send(module_started("d1")).await.unwrap();
    let run = next_progress(&mut live).await.run_id;
    s.store
        .call(move |db| db.runs().set_rollout(&run, "ro-1"))
        .await
        .unwrap();
    tx.send(AgentMessage {
        msg: Some(agent_message::Msg::Health(buckle_proto::v1::HealthReport {
            scope: buckle_proto::v1::HealthScope::Drift as i32,
            revision: "r1".into(),
            results: vec![buckle_proto::v1::HealthResult {
                module: "m".into(),
                check: "api".into(),
                kind: "http".into(),
                required: true,
                passed: false,
                reason: "503".into(),
                ..Default::default()
            }],
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    let checks = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let checks = s
                .store
                .call(|db| db.health().checks("pi-1", None))
                .await
                .unwrap();
            if !checks.is_empty() {
                return checks;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the readings are stored");
    assert_eq!(checks[0].status, "fail");
    let epoch = &checks[0].history[0];
    assert_eq!(
        (epoch.rollout_id.as_deref(), epoch.revision.as_str()),
        (Some("ro-1"), "r1")
    );
    let events = s
        .store
        .call(|db| db.health().for_host("pi-1", 10))
        .await
        .unwrap();
    assert_eq!(events[0].rollout.as_deref(), Some("ro-1"));
}

/// Once a workload's removal applies, readings of it (taken at the revision
/// still applied while its rollout finishes) are dropped rather than stored
/// as failures; the target's other readings still count.
#[tokio::test]
async fn readings_of_a_removed_workload_are_not_stored() {
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    let (tx, _stream, reply) = open(s.addr, hello("pi-1", "boot", "2.0.0")).await;
    expect_welcome(reply);
    s.store
        .call(|db| {
            db.placements().put(&crate::store::PlacementRecord {
                target: "pi-1".into(),
                unit: "nomad/kept".into(),
                inputs: "digest".into(),
                revision: "r1".into(),
                rollout: None,
                at: None,
            })
        })
        .await
        .unwrap();
    let reading = |module: &str, passed: bool| buckle_proto::v1::HealthResult {
        module: module.into(),
        check: "job".into(),
        kind: "nomad.job".into(),
        required: true,
        passed,
        reason: if passed { "" } else { "not registered" }.into(),
        ..Default::default()
    };
    tx.send(AgentMessage {
        msg: Some(agent_message::Msg::Health(buckle_proto::v1::HealthReport {
            scope: buckle_proto::v1::HealthScope::Drift as i32,
            revision: "r1".into(),
            results: vec![reading("gone", false), reading("kept", true)],
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    let checks = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let checks = s
                .store
                .call(|db| db.health().checks("pi-1", None))
                .await
                .unwrap();
            if !checks.is_empty() {
                return checks;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the readings are stored");
    assert_eq!(
        checks.iter().map(|c| c.module.as_str()).collect::<Vec<_>>(),
        vec!["kept"]
    );
    let host = s
        .store
        .call(|db| db.hosts().get("pi-1"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(host.health, buckle_api::HealthSummary::Healthy);
}

/// A cluster is watched at one revision. A unit that has not come to it yet
/// differs from it without anyone having changed it.
#[tokio::test]
async fn a_unit_behind_the_watched_revision_has_not_drifted() {
    use buckle_core::plan::{
        Diff, ModulePlan, Plan, Planned, ResourceKey, RevisionId, Step, TaskRef,
    };
    let (s, token) = identity_host(&[("role", "server"), ("nomad", "true")]).await;
    s.store
        .call(|db| {
            for (unit, revision) in [("app", "abc"), ("behind", "old")] {
                db.placements().put(&crate::store::PlacementRecord {
                    target: "home-nomad".into(),
                    unit: format!("nomad/{unit}"),
                    inputs: "digest".into(),
                    revision: revision.into(),
                    rollout: None,
                    at: None,
                })?;
            }
            Ok(())
        })
        .await
        .unwrap();
    let (tx, _stream, reply) = open(s.addr, hello("pi-1", &token, "2.0.0")).await;
    expect_welcome(reply);

    let changed = |unit: &str| ModulePlan {
        module: unit.into(),
        needs: vec![],
        steps: vec![Step {
            task: TaskRef {
                module: unit.into(),
                id: "job".into(),
                kind: "nomad.job".into(),
                name: None,
            },
            resource: ResourceKey::new(unit, "nomad.job", unit),
            planned: Planned::change(Diff::Update {
                summary: "count".into(),
                unified: None,
            }),
            locks: vec![],
            notifies: vec![],
            always_runs: false,
            removal: Default::default(),
            facts: None,
            display: None,
        }],
        handlers: vec![],
        provides_facts: vec![],
    };
    let plan = Plan::new(
        RevisionId::new("abc"),
        "home-nomad",
        vec![changed("app"), changed("behind")],
        vec![],
        vec![],
    );
    let found = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            // Only the steward's report counts, and the lease follows the
            // Welcome.
            tx.send(AgentMessage {
                msg: Some(agent_message::Msg::Drift(buckle_proto::v1::Drift {
                    revision: "abc".into(),
                    plan_digest: "digest".into(),
                    changes: 2,
                    plan_json: serde_json::to_vec(&plan).unwrap(),
                    target: "home-nomad".into(),
                    ..Default::default()
                })),
            })
            .await
            .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let found = s.store.call(|db| db.drift().for_host("home-nomad"));
            let found = found.await.unwrap();
            if !found.is_empty() {
                return found;
            }
        }
    })
    .await
    .expect("the drift is stored");
    let units: Vec<&str> = found.iter().map(|i| i.module.as_str()).collect();
    assert_eq!(units, ["app"]);
}

/// A host hears which of its modules are suspended as soon as it connects,
/// and what their checks report is stored as paused: nothing fails.
#[tokio::test]
async fn a_suspended_module_is_named_in_the_welcome_and_its_checks_read_paused() {
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    let (tx, _stream, reply) = open(s.addr, hello("pi-1", "boot", "2.0.0")).await;
    let welcome = expect_welcome(reply);
    assert!(welcome.paused_modules.is_empty());
    drop(tx);
    s.store
        .call(|db| {
            db.paused().set(&buckle_api::PausedUnit {
                target: "pi-1".into(),
                unit: "web".into(),
                note: "disk swap".into(),
                by: "alice".into(),
                at: chrono::Utc::now(),
                review_at: None,
            })
        })
        .await
        .unwrap();
    let (tx, _stream, reply) = open(s.addr, hello("pi-1", &welcome.issued_token, "2.0.0")).await;
    assert_eq!(expect_welcome(reply).paused_modules, vec!["web"]);

    tx.send(AgentMessage {
        msg: Some(agent_message::Msg::Health(buckle_proto::v1::HealthReport {
            scope: buckle_proto::v1::HealthScope::Drift as i32,
            revision: "r1".into(),
            results: vec![buckle_proto::v1::HealthResult {
                module: "web".into(),
                check: "api".into(),
                kind: "http".into(),
                required: true,
                passed: false,
                unknown: true,
                paused: true,
                reason: "paused".into(),
                ..Default::default()
            }],
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    let checks = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let checks = s
                .store
                .call(|db| db.health().checks("pi-1", None))
                .await
                .unwrap();
            if !checks.is_empty() {
                return checks;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the readings are stored");
    assert_eq!(checks[0].status, "paused");
    let host = s
        .store
        .call(|db| db.hosts().get("pi-1"))
        .await
        .unwrap()
        .unwrap();
    assert_ne!(host.health, buckle_api::HealthSummary::Failing);
}

fn module_started(digest: &str) -> AgentMessage {
    apply_event(
        digest,
        buckle_core::engine::ApplyEvent::ModuleStarted { module: "m".into() },
    )
}

fn result_for(digest: &str, report_id: u64) -> AgentMessage {
    AgentMessage {
        msg: Some(agent_message::Msg::Result(buckle_proto::v1::ApplyResult {
            revision: "r1".into(),
            plan_digest: digest.into(),
            succeeded: true,
            report_id,
            ..Default::default()
        })),
    }
}

async fn run_of(s: &Server, id: &str) -> crate::store::RunRecord {
    let id = id.to_owned();
    s.store
        .call(move |db| db.runs().get("pi-1", &id))
        .await
        .unwrap()
        .expect("the run")
}

fn with_unreported(mut hello: AgentMessage, revisions: &[&str]) -> AgentMessage {
    if let Some(agent_message::Msg::Hello(h)) = &mut hello.msg {
        h.unreported_apply_revisions = revisions.iter().map(|r| r.to_string()).collect();
    }
    hello
}

#[tokio::test]
async fn a_new_session_closes_a_run_it_does_not_report_and_a_reapply_gets_a_fresh_run() {
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    let mut live = s.events.subscribe();
    let (tx, stream, reply) = open(s.addr, hello("pi-1", "boot", "2.0.0")).await;
    let token = expect_welcome(reply).issued_token;
    tx.send(module_started("d1")).await.unwrap();
    let first = next_progress(&mut live).await.run_id;
    drop((tx, stream));

    // The agent restarted: its Hello names no unreported apply.
    let (tx, _stream, reply) = open(s.addr, hello("pi-1", &token, "2.0.0")).await;
    expect_welcome(reply);
    let closed = next_progress(&mut live).await;
    assert_eq!(closed.run_id, first);
    assert_eq!(closed.run_state, buckle_api::RunState::Failed);
    let abandoned = run_of(&s, &first).await;
    assert_eq!(abandoned.outcome, "failed");
    assert_eq!(abandoned.error.as_deref(), Some(crate::store::ABANDONED));

    // Re-applying the same plan is a new run, not the first attempt's.
    tx.send(module_started("d1")).await.unwrap();
    let second = next_progress(&mut live).await.run_id;
    assert_ne!(second, first);
}

#[tokio::test]
async fn a_new_session_keeps_a_run_it_reports_as_still_running() {
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    let mut live = s.events.subscribe();
    let (tx, stream, reply) = open(s.addr, hello("pi-1", "boot", "2.0.0")).await;
    let token = expect_welcome(reply).issued_token;
    tx.send(module_started("d1")).await.unwrap();
    let first = next_progress(&mut live).await.run_id;
    drop((tx, stream));
    let (tx, _stream, reply) = open(
        s.addr,
        with_unreported(hello("pi-1", &token, "2.0.0"), &["r1"]),
    )
    .await;
    expect_welcome(reply);
    tx.send(module_started("d1")).await.unwrap();
    assert_eq!(
        next_progress(&mut live).await.run_id,
        first,
        "the same run goes on"
    );
    assert!(run_of(&s, &first).await.is_running());
}

/// Who ran the local run `run_id`, as agents report it.
fn ran_locally(run_id: &str) -> Option<buckle_proto::v1::LocalOrigin> {
    Some(buckle_proto::v1::LocalOrigin {
        run_id: run_id.into(),
        uid: 0,
        user: "root".into(),
        pid: 4242,
    })
}

fn local_started(run_id: &str) -> AgentMessage {
    let mut event = module_started("local-plan");
    if let Some(agent_message::Msg::Apply(e)) = &mut event.msg {
        e.local = ran_locally(run_id);
    }
    event
}

fn local_result(run_id: &str, report_id: u64) -> AgentMessage {
    let mut result = result_for("local-plan", report_id);
    if let Some(agent_message::Msg::Result(r)) = &mut result.msg {
        r.changes = 2;
        r.local = ran_locally(run_id);
    }
    result
}

#[tokio::test]
async fn a_local_apply_is_recorded_with_who_ran_it_and_is_no_rollout_s_run() {
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    let mut live = s.events.subscribe();
    let (tx, mut stream, reply) = open(s.addr, hello("pi-1", "boot", "2.0.0")).await;
    expect_welcome(reply);
    // A rollout's apply is recorded and still open.
    tx.send(module_started("d1")).await.unwrap();
    let rollout_run = next_progress(&mut live).await.run_id;

    tx.send(local_started("local-1")).await.unwrap();
    assert_eq!(next_progress(&mut live).await.run_id, "local-1");
    tx.send(local_result("local-1", 21)).await.unwrap();
    assert_eq!(next_ack(&mut stream).await, vec![21]);
    let done = next_progress(&mut live).await;
    assert_eq!(
        (done.run_id.as_str(), done.run_state),
        ("local-1", buckle_api::RunState::Succeeded)
    );

    let local = run_of(&s, "local-1").await;
    assert_eq!(
        (
            local.outcome.as_str(),
            local.changes,
            local.local.as_deref(),
            local.rollout.as_deref()
        ),
        ("succeeded", 2, Some("root"), None)
    );
    let key = crate::rollout::pending_report_key("pi-1", 21, "local-1");
    let (open, latest, pending, audit) = s
        .store
        .call(move |db| {
            Ok((
                db.runs().open_for_host("pi-1")?,
                db.runs().latest_for_host("pi-1")?,
                db.kv().get(&key)?,
                db.audit()
                    .list(&crate::store::AuditFilter {
                        limit: 100,
                        ..Default::default()
                    })?
                    .0,
            ))
        })
        .await
        .unwrap();
    assert_eq!(
        (open.map(|r| r.id), latest.map(|r| r.id)),
        (Some(rollout_run.clone()), Some(rollout_run)),
        "the host's apply for its rollout is still the open and the latest one"
    );
    assert_eq!(pending, None, "no rollout reacts to a local result");
    let entry = audit
        .iter()
        .find(|e| e.action == "host.apply.local")
        .expect("audited");
    assert_eq!(entry.actor, "root@pi-1");
    assert_eq!(entry.subject.as_deref(), Some("pi-1"));

    // The agent sends an unacknowledged result again: nothing is doubled.
    tx.send(local_result("local-1", 21)).await.unwrap();
    assert_eq!(next_ack(&mut stream).await, vec![21]);
    let (runs, total) = s
        .store
        .call(|db| db.runs().page("pi-1", None, 10))
        .await
        .unwrap();
    assert_eq!((runs.len(), total), (2, 2));
}

#[tokio::test]
async fn a_local_report_never_touches_a_run_that_is_not_a_local_one() {
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    let mut live = s.events.subscribe();
    let (tx, mut stream, reply) = open(s.addr, hello("pi-1", "boot", "2.0.0")).await;
    expect_welcome(reply);
    tx.send(module_started("d1")).await.unwrap();
    let rollout_run = next_progress(&mut live).await.run_id;

    tx.send(local_started(&rollout_run)).await.unwrap();
    tx.send(local_result(&rollout_run, 31)).await.unwrap();
    assert_eq!(
        next_ack(&mut stream).await,
        vec![31],
        "acknowledged, so the agent stops sending it"
    );
    let run = run_of(&s, &rollout_run).await;
    assert!(run.is_running() && run.local.is_none(), "{run:?}");
    let id = rollout_run.clone();
    let events = s.store.call(move |db| db.runs().events(&id)).await.unwrap();
    assert_eq!(events.len(), 1, "only the rollout's own event");
}

#[rstest::rstest]
#[case::still_running(&["local-1"], true)]
#[case::gone(&[], false)]
#[tokio::test]
async fn a_new_session_closes_the_local_runs_it_does_not_report(
    #[case] unreported: &[&str],
    #[case] running: bool,
) {
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    let mut live = s.events.subscribe();
    let (tx, stream, reply) = open(s.addr, hello("pi-1", "boot", "2.0.0")).await;
    let token = expect_welcome(reply).issued_token;
    tx.send(local_started("local-1")).await.unwrap();
    next_progress(&mut live).await;
    drop((tx, stream));
    let mut again = hello("pi-1", &token, "2.0.0");
    if let Some(agent_message::Msg::Hello(h)) = &mut again.msg {
        h.unreported_local_runs = unreported.iter().map(|r| r.to_string()).collect();
    }
    let (_tx, _stream, reply) = open(s.addr, again).await;
    expect_welcome(reply);
    let run = run_of(&s, "local-1").await;
    assert_eq!(run.is_running(), running, "{run:?}");
}

#[rstest::rstest]
#[case::allowed(crate::config::Switch::On)]
#[case::turned_off(crate::config::Switch::Off)]
#[tokio::test]
async fn the_welcome_says_whether_hosts_may_apply_locally(#[case] apply: crate::config::Switch) {
    let s = server_full(
        Registration::Auto,
        None,
        vec![AgentAuth::Token],
        SessionGuard::default(),
        AgentsConfig {
            local_runs: crate::config::LocalRunsConfig { apply },
            ..Default::default()
        },
    )
    .await;
    let (_tx, _stream, reply) = open(s.addr, hello("pi-1", "boot", "2.0.0")).await;
    let policy = expect_welcome(reply).local_runs.expect("always sent");
    assert_eq!(policy.apply_off, apply == crate::config::Switch::Off);
}

#[tokio::test]
async fn a_result_for_another_plan_closes_the_open_run_which_its_own_result_still_completes() {
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    let mut live = s.events.subscribe();
    let (tx, mut stream, reply) = open(s.addr, hello("pi-1", "boot", "2.0.0")).await;
    expect_welcome(reply);
    tx.send(module_started("d1")).await.unwrap();
    let open_run = next_progress(&mut live).await.run_id;
    tx.send(result_for("d2", 1)).await.unwrap();
    assert_eq!(next_ack(&mut stream).await, vec![1]);
    let abandoned = run_of(&s, &open_run).await;
    assert_eq!(abandoned.error.as_deref(), Some(crate::store::ABANDONED));
    // Its own result, late, still completes it.
    tx.send(result_for("d1", 2)).await.unwrap();
    assert_eq!(next_ack(&mut stream).await, vec![2]);
    let done = run_of(&s, &open_run).await;
    assert_eq!(done.outcome, "succeeded");
    assert_eq!(done.error, None);
}

#[tokio::test]
async fn an_apply_result_larger_than_tonics_default_limit_is_accepted() {
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    let (tx, mut stream, reply) = open(s.addr, hello("pi-1", "boot", "2.0.0")).await;
    expect_welcome(reply);
    // A host with thousands of steps: well over tonic's 4 MiB default.
    let outcome = serde_json::json!({ "padding": "x".repeat(6 * 1024 * 1024) });
    tx.send(AgentMessage {
        msg: Some(agent_message::Msg::Result(buckle_proto::v1::ApplyResult {
            revision: "r1".into(),
            plan_digest: "d1".into(),
            succeeded: true,
            report_id: 7,
            outcome_json: serde_json::to_vec(&outcome).unwrap(),
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    assert_eq!(next_ack(&mut stream).await, vec![7]);
}

#[tokio::test]
async fn durable_reports_are_acknowledged_and_stored_once() {
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    let (tx, mut stream, reply) = open(s.addr, hello("pi-1", "boot", "2.0.0")).await;
    expect_welcome(reply);
    let result = AgentMessage {
        msg: Some(agent_message::Msg::Result(buckle_proto::v1::ApplyResult {
            revision: "r1".into(),
            plan_digest: "d1".into(),
            succeeded: true,
            applied_revision: "r1".into(),
            report_id: 42,
            ..Default::default()
        })),
    };
    tx.send(result.clone()).await.unwrap();
    assert_eq!(next_ack(&mut stream).await, vec![42]);
    // A re-send (after a reconnect) is acknowledged again but stored once.
    tx.send(result).await.unwrap();
    assert_eq!(next_ack(&mut stream).await, vec![42]);
    let runs = s
        .store
        .call(|db| db.runs().for_host("pi-1", 10))
        .await
        .unwrap();
    assert_eq!(runs.len(), 1);

    let rollback = AgentMessage {
        msg: Some(agent_message::Msg::Rollback(
            buckle_proto::v1::LocalRollback {
                from_revision: "r1".into(),
                to_revision: "r0".into(),
                reason: "cut off".into(),
                succeeded: false,
                rollback_error: "apt is locked".into(),
                report_id: 43,
                ..Default::default()
            },
        )),
    };
    tx.send(rollback.clone()).await.unwrap();
    assert_eq!(next_ack(&mut stream).await, vec![43]);
    tx.send(rollback).await.unwrap();
    assert_eq!(next_ack(&mut stream).await, vec![43]);
    let audits = s
        .store
        .call(|db| db.audit().for_subject("pi-1", 100))
        .await
        .unwrap();
    let rollbacks: Vec<_> = audits
        .iter()
        .filter(|a| a.action == "host.local_rollback")
        .collect();
    assert_eq!(rollbacks.len(), 1, "one audit row per report");
    assert!(rollbacks[0].message.contains("apt is locked"));
    assert!(rollbacks[0].message.contains("needs attention"));
    // Acked only after the controller saved its reaction, which removes the
    // pending copy kept for replay.
    let pending = s
        .store
        .call(|db| {
            db.kv()
                .with_prefix(crate::store::kv::keys::PENDING_REPORT_PREFIX)
        })
        .await
        .unwrap();
    assert!(pending.is_empty(), "{pending:?}");
}

/// A re-sent durable report that is still pending (stored, but the
/// controller never saved its reaction, e.g. the server stopped in between)
/// is handed to the controller again rather than dropped as a duplicate,
/// and acknowledged once its reaction is saved.
#[tokio::test]
async fn a_resent_report_still_pending_reaches_the_controller_again() {
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    let (tx, mut stream, reply) = open(s.addr, hello("pi-1", "boot", "2.0.0")).await;
    expect_welcome(reply);
    let result = buckle_proto::v1::ApplyResult {
        revision: "r1".into(),
        plan_digest: "d1".into(),
        succeeded: true,
        applied_revision: "r1".into(),
        report_id: 9,
        ..Default::default()
    };
    // As if an earlier arrival was stored and the server stopped before the
    // controller reacted: the arrival is recorded and the copy is pending.
    let msg = agent_message::Msg::Result(result.clone());
    let (key, value) = (
        crate::rollout::pending_report_key("pi-1", 9, ""),
        crate::rollout::encode_pending_report("pi-1", 9, &msg),
    );
    let now = chrono::Utc::now();
    s.store
        .call(move |db| {
            db.reports()
                .first_arrival("pi-1", 9, "", "apply_result", now)?;
            db.kv().set(&key, &value)
        })
        .await
        .unwrap();
    tx.send(AgentMessage {
        msg: Some(agent_message::Msg::Result(result)),
    })
    .await
    .unwrap();
    assert_eq!(next_ack(&mut stream).await, vec![9]);
    let pending = s
        .store
        .call(|db| {
            db.kv()
                .with_prefix(crate::store::kv::keys::PENDING_REPORT_PREFIX)
        })
        .await
        .unwrap();
    assert!(
        pending.is_empty(),
        "the controller consumed it: {pending:?}"
    );
}

async fn wait_upgrade(
    s: &Server,
    what: &str,
    pred: impl Fn(Option<buckle_api::AgentUpgrade>) -> bool,
) {
    for _ in 0..100 {
        if pred(s.upgrades.get("pi-1")) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("{what}: {:?}", s.upgrades.get("pi-1"));
}

async fn next_upgrade(stream: &mut Inbound) -> buckle_proto::v1::Upgrade {
    loop {
        match stream.message().await.unwrap().unwrap().msg {
            Some(server_message::Msg::Upgrade(u)) => return u,
            Some(_) => continue,
            None => panic!("the stream ended"),
        }
    }
}

/// An agent of Buckle 2 speaks the protocol of Buckle 2. It is there to be
/// upgraded: it is told nothing else, and what it says of the host is not
/// taken for what Buckle 3 would find.
#[tokio::test]
async fn an_agent_of_buckle_2_can_only_be_upgraded() {
    let (s, token) = identity_host(&[("role", "server"), ("nomad", "true")]).await;
    let connection = || async {
        s.store
            .call(|db| db.hosts().get("pi-1"))
            .await
            .unwrap()
            .unwrap()
            .connection
    };
    let mut old = FleetClient::new(channel(s.addr).await);
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    tx.send(hello("pi-1", &token, "2.24.1")).await.unwrap();
    let stream = old.session(ReceiverStream::new(rx)).await.unwrap();
    let mut stream = Inbound::read(Box::pin(stream.into_inner()));
    let welcome = expect_welcome(stream.message().await.unwrap().unwrap().msg.unwrap());
    assert_eq!(
        (welcome.stable_revision.as_str(), welcome.secrets),
        ("", None)
    );
    assert_eq!(connection().await, buckle_api::Connection::Outdated);

    tx.send(AgentMessage {
        msg: Some(agent_message::Msg::Facts(Facts {
            json: br#"{"os": {"name": "from-2"}}"#.to_vec(),
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    s.upgrades
        .request("pi-1", Some("2.24.1"), None, "ben", chrono::Utc::now())
        .unwrap();
    let first = stream.message().await.unwrap().unwrap().msg.unwrap();
    assert!(
        matches!(first, server_message::Msg::Upgrade(_)),
        "{first:?}"
    );
    let facts = s
        .store
        .call(|db| db.hosts().facts_or_null("pi-1"))
        .await
        .unwrap();
    assert!(!facts.to_string().contains("from-2"), "{facts}");
    drop((tx, stream));

    let (_tx, _stream, reply) = open(s.addr, hello("pi-1", &token, "3.0.0")).await;
    assert_eq!(expect_welcome(reply).stable_revision, "abc");
    assert_eq!(connection().await, buckle_api::Connection::Online);
}

#[tokio::test]
async fn a_requested_upgrade_is_resent_until_the_agent_reconnects_on_it() {
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    let (tx, mut stream, reply) = open(s.addr, hello("pi-1", "boot", "2.2.0")).await;
    let token = expect_welcome(reply).issued_token;
    s.upgrades
        .request("pi-1", Some("2.2.0"), None, "ben", chrono::Utc::now())
        .unwrap();
    let sent = next_upgrade(&mut stream).await;
    assert_eq!((sent.version.as_str(), sent.when_idle), ("2.3.0", true));
    drop((tx, stream));

    // Restarted before upgrading: the new session is asked again.
    let (tx, mut stream, reply) = open(s.addr, hello("pi-1", &token, "2.2.0")).await;
    expect_welcome(reply);
    assert_eq!(next_upgrade(&mut stream).await.version, "2.3.0");
    tx.send(AgentMessage {
        msg: Some(agent_message::Msg::Upgrade(
            buckle_proto::v1::UpgradeResult {
                version: "2.3.0".into(),
                outcome: buckle_proto::v1::UpgradeOutcome::Failed as i32,
                error: "no binary for this platform".into(),
            },
        )),
    })
    .await
    .unwrap();
    wait_upgrade(&s, "the failure is kept", |u| {
        u.is_some_and(|u| {
            u.state == buckle_api::UpgradeState::Failed
                && u.error.as_deref() == Some("no binary for this platform")
        })
    })
    .await;
    drop((tx, stream));

    let (_tx, _stream, reply) = open(s.addr, hello("pi-1", &token, "2.3.0")).await;
    expect_welcome(reply);
    wait_upgrade(&s, "the reconnect settles it", |u| u.is_none()).await;
    for action in ["host.upgrade_failed", "host.upgraded"] {
        let mut found = false;
        for _ in 0..100 {
            let filter = crate::store::AuditFilter {
                filter: Some(buckle_core::Filter::new(format!("action == \"{action}\"")).unwrap()),
                limit: 10,
                ..Default::default()
            };
            found = s
                .store
                .call(move |db| db.audit().list(&filter))
                .await
                .unwrap()
                .1
                > 0;
            if found {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(found, "{action} is audited");
    }
}

// ------------------------------------------------------------ identity issuance

const CLUSTERS: &str = r#"version: 3
fleet:
  labels:
    reserved: [role]
  targets:
    home-nomad: { driver: nomad, served_by: 'plugin.labels.role == "server"', hosts: 'target.labels.nomad == true', spec: { pools: [{ name: public, when: 'plugin.labels.role == "edge"' }, { name: boundary, when: 'plugin.tags contains "tag:z2"' }] } }
    tagged-nomad: { driver: nomad, served_by: 'plugin.tags contains "tag:buckle"' }
    public-nomad: { driver: nomad, served_by: 'plugin.labels.role == "server"', spec: { cluster: home-nomad, namespaces: [public] } }
    lab-k3s: { driver: kubernetes, served_by: 'true', hosts: 'true', spec: { identity: local } }
  identities:
    vault:
      audience: https://vault.example
      allow: 'plugin.labels.role == "server"'
    shadow:
      audience: home-nomad
      allow: 'true'
"#;

/// An active host `pi-1` with the server-set `labels`, enrolled by token, on
/// stable revision `abc`.
async fn identity_host(labels: &[(&str, &str)]) -> (Server, String) {
    identity_host_reporting(&[], labels).await
}

/// [`identity_host`], whose agent reports the labels `reported`.
async fn identity_host_reporting(
    reported: &[(&str, &str)],
    labels: &[(&str, &str)],
) -> (Server, String) {
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    enrolled_host(s, "pi-1", "boot", CLUSTERS, reported, labels).await
}

/// A host the tailnet names `tail-1` (see [`FakeWhois`]), with `labels`, on
/// a fleet that declares clusters. It needs no token.
async fn tailnet_host(labels: &[(&str, &str)]) -> (Server, String) {
    let whois = Some(FakeWhois::tagged("tag:buckle"));
    let s = server(Registration::Auto, whois, vec![AgentAuth::Tailscale]).await;
    enrolled_host(s, "tail-1", "", CLUSTERS, &[], labels).await
}

/// An active host on the fleet that `buckle_yaml` declares.
async fn enrolled_host(
    s: Server,
    host: &'static str,
    token: &str,
    buckle_yaml: &str,
    reported: &[(&str, &str)],
    labels: &[(&str, &str)],
) -> (Server, String) {
    let mut first = hello(host, token, "2.0.0");
    if let Some(agent_message::Msg::Hello(h)) = &mut first.msg {
        h.labels = reported
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
    }
    let (_tx, _stream, reply) = open(s.addr, first).await;
    let token = expect_welcome(reply).issued_token;
    build_revision_with(&s, "abc", buckle_yaml).await;
    let labels: std::collections::BTreeMap<String, String> = labels
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    s.store
        .call(move |db| {
            db.kv()
                .set(crate::store::kv::keys::STABLE_REVISION, "abc")?;
            db.hosts().set_labels(host, &labels).map(|_| ())
        })
        .await
        .unwrap();
    // The declared clusters become targets now, not whenever a summary of
    // the host happens to be loaded after the stable revision is set.
    crate::views::reference_revision_synced(&s.store, &s.revisions)
        .await
        .expect("the stable revision loads");
    (s, token)
}

async fn issue(
    s: &Server,
    token: &str,
    target: &str,
    purpose: buckle_proto::v1::IdentityPurpose,
) -> Result<buckle_proto::v1::IssuedIdentity, tonic::Status> {
    let client = client(s.addr).await;
    let mut request = tonic::Request::new(buckle_proto::v1::IssueIdentityRequest {
        target: target.into(),
        purpose: purpose as i32,
        ..Default::default()
    });
    request
        .metadata_mut()
        .insert(buckle_proto::TOKEN_METADATA_KEY, token.parse().unwrap());
    client.issue_identity(request).await.map(|r| r.into_inner())
}

async fn audit_actions(s: &Server) -> Vec<(String, String)> {
    s.store
        .call(|db| {
            Ok(db
                .audit()
                .list(&crate::store::AuditFilter {
                    limit: 100,
                    ..Default::default()
                })?
                .0
                .into_iter()
                .filter(|e| e.action.starts_with("identity."))
                .map(|e| (e.action, e.subject.unwrap_or_default()))
                .collect())
        })
        .await
        .unwrap()
}

async fn node_operation(
    s: &Server,
    token: &str,
    cluster: &str,
    op: buckle_proto::v1::NodeOp,
) -> tonic::Code {
    let client = client(s.addr).await;
    let (_tx, _stream, reply) = open_with(&client, hello("pi-1", token, "2.0.0")).await;
    expect_welcome(reply);
    let request = buckle_proto::v1::NodeOperationRequest {
        cluster: cluster.into(),
        op: op as i32,
        ..Default::default()
    };
    match client.node_operation(request).await {
        Ok(_) => tonic::Code::Ok,
        Err(status) => status.code(),
    }
}

/// A host may ask for an operation on its own node of a cluster it is a
/// node of, and a join only for a pool the server picks from what it set
/// itself. A request that passes is handed to the steward (none is
/// connected here, hence `Unavailable`); every refusal is audited.
#[rstest::rstest]
#[case::node_asks(&[], &[("nomad", "true")], "home-nomad", buckle_proto::v1::NodeOp::Undrain, tonic::Code::Unavailable)]
#[case::outsider(&[], &[("role", "server")], "home-nomad", buckle_proto::v1::NodeOp::Undrain, tonic::Code::PermissionDenied)]
#[case::scoped_target(&[], &[("nomad", "true")], "public-nomad", buckle_proto::v1::NodeOp::Drain, tonic::Code::PermissionDenied)]
#[case::unknown_cluster(&[], &[("nomad", "true")], "elsewhere", buckle_proto::v1::NodeOp::Drain, tonic::Code::NotFound)]
#[case::join_in_its_pool(&[], &[("nomad", "true"), ("role", "edge")], "home-nomad", buckle_proto::v1::NodeOp::Join, tonic::Code::Unavailable)]
#[case::join_outside_every_pool(&[], &[("nomad", "true")], "home-nomad", buckle_proto::v1::NodeOp::Join, tonic::Code::PermissionDenied)]
#[case::join_on_a_reported_label(&[("role", "edge")], &[("nomad", "true")], "home-nomad", buckle_proto::v1::NodeOp::Join, tonic::Code::PermissionDenied)]
#[tokio::test]
async fn node_operations_are_checked_before_they_reach_a_steward(
    #[case] reported: &[(&str, &str)],
    #[case] labels: &[(&str, &str)],
    #[case] cluster: &str,
    #[case] op: buckle_proto::v1::NodeOp,
    #[case] expected: tonic::Code,
) {
    let (s, token) = identity_host_reporting(reported, labels).await;

    assert_eq!(node_operation(&s, &token, cluster, op).await, expected);

    let audited: Vec<(String, String)> = s
        .store
        .call(|db| {
            let filter = crate::store::AuditFilter {
                limit: 100,
                ..Default::default()
            };
            Ok(db
                .audit()
                .list(&filter)?
                .0
                .into_iter()
                .filter(|e| e.action.starts_with("target.node"))
                .map(|e| (e.action, e.outcome))
                .collect())
        })
        .await
        .unwrap();
    let action = format!("target.node.{}", op.as_str_name()[8..].to_lowercase());
    let outcome = match expected {
        tonic::Code::Unavailable => "failed",
        _ => "denied",
    };
    assert_eq!(audited, vec![(action, outcome.to_owned())]);
}

/// The whole path: the host asks, the cluster's steward is handed the
/// operation on the host's own node, and its answer returns to the host. The
/// node is named by what the server verified: the host's id, and on a
/// tailnet its DNS name too, since a scheduler names a node after the
/// machine's hostname.
#[rstest::rstest]
#[case::known_by_token(false, "pi-1", &[])]
#[case::on_a_tailnet(true, "tail-1", &["tail-1.tail1234.ts.net"])]
#[tokio::test]
async fn a_node_operation_is_answered_by_the_clusters_steward(
    #[case] tailnet: bool,
    #[case] host: &'static str,
    #[case] aliases: &[&str],
) {
    let labels = [("role", "server"), ("nomad", "true")];
    let (s, token) = match tailnet {
        true => tailnet_host(&labels).await,
        false => identity_host(&labels).await,
    };
    // Reconnecting with the stable revision in place makes it the steward.
    let client = client(s.addr).await;
    let (tx, mut stream, reply) = open_with(&client, hello(host, &token, "2.0.0")).await;
    expect_welcome(reply);

    let asking = tokio::spawn(async move {
        // The lease follows the Welcome; ask until the steward is known.
        loop {
            let request = buckle_proto::v1::NodeOperationRequest {
                cluster: "home-nomad".into(),
                op: buckle_proto::v1::NodeOp::Undrain as i32,
                ..Default::default()
            };
            match client.node_operation(request).await {
                Err(status) if status.code() == tonic::Code::Unavailable => {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await
                }
                other => return other,
            }
        }
    });
    let asked = loop {
        let next = tokio::time::timeout(std::time::Duration::from_secs(10), stream.message())
            .await
            .expect("the steward is asked")
            .unwrap()
            .unwrap();
        if let Some(server_message::Msg::NodeOperation(op)) = next.msg {
            break op;
        }
    };
    assert_eq!(
        (asked.target.as_str(), asked.node.as_str()),
        ("home-nomad", host)
    );
    assert_eq!(asked.aliases, aliases);
    assert_eq!(asked.op(), buckle_proto::v1::NodeOp::Undrain);
    tx.send(AgentMessage {
        msg: Some(agent_message::Msg::NodeOperation(
            buckle_proto::v1::NodeOperationDone {
                op_id: asked.op_id,
                result: Some(buckle_proto::v1::NodeOperationResult {
                    registered: true,
                    eligible: true,
                    changed: true,
                    summary: "handed pi-1 back".into(),
                    ..Default::default()
                }),
                error: String::new(),
            },
        )),
    })
    .await
    .unwrap();

    let result = asking.await.unwrap().expect("answered");
    assert!(result.changed && result.eligible);
    assert_eq!(result.summary, "handed pi-1 back");
}

/// The answers to a rollout's own node operations (a node drained around
/// a disruptive run) go to the rollout controller: whatever their id, they
/// never answer a host's `NodeOperation` call, which may carry a token.
#[rstest::rstest]
#[case::a_hosts_call("op-1", true)]
#[case::a_rollouts_drain("rollout-node:op-1", false)]
#[tokio::test]
async fn a_rollouts_node_operation_is_answered_to_the_controller(
    #[case] op_id: &str,
    #[case] reaches_the_call: bool,
) {
    let (s, token) = identity_host(&[("role", "server"), ("nomad", "true")]).await;
    let (tx, _stream, reply) = open(s.addr, hello("pi-1", &token, "2.0.0")).await;
    expect_welcome(reply);
    let mut waiting = s.node_ops.open(op_id);
    s.node_ops.sent_to(op_id, "pi-1");
    tx.send(AgentMessage {
        msg: Some(agent_message::Msg::NodeOperation(
            buckle_proto::v1::NodeOperationDone {
                op_id: op_id.into(),
                result: Some(buckle_proto::v1::NodeOperationResult {
                    registered: true,
                    summary: "drained pi-1".into(),
                    ..Default::default()
                }),
                error: String::new(),
            },
        )),
    })
    .await
    .unwrap();
    let answered = tokio::time::timeout(std::time::Duration::from_millis(500), &mut waiting)
        .await
        .is_ok();
    assert_eq!(answered, reaches_the_call);
}

#[rstest::rstest]
#[case::executor_deploys(&[("role", "server"), ("nomad", "true")], "home-nomad", buckle_proto::v1::IdentityPurpose::Deploy, tonic::Code::Ok)]
#[case::node_drains(&[("nomad", "true")], "home-nomad", buckle_proto::v1::IdentityPurpose::Drain, tonic::Code::Ok)]
#[case::node_cannot_deploy(&[("nomad", "true")], "home-nomad", buckle_proto::v1::IdentityPurpose::Deploy, tonic::Code::PermissionDenied)]
#[case::outsider_cannot_drain(&[("role", "server")], "home-nomad", buckle_proto::v1::IdentityPurpose::Drain, tonic::Code::PermissionDenied)]
#[case::local_identity(&[], "lab-k3s", buckle_proto::v1::IdentityPurpose::Read, tonic::Code::PermissionDenied)]
#[case::undeclared(&[("role", "server")], "nowhere", buckle_proto::v1::IdentityPurpose::Read, tonic::Code::NotFound)]
#[case::no_purpose(&[("role", "server")], "home-nomad", buckle_proto::v1::IdentityPurpose::Unspecified, tonic::Code::InvalidArgument)]
#[tokio::test]
async fn identities_are_granted_by_the_cluster_selectors_and_audited(
    #[case] labels: &[(&str, &str)],
    #[case] target: &str,
    #[case] purpose: buckle_proto::v1::IdentityPurpose,
    #[case] expected: tonic::Code,
) {
    let (s, token) = identity_host(labels).await;
    let got = issue(&s, &token, target, purpose).await;
    assert_eq!(
        got.as_ref()
            .map_err(|e| e.code())
            .err()
            .unwrap_or(tonic::Code::Ok),
        expected,
        "{got:?}"
    );
    let audit = audit_actions(&s).await;
    match expected {
        tonic::Code::Ok => {
            let issued = got.unwrap();
            assert_eq!(issued.audience, target);
            assert!(!issued.token.is_empty());
            assert_eq!(
                audit,
                vec![("identity.issued".to_string(), target.to_string())]
            );
        }
        tonic::Code::InvalidArgument => assert!(audit.is_empty()),
        _ => assert_eq!(
            audit,
            vec![("identity.denied".to_string(), target.to_string())]
        ),
    }
}

/// The claims of a token, unverified (the issuer's own tests verify).
fn claims(token: &str) -> serde_json::Value {
    use base64::Engine as _;
    let payload = token.split('.').nth(1).expect("a compact JWS");
    serde_json::from_slice(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(payload)
            .unwrap(),
    )
    .unwrap()
}

/// Executors are chosen on what the server set or verified: a label the
/// agent reports for itself never makes it one, though it may make it a
/// node.
#[rstest::rstest]
#[case::reported_role(&[("role", "server")], &[], buckle_proto::v1::IdentityPurpose::Deploy, tonic::Code::PermissionDenied)]
#[case::reported_role_for_acl(&[("role", "server")], &[], buckle_proto::v1::IdentityPurpose::Acl, tonic::Code::PermissionDenied)]
#[case::reported_role_against_the_servers(&[("role", "server")], &[("role", "db")], buckle_proto::v1::IdentityPurpose::Deploy, tonic::Code::PermissionDenied)]
#[case::server_set_role(&[("role", "db")], &[("role", "server")], buckle_proto::v1::IdentityPurpose::Deploy, tonic::Code::Ok)]
#[case::reported_node(&[("nomad", "true")], &[], buckle_proto::v1::IdentityPurpose::Drain, tonic::Code::Ok)]
#[tokio::test]
async fn an_agent_cannot_report_its_way_to_an_executor_identity(
    #[case] reported: &[(&str, &str)],
    #[case] set: &[(&str, &str)],
    #[case] purpose: buckle_proto::v1::IdentityPurpose,
    #[case] expected: tonic::Code,
) {
    let (s, token) = identity_host_reporting(reported, set).await;
    let got = issue(&s, &token, "home-nomad", purpose).await;
    assert_eq!(
        got.map(|_| tonic::Code::Ok).unwrap_or_else(|e| e.code()),
        expected
    );
}

/// What a commit takes away is gone, also for a plugin whose cluster is still
/// on the commit before it.
#[rstest::rstest]
#[case::still_granted("plugin.labels.role == \"server\"", true)]
#[case::taken_away("plugin.labels.role == \"none\"", false)]
#[tokio::test]
async fn an_older_commit_grants_no_identity_that_the_current_one_does_not(
    #[case] now: &str,
    #[case] granted: bool,
) {
    let (s, token) = identity_host(&[("role", "server")]).await;
    let changed = CLUSTERS.replace("plugin.labels.role == \"server\"", now);
    build_revision_with(&s, "def", &changed).await;
    s.store
        .call(|db| {
            db.kv()
                .set(crate::store::kv::keys::STABLE_REVISION, "def")?;
            db.hosts().set_steward("home-nomad", Some("pi-1"))?;
            db.hosts().set_applied_revision("home-nomad", "abc")
        })
        .await
        .unwrap();
    for asked in [
        buckle_proto::v1::IssueIdentityRequest {
            target: "home-nomad".into(),
            purpose: buckle_proto::v1::IdentityPurpose::Deploy as i32,
            revision: "abc".into(),
            ..Default::default()
        },
        buckle_proto::v1::IssueIdentityRequest {
            audience: "vault".into(),
            revision: "abc".into(),
            ..Default::default()
        },
    ] {
        let got = client(s.addr)
            .await
            .issue_identity(with_token(asked, &token))
            .await;
        let code = got.map(|_| tonic::Code::Ok).unwrap_or_else(|e| e.code());
        let expected = match granted {
            true => tonic::Code::Ok,
            false => tonic::Code::PermissionDenied,
        };
        assert_eq!(code, expected);
    }
}

#[rstest::rstest]
#[case::deploys(buckle_proto::v1::IdentityPurpose::Deploy, tonic::Code::Ok)]
#[case::never_manages_acls(buckle_proto::v1::IdentityPurpose::Acl, tonic::Code::PermissionDenied)]
#[tokio::test]
async fn a_scoped_target_issues_no_acl_identity(
    #[case] purpose: buckle_proto::v1::IdentityPurpose,
    #[case] expected: tonic::Code,
) {
    let (s, token) = identity_host(&[("role", "server")]).await;
    let got = issue(&s, &token, "public-nomad", purpose).await;
    assert_eq!(
        got.map(|_| tonic::Code::Ok).unwrap_or_else(|e| e.code()),
        expected
    );
}

/// A tailnet host's tags come from the server's own tailscaled: they select
/// it as an executor with nothing configured on the host, and travel in the
/// token for the cluster to bind on.
#[tokio::test]
async fn verified_tags_select_executors_and_travel_in_the_token() {
    let s = server(
        Registration::Auto,
        Some(FakeWhois::tagged("tag:buckle")),
        vec![AgentAuth::Tailscale],
    )
    .await;
    let (_tx, _stream, reply) = open(s.addr, hello("tail-1", "", "2.0.0")).await;
    expect_welcome(reply);
    build_revision_with(&s, "abc", CLUSTERS).await;
    s.store
        .call(|db| {
            db.kv()
                .set(crate::store::kv::keys::STABLE_REVISION, "abc")?;
            let labels = [("role".to_owned(), "db".to_owned())].into();
            db.hosts().set_labels("tail-1", &labels).map(|_| ())
        })
        .await
        .unwrap();
    let record = s
        .store
        .call(|db| db.hosts().get("tail-1"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.verified_tags, Some(vec!["tag:buckle".to_owned()]));

    let client = client(s.addr).await;
    let issued = client
        .issue_identity(tonic::Request::new(
            buckle_proto::v1::IssueIdentityRequest {
                target: "tagged-nomad".into(),
                purpose: buckle_proto::v1::IdentityPurpose::Deploy as i32,
                ..Default::default()
            },
        ))
        .await
        .expect("the verified tag makes it an executor")
        .into_inner();
    let claims = claims(&issued.token);
    assert_eq!(claims["tags"], serde_json::json!(["tag:buckle"]));
    assert_eq!(claims["labels"], serde_json::json!({"role": "db"}));
    assert_eq!(claims["purpose"], "deploy");
}

/// A host enrolled by token has no verified tags, whatever facts it sends.
#[tokio::test]
async fn reported_tags_are_not_verified_tags() {
    let (s, token) = identity_host(&[]).await;
    s.store
        .call(|db| {
            let facts = serde_json::json!({"tailscale": {"tags": ["tag:buckle"]}});
            db.hosts().record_facts("pi-1", &facts, chrono::Utc::now())
        })
        .await
        .unwrap();
    let err = issue(
        &s,
        &token,
        "tagged-nomad",
        buckle_proto::v1::IdentityPurpose::Deploy,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
}

async fn issue_for_audience(
    s: &Server,
    token: &str,
    audience: &str,
) -> Result<buckle_proto::v1::IssuedIdentity, tonic::Status> {
    let client = client(s.addr).await;
    let mut request = tonic::Request::new(buckle_proto::v1::IssueIdentityRequest {
        audience: audience.into(),
        ..Default::default()
    });
    request
        .metadata_mut()
        .insert(buckle_proto::TOKEN_METADATA_KEY, token.parse().unwrap());
    client.issue_identity(request).await.map(|r| r.into_inner())
}

#[rstest::rstest]
#[case::selected_host(&[("role", "server")], "vault", tonic::Code::Ok)]
#[case::other_host(&[("role", "db")], "vault", tonic::Code::PermissionDenied)]
#[case::undeclared(&[("role", "server")], "nowhere", tonic::Code::NotFound)]
#[case::a_clusters_audience(&[("role", "server")], "shadow", tonic::Code::PermissionDenied)]
#[tokio::test]
async fn audience_identities_go_to_the_hosts_their_entry_selects(
    #[case] labels: &[(&str, &str)],
    #[case] name: &str,
    #[case] expected: tonic::Code,
) {
    let (s, token) = identity_host(labels).await;
    let got = issue_for_audience(&s, &token, name).await;
    assert_eq!(
        got.as_ref()
            .map_err(|e| e.code())
            .err()
            .unwrap_or(tonic::Code::Ok),
        expected,
        "{got:?}"
    );
    let audited = audit_actions(&s).await;
    match got {
        Ok(issued) => {
            assert_eq!(issued.audience, "https://vault.example");
            let claims = claims(&issued.token);
            assert_eq!(claims["aud"], "https://vault.example");
            assert_eq!(claims["sub"], "pi-1");
            assert_eq!(claims["labels"]["role"], "server");
            assert!(claims.get("purpose").is_none() && claims.get("target").is_none());
            assert_eq!(audited, vec![("identity.issued".into(), name.to_string())]);
        }
        Err(_) => assert_eq!(audited, vec![("identity.denied".into(), name.to_string())]),
    }
}

#[tokio::test]
async fn identities_need_the_per_host_token() {
    let (s, _) = identity_host(&[("role", "server")]).await;
    let err = issue(
        &s,
        "wrong",
        "home-nomad",
        buckle_proto::v1::IdentityPurpose::Read,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), tonic::Code::Unauthenticated);
}

#[rstest::rstest]
#[case::executor(r#"plugin.labels.role == "server""#, tonic::Code::Ok)]
#[case::not_an_executor(r#"plugin.labels.role == "db""#, tonic::Code::PermissionDenied)]
#[tokio::test]
async fn clusters_created_through_the_api_grant_by_their_selectors(
    #[case] executors: &'static str,
    #[case] expected: tonic::Code,
) {
    let (s, token) = identity_host(&[("role", "server")]).await;
    s.store
        .call(move |db| {
            db.hosts()
                .create_cluster(&crate::store::NewCluster {
                    id: "edge".into(),
                    cluster: buckle_api::ClusterInfo {
                        spec: buckle_api::ClusterSpec {
                            kind: buckle_api::ClusterKind::Kubernetes,
                            description: String::new(),
                            api: None,
                            ui: None,
                            nodes: None,
                            executors: Some(executors.into()),
                            identity: "buckle_jwt".into(),
                            cluster: None,
                            scope: Default::default(),
                            trust: None,
                            watch: None,
                        },
                        declared: false,
                    },
                    agent_labels: Default::default(),
                    labels: Default::default(),
                    notes: String::new(),
                    status: HostStatus::Active,
                    at: chrono::Utc::now(),
                })
                .map(|_| ())
        })
        .await
        .unwrap();
    let got = issue(&s, &token, "edge", buckle_proto::v1::IdentityPurpose::Read).await;
    assert_eq!(
        got.map(|_| tonic::Code::Ok).unwrap_or_else(|e| e.code()),
        expected
    );
}

fn workload_hello(host: &str, token: &str) -> AgentMessage {
    AgentMessage {
        msg: Some(agent_message::Msg::Hello(Hello {
            host_id: host.into(),
            agent_version: "2.0.0".into(),
            workload_token: token.into(),
            ..Default::default()
        })),
    }
}

/// A server accepting workload identities, with `home-nomad` trusting the
/// test cluster key.
async fn workload_server(auth: Vec<AgentAuth>) -> Server {
    use crate::workload::tests::{CLUSTER, jwks};
    let s = server(Registration::Approve, None, auth).await;
    let keys = jwks(&[&CLUSTER]);
    s.store
        .call(move |db| {
            db.hosts()
                .create_cluster(&crate::store::NewCluster {
                    id: "home-nomad".into(),
                    cluster: buckle_api::ClusterInfo {
                        spec: buckle_api::ClusterSpec {
                            kind: buckle_api::ClusterKind::Nomad,
                            description: String::new(),
                            api: None,
                            ui: None,
                            nodes: None,
                            executors: None,
                            identity: "workload".into(),
                            cluster: None,
                            scope: Default::default(),
                            trust: Some(Box::new(buckle_api::ClusterTrust {
                                keys: Some(keys),
                                ..Default::default()
                            })),
                            watch: None,
                        },
                        declared: false,
                    },
                    agent_labels: Default::default(),
                    labels: Default::default(),
                    notes: String::new(),
                    status: HostStatus::Active,
                    at: chrono::Utc::now(),
                })
                .map(|_| ())
        })
        .await
        .unwrap();
    s
}

fn executor_token(job: &str) -> String {
    use crate::workload::tests::{CLUSTER, mint, nomad_claims};
    mint(&CLUSTER, "k1", &nomad_claims(job))
}

#[tokio::test]
async fn an_in_cluster_executor_enrols_with_its_workload_identity() {
    let s = workload_server(vec![AgentAuth::Token, AgentAuth::WorkloadIdentity]).await;
    let token = executor_token("buckle-executor");
    let (tx, _stream, reply) = open(s.addr, workload_hello("home-nomad-executor", &token)).await;
    let first = expect_welcome(reply);
    // The cluster's trust is the operator's approval: no pending state.
    assert_eq!(first.status, "active");
    let host = s
        .store
        .call(|db| db.hosts().get("home-nomad-executor"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        host.workload(),
        Some(("target:home-nomad", "default/buckle-executor"))
    );
    assert_eq!(
        host.token_hash.as_deref(),
        Some(auth::hash_token(&first.issued_token).as_str()),
        "its other calls use the issued token"
    );
    drop(tx);

    let (_tx, _stream, reply) = open(s.addr, workload_hello("home-nomad-executor", &token)).await;
    let again = expect_welcome(reply);
    assert!(!again.issued_token.is_empty() && again.issued_token != first.issued_token);
}

/// An executor inside one cluster is given nothing for another, whoever
/// that one is open to.
#[rstest::rstest]
#[case::open_to_hosts("plugin.host != \"edge\"")]
#[case::open_to_everyone("true")]
#[tokio::test]
async fn an_in_cluster_executor_gets_no_identity_for_another_cluster(#[case] served_by: &str) {
    let s = workload_server(vec![AgentAuth::WorkloadIdentity]).await;
    let token = executor_token("buckle-executor");
    let (_tx, _stream, reply) = open(s.addr, workload_hello("home-nomad-executor", &token)).await;
    let own = expect_welcome(reply).issued_token;
    let fleet = format!(
        "version: 3\nfleet:\n  targets:\n    other: {{ driver: nomad, served_by: '{served_by}', spec: {{ identity: buckle_jwt }} }}\n"
    );
    build_revision_with(&s, "abc", &fleet).await;
    s.store
        .call(|db| db.kv().set(crate::store::kv::keys::STABLE_REVISION, "abc"))
        .await
        .unwrap();
    let got = issue(&s, &own, "other", buckle_proto::v1::IdentityPurpose::Deploy).await;
    assert_eq!(
        got.expect_err("refused").code(),
        tonic::Code::PermissionDenied
    );
}

#[rstest::rstest]
#[case::not_accepted(vec![AgentAuth::Token], "buckle-executor", "home-nomad-executor", "add `workload_identity`")]
#[case::another_job(vec![AgentAuth::WorkloadIdentity], "paste", "home-nomad-executor", "trusted subjects")]
#[case::a_hosts_name(vec![AgentAuth::Token, AgentAuth::WorkloadIdentity], "buckle-executor", "pi-1", "its own name (`BUCKLE_NAME`")]
#[case::a_clusters_name(vec![AgentAuth::WorkloadIdentity], "buckle-executor", "home-nomad", "its own name (`BUCKLE_NAME`")]
#[tokio::test]
async fn workload_identities_are_refused_with_a_reason(
    #[case] auth: Vec<AgentAuth>,
    #[case] job: &str,
    #[case] host: &str,
    #[case] reason: &str,
) {
    let s = workload_server(auth.clone()).await;
    if auth.contains(&AgentAuth::Token) {
        let (_tx, _stream, reply) = open(s.addr, hello("pi-1", "boot", "2.0.0")).await;
        expect_welcome(reply);
    }
    let (_tx, _stream, reply) = open(s.addr, workload_hello(host, &executor_token(job))).await;
    let rejected = expect_rejected(reply);
    assert!(rejected.reason.contains(reason), "{}", rejected.reason);
    assert!(!rejected.retry);
}

/// A server whose repository has the issuer `nomad`, with the test cluster's
/// key, and a target `inside` that takes the job `default/JOB` of it.
async fn plugin_server() -> Server {
    let s = server(
        Registration::Approve,
        None,
        vec![AgentAuth::WorkloadIdentity],
    )
    .await;
    takes_job(&s, "r1", "buckle").await;
    s
}

/// Makes a revision the stable one whose target `inside` takes `job`.
async fn takes_job(s: &Server, revision: &'static str, job: &str) {
    use crate::workload::tests::{CLUSTER, jwks};
    let keys = jwks(&[&CLUSTER]);
    let fleet = format!(
        "version: 3\nfleet:\n  issuers: {{ nomad: {{ keys: {keys} }} }}\n  targets:\n    inside: {{ driver: nomad, served_by: 'plugin.issuer == \"nomad\" && plugin.subject == \"default/{job}\"' }}\n"
    );
    build_revision_with(s, revision, &fleet).await;
    s.store
        .call(move |db| {
            db.kv()
                .set(crate::store::kv::keys::STABLE_REVISION, revision)
        })
        .await
        .unwrap();
}

/// A Hello of `host` with a token for `job` that counts for `seconds`.
fn plugin_hello(host: &str, job: &str, seconds: i64) -> AgentMessage {
    use crate::workload::tests::{CLUSTER, mint, nomad_claims};
    let mut claims = nomad_claims(job);
    claims["exp"] = (chrono::Utc::now().timestamp() + seconds).into();
    let mut hello = workload_hello(host, &mint(&CLUSTER, "k1", &claims));
    if let Some(agent_message::Msg::Hello(h)) = &mut hello.msg {
        h.drivers = vec![buckle_proto::v3::Driver {
            unit_schema: String::new(),
            target_schema: String::new(),
            name: "nomad".into(),
            version: "3.1".into(),
            traits: Some(buckle_proto::v3::Traits {
                drains: true,
                ..Default::default()
            }),
        }];
    }
    hello
}

async fn plugins(s: &Server) -> Vec<buckle_api::Plugin> {
    let now = chrono::Utc::now();
    crate::views::plugins::list(&s.store, &s.revisions, &s.guard.idle, now)
        .await
        .unwrap()
}

/// Waits for the end of a session, which has to come within a few seconds.
/// Whether the server ends the session soon, and says why.
async fn ends(stream: &mut Inbound) -> bool {
    let end = async {
        loop {
            match stream.message().await {
                Ok(Some(_)) => {}
                Ok(None) => panic!("the session ended without a word"),
                Err(why) => return why,
            }
        }
    };
    let most = std::time::Duration::from_secs(5);
    tokio::time::timeout(most, end)
        .await
        .is_ok_and(|why| why.code() == tonic::Code::Unavailable && !why.message().is_empty())
}

/// A plugin that no target takes stays connected, is listed with what would
/// select it, and is stored nowhere. Once a target takes it, it enrols.
#[tokio::test]
async fn a_plugin_that_no_target_takes_waits_until_one_does() {
    let s = plugin_server().await;
    let (_tx, mut stream, reply) = open(s.addr, plugin_hello("p", "other", 600)).await;
    assert_eq!(expect_welcome(reply).status, "idle");

    let listed = plugins(&s).await;
    let [p] = listed.as_slice() else {
        panic!("{listed:?}")
    };
    assert_eq!(p.status.state, buckle_api::State::Waiting);
    assert_eq!((p.machine, p.serves.len()), (false, 0));
    assert_eq!(p.drivers[0].traits, ["drains"]);
    assert_eq!(
        p.selector,
        "plugin.issuer == \"nomad\" && plugin.subject == \"default/other\""
    );
    let stored = s.store.call(|db| db.hosts().get("p")).await.unwrap();
    assert!(stored.is_none());

    takes_job(&s, "r2", "other").await;
    assert!(ends(&mut stream).await, "so that it registers again");
    let (_tx, _stream, reply) = open(s.addr, plugin_hello("p", "other", 600)).await;
    assert_eq!(expect_welcome(reply).status, "active");
    let listed = plugins(&s).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].subject.as_deref(), Some("default/other"));
}

/// A session ends with the token that it was opened with, unless the plugin
/// presents a fresh one of its own. Its other calls end with it.
#[rstest::rstest]
#[case::not_renewed("buckle", None, true)]
#[case::renewed("buckle", Some("buckle"), false)]
#[case::renewed_while_idle("other", Some("other"), false)]
#[case::with_the_token_of_another("buckle", Some("other"), true)]
#[tokio::test]
async fn a_session_ends_with_its_token(
    #[case] job: &str,
    #[case] renewed: Option<&str>,
    #[case] over: bool,
) {
    let s = plugin_server().await;
    // It counts 30 seconds longer, for clocks that differ.
    let (tx, mut stream, reply) = open(s.addr, plugin_hello("p", job, -28)).await;
    let issued = expect_welcome(reply).issued_token;
    if let Some(job) = renewed {
        tx.send(plugin_hello("p", job, 600)).await.unwrap();
    }
    assert_eq!(ends(&mut stream).await, over);
    if job == "buckle" {
        let got = issue(
            &s,
            &issued,
            "inside",
            buckle_proto::v1::IdentityPurpose::Read,
        )
        .await;
        let refused = got.is_err_and(|e| e.code() == tonic::Code::Unauthenticated);
        assert_eq!(refused, over);
    }
}

/// The token a session gives out opens no other: that takes the cluster's word
/// again.
#[tokio::test]
async fn a_plugin_cannot_connect_with_the_token_of_an_earlier_session() {
    let s = workload_server(vec![AgentAuth::Token, AgentAuth::WorkloadIdentity]).await;
    let token = executor_token("buckle-executor");
    let (_tx, _stream, reply) = open(s.addr, workload_hello("p", &token)).await;
    let issued = expect_welcome(reply).issued_token;
    let (_tx, _stream, reply) = open(s.addr, hello("p", &issued, "3.0.0")).await;
    let refused = expect_rejected(reply);
    assert!(!refused.retry && refused.reason.contains("cluster's token"));
}

/// A plugin that a commit brings in is let in while that commit rolls out, as
/// it may be the only one that can do so.
#[tokio::test]
async fn a_running_rollouts_revision_lets_its_plugins_in() {
    let s = plugin_server().await;
    let opens = async || {
        let (_tx, _stream, reply) = open(s.addr, plugin_hello("p", "other", 600)).await;
        expect_welcome(reply).status
    };
    assert_eq!(opens().await, "idle");
    takes_job(&s, "r2", "other").await;
    let rollout =
        crate::store::rollouts::tests::rollout("now", "r2", buckle_api::RolloutState::Rolling);
    s.store
        .call(move |db| {
            db.kv().set(crate::store::kv::keys::STABLE_REVISION, "r1")?;
            db.rollouts().save(&rollout)
        })
        .await
        .unwrap();
    assert_eq!(opens().await, "active");
}

/// What a plugin says of a target counts only if it may serve it, and never
/// for the machine of another.
#[rstest::rstest]
#[case::its_own("inside", true)]
#[case::another_target("outside", false)]
#[case::a_host("pi-1", false)]
#[tokio::test]
async fn a_plugin_reports_only_on_what_it_serves(#[case] target: &str, #[case] counts: bool) {
    let s = plugin_server().await;
    let (tx, mut stream, reply) = open(s.addr, plugin_hello("p", "buckle", 600)).await;
    assert_eq!(expect_welcome(reply).status, "active");
    s.store
        .call(|db| {
            db.hosts().create(&crate::store::NewHost {
                id: "pi-1".into(),
                status: HostStatus::Active,
                token_hash: None,
                auth_method: "token".into(),
                at: chrono::Utc::now(),
            })
        })
        .await
        .unwrap();
    let result = buckle_proto::v1::ApplyResult {
        target: target.into(),
        revision: "r1".into(),
        plan_digest: "d".into(),
        succeeded: true,
        report_id: 7,
        ..Default::default()
    };
    let msg = Some(agent_message::Msg::Result(result));
    tx.send(AgentMessage { msg }).await.unwrap();
    assert_eq!(next_ack(&mut stream).await, vec![7], "or it comes back");
    let of = target.to_owned();
    let runs = s.store.call(move |db| db.runs().for_host(&of, 10)).await;
    assert_eq!(!runs.unwrap().is_empty(), counts);
}

/// A refused plugin that keeps trying is in the audit log once.
#[tokio::test]
async fn a_refused_plugin_is_audited_once() {
    let s = plugin_server().await;
    for _ in 0..3 {
        let (_tx, _stream, reply) = open(s.addr, workload_hello("p", "made up")).await;
        assert!(!expect_rejected(reply).retry);
    }
    let audit = s.store.call(|db| db.audit().list(&Default::default()));
    let (audit, _) = audit.await.unwrap();
    let refused = audit.iter().filter(|a| a.action == "plugin.refused");
    assert_eq!(refused.count(), 1);
}

#[tokio::test]
async fn action_events_and_results_land_in_the_action_run_beside_an_open_apply() {
    use buckle_core::engine::ApplyEvent;
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    let mut live = s.events.subscribe();
    let (tx, mut stream, reply) = open(s.addr, hello("pi-1", "boot", "2.0.0")).await;
    expect_welcome(reply);
    // An apply's run is open; the action's run was started by the server.
    tx.send(module_started("d1")).await.unwrap();
    let apply = next_progress(&mut live).await.run_id;
    let action = crate::store::RunRecord {
        id: "act-1".into(),
        host: "pi-1".into(),
        rollout: None,
        revision: "r1".into(),
        plan_digest: String::new(),
        started_at: chrono::Utc::now(),
        finished_at: chrono::Utc::now(),
        outcome: crate::store::RUNNING.into(),
        changes: 0,
        removals: 0,
        error: None,
        trace_id: None,
        outcome_json: None,
        action: Some("web/restart".into()),
        local: None,
    };
    s.store
        .call(move |db| db.runs().add(&action).map(|_| ()))
        .await
        .unwrap();

    let mut event = apply_event(
        "ad",
        ApplyEvent::ModuleStarted {
            module: "web".into(),
        },
    );
    if let Some(agent_message::Msg::Apply(e)) = &mut event.msg {
        e.action_id = "act-1".into();
    }
    tx.send(event).await.unwrap();
    assert_eq!(next_progress(&mut live).await.run_id, "act-1");
    tx.send(AgentMessage {
        msg: Some(agent_message::Msg::Action(buckle_proto::v1::ActionResult {
            action_id: "act-1".into(),
            module: "web".into(),
            action: "restart".into(),
            revision: "r1".into(),
            succeeded: true,
            changes: 1,
            report_id: 11,
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    assert_eq!(next_ack(&mut stream).await, vec![11]);
    let done = next_progress(&mut live).await;
    assert_eq!(
        (done.run_id.as_str(), done.run_state),
        ("act-1", buckle_api::RunState::Succeeded)
    );
    let finished = run_of(&s, "act-1").await;
    assert_eq!(
        (
            finished.outcome.as_str(),
            finished.changes,
            finished.action.as_deref()
        ),
        ("succeeded", 1, Some("web/restart"))
    );
    assert!(
        run_of(&s, &apply).await.is_running(),
        "the apply's run is untouched"
    );
    let events = s.store.call(|db| db.runs().events("act-1")).await.unwrap();
    assert_eq!(events.len(), 1);
}

/// The agent's own tailnet address, as a proxy forwards it.
const AGENT_ADDR: &str = "100.64.0.7:41234";

/// Knows the agent by its tailnet address and every other peer (the test's
/// loopback proxy) as the Tailscale Service host.
struct ProxiedWhois;

#[async_trait]
impl Whois for ProxiedWhois {
    fn covers(&self, _peer: &SocketAddr) -> bool {
        true
    }
    async fn whois(&self, peer: &SocketAddr) -> buckle_core::Result<Option<WhoisIdentity>> {
        let (node, tag) = if peer.to_string() == AGENT_ADDR {
            ("tail-1", "tag:buckle")
        } else {
            ("connector", "tag:nomad-tailscale")
        };
        Ok(Some(WhoisIdentity {
            node: node.into(),
            dns_name: None,
            user: None,
            tags: vec![tag.into()],
        }))
    }
}

/// A TCP proxy in front of `upstream` that opens each connection with a
/// PROXY v2 header naming `AGENT_ADDR`, or with none when `header` is off.
async fn tcp_proxy(upstream: SocketAddr, header: bool) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let mut server = tokio::net::TcpStream::connect(upstream).await.unwrap();
                if header {
                    let bytes = proxy::encode(AGENT_ADDR.parse().unwrap(), upstream);
                    server.write_all(&bytes).await.unwrap();
                }
                let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
            });
        }
    });
    addr
}

async fn proxied_server(trusted: &[&str]) -> Server {
    server_full(
        Registration::Auto,
        Some(Arc::new(ProxiedWhois)),
        vec![AgentAuth::Tailscale],
        SessionGuard::default(),
        AgentsConfig {
            tailscale: trusting(&["tag:buckle"], &[]),
            trusted_proxies: trusted
                .iter()
                .map(|t| t.to_string().try_into().unwrap())
                .collect(),
            ..Default::default()
        },
    )
    .await
}

#[rstest::rstest]
#[case::by_tag(&["tag:nomad-tailscale"])]
#[case::by_address(&["127.0.0.0/8"])]
#[tokio::test]
async fn a_trusted_proxy_forwards_the_agents_identity(#[case] trusted: &[&str]) {
    let s = proxied_server(trusted).await;
    let addr = tcp_proxy(s.addr, true).await;
    let (_tx, _stream, reply) = open(addr, hello("tail-1", "", "2.0.0")).await;
    assert_eq!(expect_welcome(reply).status, "active");
    let audits = s
        .store
        .call(|db| db.audit().for_subject("tail-1", 10))
        .await
        .unwrap();
    let registered = audits
        .iter()
        .find(|a| a.action == "host.registered")
        .expect("the registration is audited");
    assert!(
        registered.message.contains("proxy"),
        "{}",
        registered.message
    );
}

#[tokio::test]
async fn a_trusted_proxy_without_a_header_is_its_own_peer() {
    let s = proxied_server(&["tag:nomad-tailscale"]).await;
    let addr = tcp_proxy(s.addr, false).await;
    let (_tx, _stream, reply) = open(addr, hello("tail-1", "", "2.0.0")).await;
    assert!(expect_rejected(reply).reason.contains("connector"));
}

#[rstest::rstest]
#[case::none_trusted(&[])]
#[case::other_tag(&["tag:elsewhere"])]
#[tokio::test]
async fn an_untrusted_peer_cannot_forward_an_address(#[case] trusted: &[&str]) {
    let s = proxied_server(trusted).await;
    let addr = tcp_proxy(s.addr, true).await;
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    tx.send(hello("tail-1", "", "2.0.0")).await.unwrap();
    let endpoint = tonic::transport::Endpoint::from_shared(format!("http://{addr}")).unwrap();
    let request = tonic::Request::new(Box::pin(ReceiverStream::new(rx)) as Said);
    let welcomed = match Client::new(endpoint.connect_lazy()).session(request).await {
        Ok(r) => matches!(
            r.into_inner().next().await,
            Some(Ok(ServerMessage {
                msg: Some(server_message::Msg::Welcome(_))
            }))
        ),
        Err(_) => false,
    };
    assert!(!welcomed, "the header is not read from an untrusted peer");
}

const STACKS: &str = r#"version: 3
fleet:
  labels:
    reserved: [role]
  targets:
    home: { driver: terraform, served_by: 'plugin.labels.role == "runner"' }
  state: { key: STATE }
secrets:
  STATE: { file: state }
  TOKEN: { file: token }
  OTHER: { file: other }
"#;

/// A host on a fleet whose stack `dns` runs on hosts with the role `runner`.
async fn stack_host(reported: &[(&str, &str)], labels: &[(&str, &str)]) -> (Server, String) {
    let s = server(Registration::Auto, None, vec![AgentAuth::Token]).await;
    stack_host_of(s, STACK, reported, labels).await
}

const STACK: &str = "spec:\n  env: { CF: '{{ secrets.TOKEN }}' }\n";

async fn stack_host_of(
    s: Server,
    config: &str,
    reported: &[(&str, &str)],
    labels: &[(&str, &str)],
) -> (Server, String) {
    let secrets = s.data.path().join("secrets");
    let stack = s.data.path().join("tree-abc/terraform/dns");
    for dir in [&secrets, &stack] {
        std::fs::create_dir_all(dir).unwrap();
    }
    for name in ["state", "token", "other"] {
        std::fs::write(secrets.join(name), format!("{name}-value-for-the-tests")).unwrap();
    }
    std::fs::write(stack.join("unit.yaml"), config).unwrap();
    std::fs::write(stack.join("main.tf"), "locals {}\n").unwrap();
    enrolled_host(s, "pi-1", "boot", STACKS, reported, labels).await
}

fn with_token<T>(message: T, token: &str) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    request
        .metadata_mut()
        .insert(buckle_proto::TOKEN_METADATA_KEY, token.parse().unwrap());
    request
}

/// What a run of `dns` keeps.
fn part(run: &str, what: v3::part::What) -> v3::Part {
    v3::Part {
        run: run.into(),
        target: "home".into(),
        unit: "terraform/dns".into(),
        what: Some(what),
    }
}

/// A state that replaces version `replaces`, in two parts.
fn state_parts(run: &str, replaces: u64, state: &[u8], encrypted: bool) -> Vec<v3::Part> {
    use v3::part::What;
    let (head, tail) = state.split_at(1);
    let head = v3::Version {
        replaces,
        data: head.to_vec(),
        encrypted,
        ..Default::default()
    };
    let tail = v3::Version {
        data: tail.to_vec(),
        digest: buckle_core::Digest::of(state).to_string(),
        ..Default::default()
    };
    vec![
        part(run, What::State(head)),
        v3::Part {
            what: Some(What::State(tail)),
            ..Default::default()
        },
    ]
}

/// The newest state of `unit` and its version.
async fn newest_state(
    client: &Client,
    unit: &str,
    token: &str,
) -> Result<(u64, Vec<u8>), tonic::Status> {
    let asked = v3::Ref {
        what: Some(v3::r#ref::What::State(v3::Newest {})),
        target: "home".into(),
        unit: unit.into(),
        ..Default::default()
    };
    let chunks = client.state(with_token(asked, token)).await?;
    let mut chunks = chunks.into_inner();
    let (mut version, mut state) = (0, Vec::new());
    while let Some(chunk) = chunks.message().await? {
        version = version.max(chunk.version);
        state.extend(chunk.data);
    }
    Ok((version, state))
}

/// Only a host that serves the stack's target gets its secrets and its state,
/// by what the server knows of it, and only the secrets that it uses.
#[rstest::rstest]
#[case::runner(&[], &[("role", "runner")], "dns", tonic::Code::Ok)]
#[case::outsider(&[], &[("role", "server")], "dns", tonic::Code::PermissionDenied)]
#[case::says_so_itself(&[("role", "runner")], &[], "dns", tonic::Code::PermissionDenied)]
#[case::unknown_stack(&[], &[("role", "runner")], "web", tonic::Code::PermissionDenied)]
#[tokio::test]
async fn a_stack_is_given_to_its_runner_only(
    #[case] reported: &[(&str, &str)],
    #[case] labels: &[(&str, &str)],
    #[case] stack: &str,
    #[case] expected: tonic::Code,
) {
    let (s, token) = stack_host(reported, labels).await;
    let client = client(s.addr).await;
    let unit = format!("terraform/{stack}");
    let secrets = FetchSecretsRequest {
        target: "home".into(),
        unit: unit.clone(),
        ..Default::default()
    };
    let given = client.fetch_secrets(with_token(secrets, &token)).await;
    let state = newest_state(&client, &unit, &token).await;
    match given {
        Ok(given) => {
            assert_eq!(expected, tonic::Code::Ok);
            let given = given.into_inner().secrets;
            let mut names: Vec<_> = given.iter().map(|s| s.name.as_str()).collect();
            names.sort();
            assert_eq!(names, ["STATE", "TOKEN"]);
            assert_eq!(state.unwrap(), (0, Vec::new()));
        }
        Err(status) => {
            assert_eq!(status.code(), expected);
            assert_eq!(state.unwrap_err().code(), expected);
            let denied = s
                .store
                .call(move |db| {
                    let entries = db.audit().list(&crate::store::AuditFilter {
                        limit: 100,
                        ..Default::default()
                    })?;
                    Ok(entries.0.into_iter().any(|e| e.action == "stack.denied"))
                })
                .await
                .unwrap();
            assert!(denied, "a refusal is on the record");
        }
    }
}

/// A host that the current revision no longer lets in gets nothing by naming
/// an older one, even where it still fetches that.
#[tokio::test]
async fn a_host_that_no_longer_serves_a_target_cannot_go_by_an_older_revision() {
    let (s, token) = stack_host(&[], &[("role", "runner")]).await;
    let elsewhere = STACKS.replace("== \"runner\"", "== \"server\"");
    assert_ne!(elsewhere, STACKS);
    build_revision_with(&s, "new", &elsewhere).await;
    s.store
        .call(|db| {
            db.kv()
                .set(crate::store::kv::keys::STABLE_REVISION, "new")?;
            // It may fetch what a rollout would go back to.
            let mut live = crate::store::rollouts::tests::rollout(
                "now",
                "new",
                buckle_api::RolloutState::Rolling,
            );
            live.runtime.previous_stable = Some("abc".into());
            db.rollouts().save(&live)?;
            db.rollouts()
                .save_host(&crate::store::rollouts::tests::host_row(
                    "now", "pi-1", "new",
                ))
        })
        .await
        .unwrap();
    let asked = FetchSecretsRequest {
        target: "home".into(),
        unit: "terraform/dns".into(),
        revision: "abc".into(),
        ..Default::default()
    };
    let client = client(s.addr).await;
    let refused = client.fetch_secrets(with_token(asked, &token)).await;
    let refused = refused.unwrap_err();
    assert!(refused.message().contains("served_by"), "{refused}");
}

/// The token says which stack runs and what it does. The one that may change
/// things is for the run that holds the lock alone.
#[tokio::test]
async fn a_run_of_a_stack_with_an_identity_is_given_its_token() {
    let config = format!("{STACK}  identity: {{ audience: cloud }}\n");
    let labels = [("role", "runner")];
    let issuer = crate::stacks::StackIssuer::testing();
    let with_issuer = |issuer| {
        let agents = AgentsConfig::default();
        let (auth, guard) = (vec![AgentAuth::Token], SessionGuard::default());
        server_signing(Registration::Auto, None, auth, guard, agents, issuer)
    };
    let claim = |purpose: IdentityPurpose, run: &str| IssueIdentityRequest {
        purpose: purpose as i32,
        target: "home".into(),
        unit: "terraform/dns".into(),
        run_id: run.into(),
        ..Default::default()
    };
    let s = with_issuer(Some(issuer.clone())).await;
    let (s, token) = stack_host_of(s, &config, &[], &labels).await;
    let client = client(s.addr).await;
    s.holds("apply-1").await;
    for (purpose, run, subject) in [
        (IdentityPurpose::Plan, "", Some("stack:dns:plan")),
        (IdentityPurpose::Apply, "apply-1", Some("stack:dns:apply")),
        (IdentityPurpose::Apply, "apply-2", None),
    ] {
        let issued = client.issue_identity(with_token(claim(purpose, run), &token));
        let issued = issued.await.ok().map(|i| i.into_inner().token);
        let given = issued.map(|t| issuer.verified(&t, "cloud")["sub"].clone());
        assert_eq!(given, subject.map(Into::into), "{purpose:?} {run}");
    }

    let (s, token) = stack_host_of(with_issuer(None).await, &config, &[], &labels).await;
    let client = Client::new(channel(s.addr).await);
    let plan = claim(IdentityPurpose::Plan, "");
    let refused = client.issue_identity(with_token(plan, &token)).await;
    let refused = refused.unwrap_err();
    assert!(refused.message().contains("stacks.identity"), "{refused}");
}

/// A state is kept for the run that has the lock, in place of the version it
/// names. What a driver did not encrypt, the server does, whatever it is told.
#[rstest::rstest]
#[case::encrypted_by_its_driver(true, [r#"{"encrypted_data":"1"}"#, r#"{"encrypted_data":"2"}"#], true)]
#[case::encrypted_by_the_server(false, ["one", "two"], false)]
#[case::only_said_to_be_encrypted(true, [r#"{"serial":1}"#, r#"{"serial":2}"#], false)]
#[tokio::test]
async fn a_run_keeps_a_state_while_it_holds_the_lock(
    #[case] encrypted: bool,
    #[case] states: [&str; 2],
    #[case] as_it_came: bool,
) {
    let [one, two] = states.map(str::as_bytes);
    let (s, token) = stack_host(&[], &[("role", "runner")]).await;
    let client = client(s.addr).await;
    let write = async |run: &str, replaces: u64, state: &[u8]| {
        let parts = state_parts(run, replaces, state, encrypted);
        let kept = client.write(with_token(parts, &token)).await;
        kept.map(|k| k.into_inner().version).map_err(|e| e.code())
    };
    let refused = Err(tonic::Code::FailedPrecondition);
    assert_eq!(write("apply-1", 0, one).await, refused, "no lock");

    s.holds("apply-1").await;
    assert_eq!(write("apply-2", 0, one).await, refused, "another's lock");
    assert_eq!(write("apply-1", 0, one).await, Ok(1));
    assert_eq!(write("apply-1", 0, two).await, refused, "outdated");
    assert_eq!(write("apply-1", 0, one).await, Ok(1), "sent again");
    assert_eq!(write("apply-1", 1, two).await, Ok(2));
    let state = newest_state(&client, "terraform/dns", &token).await;
    assert_eq!(state.unwrap(), (2, two.to_vec()));
    let (_, kept) = s.stacks.read("dns").await.unwrap().unwrap();
    assert_eq!(kept == two, as_it_came, "what is in the store");
}

/// The end of an Apply gives the lock back, except where the plugin ended
/// first and the Apply had begun: nobody knows what that did last.
#[rstest::rstest]
#[case::ended(true, false, false)]
#[case::cut(true, true, true)]
#[case::cut_before_it_began(false, true, false)]
#[tokio::test]
async fn an_apply_that_was_cut_leaves_its_unit_locked(
    #[case] begun: bool,
    #[case] cut: bool,
    #[case] locked: bool,
) {
    let (s, token) = stack_host(&[], &[("role", "runner")]).await;
    let (tx, mut stream, reply) = open(s.addr, hello("pi-1", &token, "3.0.0")).await;
    expect_welcome(reply);
    s.holds("apply-1").await;
    if begun {
        let parts = state_parts("apply-1", 0, b"one", true);
        let client = client(s.addr).await;
        client.write(with_token(parts, &token)).await.unwrap();
    }
    let result = buckle_proto::v1::ApplyResult {
        target: buckle_core::stacks::target("dns"),
        run_id: "apply-1".into(),
        revision: "abc".into(),
        report_id: 7,
        cut,
        ..Default::default()
    };
    let msg = Some(agent_message::Msg::Result(result));
    tx.send(AgentMessage { msg }).await.unwrap();
    assert_eq!(next_ack(&mut stream).await, vec![7]);
    let lock = s.stacks.locked("dns").await.unwrap();
    assert_eq!(lock.is_some_and(|l| l.unsure), locked);
    let holder = crate::stacks::Holder {
        host: "pi-1".into(),
        run: "apply-2".into(),
    };
    let next = s
        .stacks
        .lock("dns", &holder, "apply", "abc", chrono::Utc::now());
    assert_eq!(next.await.is_err(), locked);
}

/// An import has no Apply, so it asks for the lock itself.
#[tokio::test]
async fn an_import_takes_the_lock_and_gives_it_back() {
    let (s, token) = stack_host(&[], &[("role", "runner")]).await;
    let client = client(s.addr).await;
    let (_tx, _inbound, _) = open_with(&client, hello("pi-1", &token, "3.0.0")).await;
    let ask = |run: &str| v3::Ask {
        scope: Some(v3::Scope {
            target: "home".into(),
            units: vec!["terraform/dns".into()],
            ..Default::default()
        }),
        run: run.into(),
        user: "ben".into(),
        ..Default::default()
    };
    assert_eq!(client.lock(ask("import-1")).await.unwrap().version, 0);
    let busy = client.lock(ask("import-2")).await.unwrap_err();
    assert!(busy.message().contains("locked"), "{busy}");
    assert!(busy.message().contains("unlock the unit"), "with advice");

    let parts = state_parts("import-1", 0, b"one", true);
    client.write(with_token(parts, &token)).await.unwrap();
    assert_eq!(client.unlock(ask("import-1")).await.unwrap().version, 1);
    assert_eq!(client.lock(ask("import-2")).await.unwrap().version, 1);
}
