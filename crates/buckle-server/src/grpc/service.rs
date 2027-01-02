//! The `Fleet` service.

use super::auth::{self, Whois};
use super::guard::SessionGuard;
use super::proxy::{Peer, Proxies, ProxyHop};
use super::tls::ServerIdentity;
use crate::clock::Clock;
use crate::config::{AgentAuth, AgentsConfig, Registration};
use crate::events::EventBus;
use crate::rollout::{Connected, ControllerHandle, HostLink, Sessions};
use crate::secrets::ServerSecrets;
use crate::source::cache::RevisionCache;
use crate::store::{Answer, HealthEventRecord, NewAudit, NewHost, RunRecord, Store};
use buckle_api::Stands as _;
use buckle_api::{
    Connection as LinkState, HealthSummary, HostStatus, LiveEvent, Machine, OfferedDriver,
    RevisionStatus,
};
use buckle_core::engine::Revision;
use buckle_proto::bridge::{AgentStream, Backend, Bridge, ServerStream};
use buckle_proto::v1::fleet_server::{Fleet, FleetServer};
use buckle_proto::v1::{
    Ack, AgentMessage, Chunk, FetchRevisionRequest, FetchSecretsRequest, Hello,
    IssueIdentityRequest, IssuedIdentity, Rejected, SecretBundle, ServerMessage, Welcome,
    agent_message, server_message,
};
use buckle_proto::v3::plugins_server::PluginsServer;
use chrono::{DateTime, Utc};
use futures::{Stream, StreamExt};
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status, Streaming};

const CHUNK: usize = 1024 * 1024;

pub(super) type ChunkStream = Pin<Box<dyn Stream<Item = Result<Chunk, Status>> + Send>>;

/// Shared state of the gRPC front.
#[derive(Clone)]
pub struct FleetService {
    pub store: Store,
    pub sessions: Arc<Sessions>,
    pub controller: ControllerHandle,
    pub revisions: Arc<RevisionCache>,
    pub secrets: ServerSecrets,
    pub agents: AgentsConfig,
    pub whois: Option<Arc<dyn Whois>>,
    pub events: EventBus,
    pub clock: Arc<dyn Clock>,
    pub server_version: String,
    /// Live-session cancellation, enrolment throttling and the Hello timeout.
    pub guard: Arc<SessionGuard>,
    /// Agent upgrades requested from the UI or API.
    pub upgrades: Arc<crate::upgrades::AgentUpgrades>,
    /// Join commands whose tokens enrol new hosts.
    pub joins: Arc<crate::join::Joins>,
    /// Signs the short-lived cluster credentials of `IssueIdentity`.
    pub identity: Arc<crate::identity::Issuer>,
    /// Checks in-cluster executors' workload identities.
    pub workload: Arc<crate::workload::WorkloadTrust>,
    /// Node operations waiting for a steward's answer.
    pub node_ops: Arc<crate::node_ops::NodeOps>,
    /// The state of Terraform stacks; `None` when server.yaml does not say
    /// where to keep it.
    pub stacks: Option<crate::stacks::States>,
    /// Signs the tokens stacks' runs sign in to a cloud with; `None` when
    /// server.yaml does not say where clouds read its keys.
    pub stack_identity: Option<Arc<crate::stacks::StackIssuer>>,
    /// Told when a plugin says something else of what its units may say.
    pub schemas_changed: Arc<tokio::sync::Notify>,
}

/// How a plugin that no target takes stands.
const IDLE: &str = "idle";

/// How often the server looks whether a target takes an idle plugin now.
const SELECTED_AGAIN: std::time::Duration = std::time::Duration::from_millis(match cfg!(test) {
    true => 100,
    false => 15_000,
});

/// How long a host's node operation waits for the steward's answer.
const NODE_OPERATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);

impl std::fmt::Debug for FleetService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FleetService").finish_non_exhaustive()
    }
}

/// The largest agent message the server decodes (tonic's default is 4 MiB):
/// an ApplyResult of a host with thousands of steps must still arrive whole.
pub const MAX_AGENT_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

/// Serves `service` on `listener` until `cancel` trips.
pub async fn serve(
    service: FleetService,
    listener: tokio::net::TcpListener,
    identity: Option<ServerIdentity>,
    cancel: CancellationToken,
) -> buckle_core::Result<()> {
    let mut builder = tonic::transport::Server::builder();
    if let Some(id) = identity {
        builder = builder
            .tls_config(tonic::transport::ServerTlsConfig::new().identity(
                tonic::transport::Identity::from_pem(id.cert_pem, id.key_pem),
            ))
            .map_err(|e| {
                buckle_core::error::wrap_user(
                    e,
                    "The gRPC TLS configuration is invalid.",
                    &["Check listen.tls in server.yaml."],
                )
            })?;
    }
    let incoming = Proxies::new(&service.agents.trusted_proxies, service.whois.clone())
        .incoming(listener, cancel.clone());
    builder
        // An ApplyResult carries the whole outcome (every module and step) and
        // is the authoritative record of a run: never refuse one for its size.
        .add_service(
            PluginsServer::new(Bridge(service.clone()))
                .max_decoding_message_size(MAX_AGENT_MESSAGE_BYTES),
        )
        .add_service(
            FleetServer::new(Agents2(service)).max_decoding_message_size(MAX_AGENT_MESSAGE_BYTES),
        )
        .serve_with_incoming_shutdown(incoming, cancel.cancelled_owned())
        .await
        .map_err(|e| {
            buckle_core::error::wrap_system(
                e,
                "The gRPC server stopped unexpectedly.",
                &["Check the server logs."],
            )
        })
}

/// How a session was authenticated.
#[derive(Debug)]
struct Authenticated {
    host: String,
    issued_token: Option<String>,
    status: HostStatus,
    /// The ACL tags whois reported, when the tailnet authenticated the host.
    tags: Option<Vec<String>>,
    /// When the token that it goes by stops counting, and the session ends.
    until: Option<DateTime<Utc>>,
}

/// What becomes of a plugin whose token is good.
enum Admitted {
    /// It has a record here: it serves something, or did.
    Enrolled(Authenticated),
    /// No target takes it. Nothing is stored of it.
    Idle(crate::workload::Verified),
}

impl Admitted {
    fn refused(reason: impl Into<String>) -> Result<Self, (String, bool)> {
        Err((reason.into(), false))
    }
}

/// Whether it is an agent of Buckle, whose version says what it can do: one
/// that offers a driver of Buckle's, or does not say what it offers.
fn is_agent(hello: &Hello) -> bool {
    let ours = buckle_core::model::Driver::ALL;
    let builtin = |d: &buckle_proto::v3::Driver| ours.iter().any(|o| o.as_str() == d.name);
    hello.drivers.is_empty() || hello.drivers.iter().any(builtin)
}

/// The drivers that `hello` offers, or `None` when it names none.
fn offered(hello: &Hello) -> Option<Vec<OfferedDriver>> {
    let traits = |t: &buckle_proto::v3::Traits| {
        let all = [
            ("whole_target", t.whole_target),
            ("one_target", t.one_target),
            ("state", t.state),
            ("lock", t.lock),
            ("outputs", t.outputs),
            ("machines", t.machines),
            ("drains", t.drains),
            ("renders", t.renders),
            ("exact_approval", t.exact_approval),
        ];
        let set = all.into_iter().filter(|(_, set)| *set);
        set.map(|(name, _)| name.to_owned()).collect()
    };
    let named = hello
        .drivers
        .iter()
        .filter(|d| auth::valid_host_id(&d.name));
    let drivers: Vec<_> = named
        .take(MOST_DRIVERS)
        .map(|d| OfferedDriver {
            name: d.name.clone(),
            version: d.version.chars().take(64).collect(),
            traits: d.traits.as_ref().map(traits).unwrap_or_default(),
        })
        .collect();
    (!drivers.is_empty()).then_some(drivers)
}

/// More than this, and a plugin is not telling the truth.
const MOST_DRIVERS: usize = 32;

/// Why a session ended whose plugin did not renew its identity.
const EXPIRED: &str = "The identity that opened the session has expired. Within a session, send Register with a fresh one before it does.";

/// Waits until `until`, or for ever.
async fn expiry(until: Option<DateTime<Utc>>, now: DateTime<Utc>) {
    match until {
        Some(until) => tokio::time::sleep((until - now).to_std().unwrap_or_default()).await,
        None => std::future::pending().await,
    }
}

/// What a token says the server knows about `record`'s host: its verified
/// tags and its reserved labels.
fn attributes_of(
    record: &crate::store::HostRecord,
    trusted: &buckle_core::selectors::PluginIdentity,
) -> crate::identity::Attributes {
    crate::identity::Attributes {
        tags: record.verified_tags.clone().unwrap_or_default(),
        labels: record
            .labels
            .iter()
            .filter(|(k, _)| trusted.labels.contains_key(*k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    }
}

/// The audit detail naming the proxy a host connected through.
fn proxy_detail(hop: &ProxyHop) -> serde_json::Value {
    serde_json::json!({ "proxy": { "addr": hop.addr.to_string(), "node": hop.node } })
}

fn rejected(reason: impl Into<String>, retry: bool) -> ServerStream {
    let m = ServerMessage {
        msg: Some(server_message::Msg::Rejected(Rejected {
            reason: reason.into(),
            retry,
        })),
    };
    Box::pin(futures::stream::once(async move { Ok(m) }))
}

/// How long a session waits for the controller to save its reaction to a
/// durable report before giving up on acknowledging it (the agent re-sends
/// it after its next Welcome).
const DURABLE_ACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub(super) fn internal(e: buckle_core::Error) -> Status {
    tracing::error!(error = %e, "a gRPC request failed");
    Status::internal("the server could not complete the request")
}

impl FleetService {
    pub(super) fn now(&self) -> chrono::DateTime<chrono::Utc> {
        self.clock.now()
    }

    fn uses(&self, method: AgentAuth) -> bool {
        self.agents.auth.contains(&method)
    }

    fn initial_status(&self) -> HostStatus {
        match self.agents.registration {
            Registration::Auto => HostStatus::Active,
            Registration::Approve => HostStatus::Pending,
        }
    }

    /// The status a new host starts with: `wanted`, unless the fleet
    /// reserves labels the host has no server-set value for (`labels` are
    /// the ones its join command brought). It then waits as pending until an
    /// operator sets them, since selectors that decide trust read them.
    async fn onboarding_status(
        &self,
        wanted: HostStatus,
        labels: &BTreeMap<String, String>,
    ) -> HostStatus {
        if wanted != HostStatus::Active {
            return wanted;
        }
        match crate::views::reference_revision(&self.store, &self.revisions).await {
            Some(rev) if !crate::fleet::missing_reserved(labels, &rev.fleet).is_empty() => {
                HostStatus::Pending
            }
            _ => wanted,
        }
    }

    /// Audits how an agent settled an upgrade request.
    async fn settled(&self, host: &str, settled: crate::upgrades::Settled) {
        use crate::upgrades::Settled;
        let (action, message) = match settled {
            Settled::Upgraded { version } => {
                tracing::info!(buckle.host = %host, %version, "the agent upgraded");
                (
                    "host.upgraded",
                    format!("{host} upgraded its agent to {version}"),
                )
            }
            Settled::UpToDate { version } => (
                "host.upgraded",
                format!("{host}'s agent already runs {version}"),
            ),
            Settled::Failed { version, error } => {
                tracing::warn!(buckle.host = %host, %version, %error, "the agent upgrade failed");
                (
                    "host.upgrade_failed",
                    format!("{host} could not upgrade its agent to {version}: {error}"),
                )
            }
        };
        self.audit(host, action, host, message).await;
    }

    async fn audit(&self, actor: &str, action: &str, subject: &str, message: String) {
        self.audit_entry(NewAudit {
            at: self.now(),
            actor: actor.to_owned(),
            action: action.to_owned(),
            outcome: "ok".into(),
            subject: Some(subject.to_owned()),
            message,
            detail: None,
            trace_id: None,
        })
        .await
    }

    pub(super) async fn audit_entry(&self, entry: NewAudit) {
        if let Ok(e) = self.store.call(move |db| db.audit().add(&entry)).await {
            self.events.publish(LiveEvent::Audit {
                entry: buckle_api::AuditEntryRef {
                    id: e.id,
                    at: e.at,
                    action: e.action,
                    message: e.message,
                },
            });
        }
    }

    /// What drift report `d` says changed, and its plan. A cluster is watched
    /// at one revision, and a unit that is not as that revision has it (one
    /// held back, or ahead of the others) has not drifted from it.
    async fn drift_of(&self, d: &buckle_proto::v1::Drift) -> (bool, Vec<u8>) {
        let drifted = !d.plan_digest.is_empty() && (d.changes + d.removals) > 0;
        let whole = (drifted, d.plan_json.clone());
        if !drifted || d.target.is_empty() || buckle_core::stacks::of_target(&d.target).is_some() {
            return whole;
        }
        let Ok(mut plan) = serde_json::from_slice::<buckle_core::plan::Plan>(&d.plan_json) else {
            return whole;
        };
        let units: BTreeSet<String> = plan
            .changed_units()
            .into_keys()
            .map(str::to_owned)
            .collect();
        let target = d.target.clone();
        let found = self
            .store
            .read(move |db| {
                let of = |unit: &String| db.placements().named(&target, unit);
                units
                    .iter()
                    .map(|unit| Ok((unit.clone(), of(unit)?)))
                    .collect::<buckle_core::Result<Vec<_>>>()
            })
            .await;
        let mut elsewhere = BTreeSet::new();
        for (unit, placements) in found.unwrap_or_default() {
            for p in placements.iter().filter(|p| p.revision != d.revision) {
                let same =
                    !p.inputs.is_empty() && self.same_unit(&unit, &p.revision, &d.revision).await;
                if !same {
                    elsewhere.insert(unit.clone());
                }
            }
        }
        if elsewhere.is_empty() {
            return whole;
        }
        plan.modules.retain(|m| !elsewhere.contains(&m.module));
        plan.removals
            .retain(|r| !elsewhere.contains(&r.resource.module));
        plan.deferred.retain(|d| !elsewhere.contains(&d.module));
        let json = serde_json::to_vec(&plan).unwrap_or_default();
        (!plan.is_empty(), json)
    }

    /// Whether revisions `a` and `b` give cluster unit `name` the same.
    pub(super) async fn same_unit(&self, name: &str, a: &str, b: &str) -> bool {
        let (Ok(a), Ok(b)) = (self.revisions.load(a).await, self.revisions.load(b).await) else {
            return false;
        };
        match (a.workload(name), b.workload(name)) {
            (Some(x), Some(y)) => x.inputs(&a).declares_the_same(&y.inputs(&b)),
            _ => false,
        }
    }

    async fn publish_host(&self, id: &str) {
        if let Some(mut host) = crate::views::load_summary(&self.store, &self.revisions, id).await {
            if let Some(upgrade) = self.upgrades.get(id) {
                host.upgrade = Some(upgrade);
                host.restand();
            }
            self.events.target_changed(host);
        }
    }

    /// Audits an agent reporting a reserved label with a value other than
    /// the server's. The report is ignored either way; the entry tells the
    /// operator that agent.yaml and the server disagree.
    async fn audit_label_claims(&self, host: &str) {
        let Some(rev) = crate::views::reference_revision(&self.store, &self.revisions).await else {
            return;
        };
        if rev.fleet.reserved_labels().is_empty() {
            return;
        }
        let h = host.to_owned();
        let Ok(Some(record)) = self.store.call(move |db| db.hosts().get(&h)).await else {
            return;
        };
        let conflicts = crate::fleet::label_conflicts(&record, &rev.fleet);
        let what = conflicts
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ");
        if !self
            .guard
            .disagrees(&format!("{host}/labels"), what.clone())
        {
            return;
        }
        tracing::warn!(buckle.host = %host, reported = %what, "the agent reports reserved labels the server does not set that way; they are ignored");
        self.audit_entry(NewAudit {
            at: self.now(),
            actor: host.to_owned(),
            action: "host.label_conflict".into(),
            outcome: "ignored".into(),
            subject: Some(host.to_owned()),
            message: format!(
                "{host} reports {what}, but only the server sets reserved labels; its report is ignored"
            ),
            detail: Some(serde_json::json!({ "reported": conflicts, "server": record.labels })),
            trace_id: None,
        })
        .await;
    }

    /// Audits an agent reporting Tailscale tags other than the ones the
    /// server's own tailscaled verified for it. Selectors read the verified
    /// ones either way.
    async fn audit_tag_claims(&self, host: &str, facts: &serde_json::Value) {
        let h = host.to_owned();
        let Ok(Some(record)) = self.store.call(move |db| db.hosts().get(&h)).await else {
            return;
        };
        let Some(verified) = &record.verified_tags else {
            return;
        };
        let Some(reported) =
            buckle_core::selectors::lookup_path(facts, buckle_core::selectors::VERIFIED_TAGS_FACT)
        else {
            return;
        };
        let mut reported: Vec<String> = reported
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|t| t.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        reported.sort();
        let mut known = verified.clone();
        known.sort();
        let what = if reported == known {
            String::new()
        } else {
            format!("[{}] against [{}]", reported.join(", "), known.join(", "))
        };
        if !self.guard.disagrees(&format!("{host}/tags"), what) {
            return;
        }
        tracing::warn!(buckle.host = %host, ?reported, verified = ?known, "the agent reports Tailscale tags the tailnet does not confirm; the verified ones are used");
        self.audit_entry(NewAudit {
            at: self.now(),
            actor: host.to_owned(),
            action: "host.tags_mismatch".into(),
            outcome: "ignored".into(),
            subject: Some(host.to_owned()),
            message: format!(
                "{host} reports the Tailscale tags [{}], but the tailnet says [{}]; the verified tags are used",
                reported.join(", "),
                known.join(", ")
            ),
            detail: Some(serde_json::json!({ "reported": reported, "verified": known })),
            trace_id: None,
        })
        .await;
    }

    /// `IssueIdentity` for an audience `fleet.identities` names: a token for
    /// a system that is not a cluster target, granted to the hosts the
    /// entry's `hosts` selects in their trust context.
    async fn issue_audience_identity(
        &self,
        host: String,
        req: IssueIdentityRequest,
    ) -> Result<Response<IssuedIdentity>, Status> {
        if !req.target.is_empty() {
            return Err(Status::invalid_argument(
                "name a cluster target or an audience, not both",
            ));
        }
        let revision = self.or_stable(req.revision.clone()).await?;
        self.entitled_to(&host, &revision).await?;
        let h = host.clone();
        let (record, clusters) = self
            .store
            .call(move |db| Ok((db.hosts().get(&h)?, db.hosts().clusters()?)))
            .await
            .map_err(internal)?;
        let record = record.ok_or_else(|| Status::unauthenticated("unknown host"))?;
        let loaded = self
            .revisions
            .load(&revision)
            .await
            .map_err(|_| Status::not_found("no such revision"))?;
        let name = req.audience.clone();
        let denied = |reason: String| NewAudit {
            at: self.now(),
            actor: host.clone(),
            action: "identity.denied".into(),
            outcome: "denied".into(),
            subject: Some(name.clone()),
            message: format!("{host} was refused an identity for the audience {name}: {reason}"),
            detail: Some(serde_json::json!({ "audience": name, "revision": revision })),
            trace_id: None,
        };
        let Some(decl) = loaded.fleet.fleet.identities.get(&name) else {
            let reason = format!("revision {revision} declares no identity {name}");
            self.audit_entry(denied(reason.clone())).await;
            return Err(Status::not_found(reason));
        };
        let audience = decl.audience(&name).to_owned();
        // A cluster's auth method takes any token whose audience is its
        // name: never sign one that was not authorised as its credential.
        if loaded.fleet.fleet.clusters.contains_key(&audience)
            || clusters.iter().any(|c| c.id == audience)
        {
            let reason = format!("the audience {audience} is a cluster target");
            self.audit_entry(denied(reason.clone())).await;
            return Err(Status::permission_denied(reason));
        }
        let trusted = crate::fleet::trust_context(&record, &loaded.fleet);
        // An older commit that the host is still on grants nothing by itself.
        let in_force = crate::views::revisions_in_force(&self.store, &self.revisions).await;
        let allows = |r: &std::sync::Arc<Revision>| {
            let decl = r.fleet.fleet.identities.get(&name);
            decl.is_some_and(|decl| {
                decl.audience(&name) == audience
                    && crate::fleet::trust_context(&record, &r.fleet).matches(&decl.allow)
            })
        };
        if !trusted.matches(&decl.allow) || !in_force.iter().any(allows) {
            let reason = format!("{host} is not one of those the identity {name} allows");
            self.audit_entry(denied(reason.clone())).await;
            return Err(Status::permission_denied(reason));
        }
        let grant = crate::identity::AudienceGrant {
            host: host.clone(),
            audience,
            attributes: attributes_of(&record, &trusted),
        };
        let issued = self
            .identity
            .issue_for_audience(&grant, self.now())
            .map_err(internal)?;
        tracing::info!(
            buckle.host = %host,
            audience = %grant.audience,
            jti = %issued.id,
            "identity issued"
        );
        self.audit_entry(NewAudit {
            at: issued.issued_at,
            actor: host.clone(),
            action: "identity.issued".into(),
            outcome: "ok".into(),
            subject: Some(name.clone()),
            message: format!(
                "{host} was issued an identity for the audience {} until {}",
                grant.audience,
                issued.expires_at.format("%H:%M:%S UTC")
            ),
            detail: Some(serde_json::json!({
                "jti": issued.id,
                "audience": grant.audience,
                "revision": revision,
                "expires_at": issued.expires_at,
            })),
            trace_id: None,
        })
        .await;
        Ok(Response::new(IssuedIdentity {
            token: issued.token,
            expires_at: Some(prost_types::Timestamp {
                seconds: issued.expires_at.timestamp(),
                nanos: 0,
            }),
            issuer: self.identity.issuer().to_owned(),
            audience: grant.audience,
            id: issued.id,
        }))
    }

    /// Authenticates a session from its Hello. `Err` carries the rejection.
    async fn authenticate(
        &self,
        conn: &Peer,
        hello: &Hello,
        metadata_token: Option<String>,
    ) -> Result<Authenticated, (String, bool)> {
        // A whois that errored says nothing about the agent: the server could
        // not ask (tailscaled restarted, its socket went stale). Whatever the
        // token path then says, the agent is told to retry on its normal
        // backoff rather than the slow one for refused hosts.
        let peer = conn.addr;
        let mut whois_error = None;
        if self.uses(AgentAuth::Tailscale)
            && let (Some(peer), Some(whois)) = (peer, &self.whois)
            && whois.covers(&peer)
        {
            match whois.whois(&peer).await {
                Ok(Some(identity)) => {
                    if !hello.host_id.is_empty() && !identity.is_named(&hello.host_id) {
                        return Err((
                            format!(
                                "This agent claims to be '{}', but the tailnet says it is '{}'.",
                                hello.host_id, identity.node
                            ),
                            false,
                        ));
                    }
                    // Whois says who the peer is, not that it belongs to the
                    // fleet: nodes shared in from other tailnets reach us too.
                    let trust = &self.agents.tailscale;
                    let admitted = trust.admits(&identity.tags, identity.user.as_deref());
                    if trust.is_configured() && !admitted {
                        return Err((
                            format!(
                                "The tailnet node '{}' is not trusted as an agent; give it one of agents.tailscale.allowed_tags or have one of agents.tailscale.allowed_users own it.",
                                identity.node
                            ),
                            false,
                        ));
                    }
                    let id = identity.node.clone();
                    let now = self.now();
                    // A join command an admin created is that admin's
                    // approval: it skips `registration: approve`.
                    let joined = (!hello.token.is_empty())
                        .then(|| self.joins.redeem(&hello.token, &identity.node, now))
                        .flatten();
                    let status = if joined.is_some() {
                        HostStatus::Active
                    } else if admitted {
                        self.initial_status()
                    } else {
                        HostStatus::Pending
                    };
                    let labels = joined
                        .as_ref()
                        .map(|j| j.labels.clone())
                        .unwrap_or_default();
                    let status = self.onboarding_status(status, &labels).await;
                    let created = self
                        .store
                        .transaction(move |db| match db.hosts().get(&id)? {
                            // Enrolled with a token: the token is its identity,
                            // not whichever tailnet node carries its name.
                            Some(h) if h.token_hash.is_some() => Ok(None),
                            Some(h) => Ok(Some((h.status, false))),
                            None => {
                                db.hosts().create(&NewHost {
                                    id: id.clone(),
                                    status,
                                    token_hash: None,
                                    auth_method: "tailscale".into(),
                                    at: now,
                                })?;
                                if !labels.is_empty() {
                                    db.hosts().set_labels(&id, &labels)?;
                                }
                                Ok(Some((status, true)))
                            }
                        })
                        .await
                        .map_err(|e| (e.description().to_string(), true))?;
                    if let Some(j) = &joined
                        && !created.is_some_and(|c| c.1)
                    {
                        // Not a new host: the token stays for the one it was made for.
                        self.joins.release(&j.ticket);
                    }
                    let Some(created) = created else {
                        tracing::debug!(host = %identity.node, "a token-enrolled host on the tailnet; authenticating by token");
                        return self
                            .authenticate_by_token(Some(peer), hello, metadata_token)
                            .await;
                    };
                    if created.1 {
                        // A forgotten host registering afresh: the controller
                        // still excludes it until told.
                        self.controller.host_registered(&identity.node);
                        let mut how = match &joined {
                            Some(j) => format!(" with a join command from {}", j.created_by),
                            None => String::new(),
                        };
                        if let Some(hop) = &conn.proxy {
                            how.push_str(&format!(" through the proxy {hop}"));
                        }
                        self.audit_entry(NewAudit {
                            at: self.now(),
                            actor: "controller".into(),
                            action: "host.registered".into(),
                            outcome: "ok".into(),
                            subject: Some(identity.node.clone()),
                            message: format!(
                                "{} registered over the tailnet{how} ({:?})",
                                identity.node, created.0
                            ),
                            detail: conn.proxy.as_ref().map(proxy_detail),
                            trace_id: None,
                        })
                        .await;
                    }
                    return Ok(Authenticated {
                        host: identity.node,
                        issued_token: None,
                        status: created.0,
                        tags: Some(identity.tags),
                        until: None,
                    });
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::error!(error = %e, "tailscale whois failed; trying token authentication");
                    whois_error = Some(e.description().to_string());
                }
            }
        }
        let authed = self
            .authenticate_by_token(peer, hello, metadata_token)
            .await;
        match (authed, whois_error) {
            (Err((reason, _)), Some(error)) => Err((
                format!(
                    "The server could not ask tailscaled who this agent is ({error}), so it will be retried. {reason}"
                ),
                true,
            )),
            (authed, _) => authed,
        }
    }

    /// Whose token a plugin presented: see [`crate::workload`].
    async fn verify_workload(
        &self,
        hello: &Hello,
        revision: Option<&Revision>,
        clusters: &[crate::store::HostRecord],
    ) -> Result<crate::workload::Verified, (String, bool)> {
        let mut issuers = crate::workload::issuers(revision, clusters);
        if let Some(subject) = crate::workload::claimed_subject(&hello.workload_token) {
            let learned = |i: &crate::workload::Issuer| crate::workload::learned_key(i, &subject);
            let keys: Vec<String> = issuers.iter().map(learned).collect();
            let found = self.store.read(move |db| {
                let sets = keys.iter().map(|key| db.kv().get(key));
                sets.collect::<buckle_core::Result<Vec<_>>>()
            });
            let found = found
                .await
                .map_err(|e| (e.description().to_string(), true))?;
            for (issuer, learned) in issuers.iter_mut().zip(found) {
                issuer.learned = learned;
            }
        }
        let jwks = (!hello.workload_jwks.is_empty()).then_some(hello.workload_jwks.as_str());
        let verified = self.workload.verify(&issuers, &hello.workload_token, jwks);
        verified.await.map_err(|reason| (reason, false))
    }

    /// Whose the token of `hello` is, and the targets that take its plugin:
    /// by the reference revision, or else by one that a running rollout brings
    /// and that a target needs the plugin for.
    async fn identified(
        &self,
        hello: &Hello,
    ) -> Result<(crate::workload::Verified, Vec<String>), (String, bool)> {
        let clusters = self.store.read(|db| db.hosts().clusters()).await;
        let clusters = clusters.map_err(|e| (e.description().to_string(), true))?;
        let specs = crate::workload::specs(&clusters);
        let all = crate::views::revisions_in_force(&self.store, &self.revisions).await;
        let all: Vec<Option<&Revision>> = match all.is_empty() {
            true => vec![None],
            false => all.iter().map(|r| Some(&**r)).collect(),
        };
        let mut best = None;
        for revision in all {
            let verified = self.verify_workload(hello, revision, &clusters).await;
            let said = verified.map(|verified| {
                let who = (verified.issuer.as_str(), verified.subject.as_str());
                let drivers = offered(hello);
                let plugin =
                    crate::store::HostRecord::unknown(&hello.host_id, who, drivers, self.now());
                let fleet = crate::workload::fleet_of(revision);
                let served = fleet.map(|f| crate::workload::served(&plugin, f, &specs));
                (verified, served.unwrap_or_default())
            });
            if said.as_ref().is_ok_and(|(_, served)| !served.is_empty()) {
                return said;
            }
            if best.as_ref().is_none_or(Result::is_err) && (best.is_none() || said.is_ok()) {
                best = Some(said);
            }
        }
        best.unwrap_or_else(|| Err(("The server has no configuration yet.".into(), true)))
    }

    /// A plugin that runs in a cluster, by the token it has from there. It is
    /// enrolled, as active, once a target takes it: the repository's
    /// `served_by` is the operator's approval. Each session issues a token for
    /// the plugin's other calls.
    async fn authenticate_workload(&self, hello: &Hello) -> Result<Admitted, (String, bool)> {
        let failed = |e: buckle_core::Error| (e.description().to_string(), true);
        if !self.uses(AgentAuth::WorkloadIdentity) {
            return Admitted::refused(
                "This server does not accept workload identities; add `workload_identity` to agents.auth.",
            );
        }
        if !auth::valid_host_id(&hello.host_id) {
            return Admitted::refused(
                "A plugin needs a name (`BUCKLE_NAME`, or `host_id` in an agent's config) of letters, digits, '.', '_' or '-'.",
            );
        }
        let id = hello.host_id.clone();
        let known = self.store.read(move |db| db.hosts().target(&id));
        let known = known.await.map_err(failed)?;
        let (verified, served) = self.identified(hello).await?;
        let who = (verified.issuer.as_str(), verified.subject.as_str());
        let ours = known.as_ref().is_none_or(|h| match h.workload() {
            Some(before) => before == who,
            // Buckle 2 only noted which cluster it was for.
            None => {
                let cluster = h.issuer.as_deref().and_then(|i| i.strip_prefix("target:"));
                cluster.is_some_and(|c| served.iter().any(|t| t == c))
            }
        });
        if !ours {
            return Admitted::refused(format!(
                "'{}' is already the name of something else; give this plugin its own name (`BUCKLE_NAME`, or `host_id` in an agent's config), or forget the other first.",
                hello.host_id
            ));
        }
        if known.is_none() && served.is_empty() {
            return Ok(Admitted::Idle(verified));
        }
        let issued = auth::new_token();
        let (id, hash) = (hello.host_id.clone(), auth::hash_token(&issued));
        let (v, now) = (verified.clone(), self.now());
        let new = known.is_none();
        let status = self.store.transaction(move |db| {
            if let Some((key, keys)) = &v.learn {
                db.kv().set(key, keys)?;
            }
            if new {
                db.hosts().create(&NewHost {
                    id: id.clone(),
                    status: HostStatus::Active,
                    token_hash: None,
                    auth_method: crate::store::WORKLOAD_IDENTITY.into(),
                    at: now,
                })?;
            }
            db.hosts()
                .set_workload(&id, (&v.issuer, &v.subject), v.until)?;
            db.hosts().set_token_hash(&id, &hash)?;
            Ok(db.hosts().get(&id)?.map(|h| h.status))
        });
        let status = status.await.map_err(failed)?.unwrap_or(HostStatus::Active);
        self.audit_learned(&hello.host_id, &verified).await;
        if new {
            self.controller.host_registered(&hello.host_id);
            self.audit(
                "controller",
                "host.enrolled",
                &hello.host_id,
                format!(
                    "{} enrolled as '{}' of the issuer {}, which {} {}",
                    hello.host_id,
                    verified.subject,
                    verified.issuer,
                    match served.len() {
                        1 => "may serve",
                        _ => "may serve the targets",
                    },
                    served.join(", "),
                ),
            )
            .await;
        }
        Ok(Admitted::Enrolled(Authenticated {
            host: hello.host_id.clone(),
            issued_token: Some(issued),
            status,
            tags: None,
            until: Some(verified.until),
        }))
    }

    /// Notes the signing keys that a plugin brought, which count for it from
    /// now on.
    async fn audit_learned(&self, host: &str, verified: &crate::workload::Verified) {
        let Some((_, keys)) = &verified.learn else {
            return;
        };
        self.audit(
            host,
            "issuer.keys",
            host,
            format!(
                "{host} brought the signing keys {} of the issuer {}; they count for {} alone",
                crate::workload::key_ids(keys).join(", "),
                verified.issuer,
                verified.subject
            ),
        )
        .await;
    }

    /// The plugin of `host` presents a fresh token within its session. Returns
    /// until when that holds, or `None` for one that goes by no such token.
    async fn presented_again(
        &self,
        host: &str,
        hello: &Hello,
    ) -> Result<Option<DateTime<Utc>>, String> {
        if hello.workload_token.is_empty() {
            return Ok(None);
        }
        let id = host.to_owned();
        let record = self.store.read(move |db| db.hosts().get(&id));
        let record = record.await.map_err(|e| e.description().to_string())?;
        let (verified, _) = self.identified(hello).await.map_err(|(reason, _)| reason)?;
        let who = (verified.issuer.as_str(), verified.subject.as_str());
        if record.as_ref().and_then(|r| r.workload()) != Some(who) {
            return Err("It names somebody else than the session's first token.".into());
        }
        let (id, v) = (host.to_owned(), verified.clone());
        let stored = self.store.call(move |db| {
            if let Some((key, keys)) = &v.learn {
                db.kv().set(key, keys)?;
            }
            db.hosts()
                .set_workload(&id, (&v.issuer, &v.subject), v.until)
        });
        stored.await.map_err(|e| e.description().to_string())?;
        self.audit_learned(host, &verified).await;
        Ok(Some(verified.until))
    }

    /// The session of a plugin that no target takes. It is listed while it
    /// lasts, and ends as soon as a target does take it, so that it enrols.
    async fn idle_session(
        &self,
        hello: Hello,
        verified: crate::workload::Verified,
        mut inbound: AgentStream,
    ) -> ServerStream {
        let plugin = crate::store::HostRecord {
            agent_version: Some(hello.agent_version.clone()),
            ..crate::store::HostRecord::unknown(
                &hello.host_id,
                (&verified.issuer, &verified.subject),
                offered(&hello),
                self.now(),
            )
        };
        let Some(listed) = self.guard.idle.add(plugin.clone()) else {
            return rejected(
                "Too many plugins that no target takes are connected already.",
                true,
            );
        };
        tracing::info!(plugin = %plugin.id, issuer = %verified.issuer, subject = %verified.subject, "a plugin that no target takes connected");
        let welcome = Welcome {
            server_version: self.server_version.clone(),
            session_id: format!("idle-{}", listed.number()),
            status: IDLE.into(),
            ..Default::default()
        };
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<ServerMessage, Status>>(1);
        let svc = self.clone();
        tokio::spawn(async move {
            let _listed = listed;
            let mut until = verified.until;
            let mut again = tokio::time::interval(SELECTED_AGAIN);
            const CHANGED: &str =
                "Who the plugin is, or what takes it, has changed: connect again.";
            let why = loop {
                tokio::select! {
                    message = inbound.next() => match message {
                        Some(Ok(AgentMessage { msg: Some(agent_message::Msg::Hello(h)) })) => {
                            match svc.still_idle(&plugin, Some(&h)).await {
                                Some(fresh) => until = fresh.unwrap_or(until),
                                None => break CHANGED,
                            }
                        }
                        Some(Ok(_)) => {}
                        Some(Err(_)) | None => return,
                    },
                    _ = expiry(Some(until), svc.now()) => break EXPIRED,
                    _ = again.tick() => if svc.still_idle(&plugin, None).await.is_none() {
                        break CHANGED;
                    },
                }
            };
            let _ = tx.send(Err(Status::unavailable(why))).await;
            tracing::info!(plugin = %plugin.id, "the session of a plugin that no target took is over");
        });
        let first = ServerMessage {
            msg: Some(server_message::Msg::Welcome(welcome)),
        };
        let rest = tokio_stream::wrappers::ReceiverStream::new(rx);
        Box::pin(futures::stream::once(async move { Ok(first) }).chain(rest))
    }

    /// Whether `plugin` is still whom it was and no target takes it. With the
    /// `fresh` Hello that it sent, also until when its new token holds.
    async fn still_idle(
        &self,
        plugin: &crate::store::HostRecord,
        fresh: Option<&Hello>,
    ) -> Option<Option<DateTime<Utc>>> {
        let clusters = self.store.read(|db| db.hosts().clusters()).await.ok()?;
        let specs = crate::workload::specs(&clusters);
        let all = crate::views::revisions_in_force(&self.store, &self.revisions).await;
        if !crate::workload::served_in_any(plugin, &all, &specs).is_empty() {
            return None;
        }
        let Some(hello) = fresh.filter(|h| !h.workload_token.is_empty()) else {
            return Some(None);
        };
        let (verified, _) = self.identified(hello).await.ok()?;
        let same = plugin.workload() == Some((&verified.issuer, &verified.subject));
        same.then_some(Some(verified.until))
    }

    /// Notes that a plugin was refused for good. One that keeps trying is
    /// noted once for each reason, and a few times an hour at most.
    async fn refused(&self, peer: Option<SocketAddr>, name: &str, reason: &str) {
        let from = peer.map(|p| p.ip());
        let key = format!(
            "refused {}",
            from.map(|ip| ip.to_string()).unwrap_or_default()
        );
        let name: String = name.chars().filter(|c| !c.is_control()).take(128).collect();
        if !self.guard.disagrees(&key, format!("{name}: {reason}"))
            || !self.guard.refusals.allow(from)
        {
            return;
        }
        self.audit_entry(NewAudit {
            at: self.now(),
            actor: "controller".into(),
            action: "plugin.refused".into(),
            outcome: "denied".into(),
            subject: Some(name.clone()).filter(|n| !n.is_empty()),
            message: format!("A plugin that calls itself '{name}' was refused: {reason}"),
            detail: from.map(|ip| serde_json::json!({ "address": ip.to_string() })),
            trace_id: None,
        })
        .await;
    }

    /// Token authentication and bootstrap enrolment.
    async fn authenticate_by_token(
        &self,
        peer: Option<SocketAddr>,
        hello: &Hello,
        metadata_token: Option<String>,
    ) -> Result<Authenticated, (String, bool)> {
        if !self.uses(AgentAuth::Token) {
            return Err((
                "This server accepts agents over the tailnet only.".into(),
                false,
            ));
        }
        let token = if hello.token.is_empty() {
            metadata_token.unwrap_or_default()
        } else {
            hello.token.clone()
        };
        if token.is_empty() {
            return Err(("No token was presented.".into(), false));
        }
        let hash = auth::hash_token(&token);
        let h2 = hash.clone();
        let existing = self
            .store
            .call(move |db| db.hosts().by_token_hash(&h2))
            .await
            .map_err(|e| (e.description().to_string(), true))?;
        // The token of a plugin in a cluster is for its session's calls: a new
        // session takes the cluster's word again.
        if existing.as_ref().is_some_and(|host| host.issuer.is_some()) {
            return Err((
                "A plugin that proves itself by its cluster's token needs that to connect.".into(),
                false,
            ));
        }
        if let Some(host) = existing {
            if !hello.host_id.is_empty() && hello.host_id != host.id {
                return Err((
                    format!(
                        "This token belongs to '{}', not '{}'.",
                        host.id, hello.host_id
                    ),
                    false,
                ));
            }
            return Ok(Authenticated {
                host: host.id,
                issued_token: None,
                status: host.status,
                tags: None,
                until: None,
            });
        }
        // Anything that is not a per-host token is an enrolment attempt;
        // throttle them per address so neither the bootstrap token nor a
        // join token can be guessed.
        if !self.guard.allow_enrolment(peer.map(|p| p.ip())) {
            return Err((
                "Too many enrolment attempts from this address; try again in a minute.".into(),
                true,
            ));
        }
        if !auth::valid_host_id(&hello.host_id) {
            return Err((
                "Enrolment needs a host_id of letters, digits, '.', '_' or '-'.".into(),
                false,
            ));
        }
        let joined = self.joins.redeem(&token, &hello.host_id, self.now());
        let bootstrapped = self
            .agents
            .bootstrap_token
            .as_deref()
            .is_some_and(|b| auth::constant_time_eq(&token, b));
        if joined.is_none() && !bootstrapped {
            return Err(("The token is not recognised.".into(), false));
        }
        let id = hello.host_id.clone();
        let issued = auth::new_token();
        let issued_hash = auth::hash_token(&issued);
        // A join command is the creating admin's approval.
        let status = if joined.is_some() {
            HostStatus::Active
        } else {
            self.initial_status()
        };
        let labels = joined
            .as_ref()
            .map(|j| j.labels.clone())
            .unwrap_or_default();
        let status = self.onboarding_status(status, &labels).await;
        let now = self.now();
        let outcome = self
            .store
            .transaction(move |db| match db.hosts().get(&id)? {
                // Never hand a token for an identity that already exists:
                // an enrolled host presents its per-host token, and a host
                // registered over the tailnet never gets one this way. A
                // forgotten host has no row and enrols afresh.
                Some(h) => Ok(Err(h.id)),
                None => {
                    db.hosts().create(&NewHost {
                        id: id.clone(),
                        status,
                        token_hash: Some(issued_hash),
                        auth_method: "token".into(),
                        at: now,
                    })?;
                    if !labels.is_empty() {
                        db.hosts().set_labels(&id, &labels)?;
                    }
                    Ok(Ok(status))
                }
            })
            .await
            .map_err(|e| (e.description().to_string(), true))?;
        if let (Err(_), Some(j)) = (&outcome, &joined) {
            self.joins.release(&j.ticket);
        }
        match outcome {
            Err(id) => Err((
                format!(
                    "'{id}' is already registered; present its per-host token, or forget it in the UI to enrol it again. A second plugin needs a name of its own (`BUCKLE_NAME`, or `host_id` in an agent's config)."
                ),
                false,
            )),
            Ok(status) => {
                // A forgotten host enrolling afresh: the controller still
                // excludes it until told.
                self.controller.host_registered(&hello.host_id);
                let how = match &joined {
                    Some(j) => format!("a join command from {}", j.created_by),
                    None => "the bootstrap token".into(),
                };
                self.audit(
                    "controller",
                    "host.enrolled",
                    &hello.host_id,
                    format!("{} enrolled with {how} ({status:?})", hello.host_id),
                )
                .await;
                Ok(Authenticated {
                    host: hello.host_id.clone(),
                    issued_token: Some(issued),
                    status,
                    tags: None,
                    until: None,
                })
            }
        }
    }

    /// Authenticates a unary/streaming content call by per-host token or whois.
    /// The tailnet DNS name the server's own tailscaled gives `host`, the
    /// caller [`Self::caller`] identified: `None` off a tailnet, and for a
    /// caller known by a token.
    async fn tailnet_name<T>(&self, request: &Request<T>, host: &str) -> Option<String> {
        self.tailnet_name_at(&Peer::of(request), host).await
    }

    /// [`Self::tailnet_name`] for a connection already accepted.
    async fn tailnet_name_at(&self, conn: &Peer, host: &str) -> Option<String> {
        if !self.uses(AgentAuth::Tailscale) {
            return None;
        }
        let (peer, whois) = (conn.addr?, self.whois.as_ref()?);
        if !whois.covers(&peer) {
            return None;
        }
        let identity = whois.whois(&peer).await.ok()??;
        (identity.node == host)
            .then_some(identity.dns_name)
            .flatten()
    }

    pub(super) async fn caller<T>(&self, request: &Request<T>) -> Result<String, Status> {
        let mut unknown = Status::unauthenticated("present the per-host token");
        let identity = match (Peer::of(request).addr, &self.whois) {
            (Some(peer), Some(whois))
                if self.uses(AgentAuth::Tailscale) && whois.covers(&peer) =>
            {
                whois.whois(&peer).await.unwrap_or_else(|e| {
                    tracing::warn!(%peer, error = %e, "the tailnet could not be asked who a caller is");
                    unknown = Status::unavailable("the tailnet could not be asked who you are");
                    None
                })
            }
            _ => None,
        };
        if let Some(identity) = identity {
            let trust = &self.agents.tailscale;
            if trust.is_configured() && !trust.admits(&identity.tags, identity.user.as_deref()) {
                return Err(Status::permission_denied(
                    "this tailnet node is not trusted as an agent",
                ));
            }
            let (node, tags) = (identity.node.clone(), identity.tags.clone());
            let token_enrolled = self
                .store
                .call(move |db| {
                    let token_enrolled = db
                        .hosts()
                        .get(&node)?
                        .is_some_and(|h| h.token_hash.is_some());
                    if !token_enrolled {
                        // Whois just answered: a tag changed since the
                        // session began counts from this call on.
                        db.hosts().set_verified_tags(&node, Some(&tags))?;
                    }
                    Ok(token_enrolled)
                })
                .await
                .map_err(internal)?;
            if !token_enrolled {
                return Ok(identity.node);
            }
        }
        let token = request
            .metadata()
            .get(buckle_proto::TOKEN_METADATA_KEY)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
            .ok_or_else(|| unknown.clone())?;
        let hash = auth::hash_token(&token);
        self.store
            .call(move |db| db.hosts().by_token_hash(&hash))
            .await
            .map_err(internal)?
            .filter(|h| h.token_until.is_none_or(|until| until > self.now()))
            .map(|h| h.id)
            .ok_or(match unknown.code() {
                tonic::Code::Unavailable => unknown,
                _ => Status::unauthenticated("the token is not recognised"),
            })
    }

    /// The revisions `host` may fetch content and secrets for: only an
    /// active host, and only the stable revision and the revisions its
    /// rollouts assign it (design §06: content and secrets are scoped to what
    /// the host is meant to run). A host that serves clusters or stacks
    /// fetches the revisions they are on and move to as well.
    async fn entitled(&self, host: &str) -> Result<BTreeSet<String>, Status> {
        let h = host.to_owned();
        let (record, mut revisions, stable) = self
            .store
            .call(move |db| {
                let mut revisions = db.rollouts().revisions_for_host(&h)?;
                let (clusters, stacks) = (db.hosts().clusters()?, db.hosts().stacks()?);
                for served in clusters.into_iter().chain(stacks) {
                    if served.steward.as_deref() == Some(h.as_str()) {
                        revisions.extend(served.applied_revision);
                    }
                }
                Ok((
                    db.hosts().get(&h)?,
                    revisions,
                    db.kv().get(crate::store::kv::keys::STABLE_REVISION)?,
                ))
            })
            .await
            .map_err(internal)?;
        let record =
            record.ok_or_else(|| Status::permission_denied("the host is not registered"))?;
        if record.status != HostStatus::Active {
            return Err(Status::permission_denied("the host is not active"));
        }
        revisions.extend(stable);
        Ok(revisions)
    }

    /// `revision`, or the one that the fleet has settled on.
    pub(super) async fn or_stable(&self, revision: String) -> Result<String, Status> {
        if !revision.is_empty() {
            return Ok(revision);
        }
        self.store
            .call(|db| db.kv().get(crate::store::kv::keys::STABLE_REVISION))
            .await
            .map_err(internal)?
            .ok_or_else(|| Status::failed_precondition("the fleet has no stable revision"))
    }

    /// Whether `host` was ever asked to bring `target` to `revision`.
    async fn was_given(&self, host: &str, target: &str, revision: &str) -> bool {
        let given = self.entitled(host).await;
        if given.is_ok_and(|given| given.contains(revision)) {
            return true;
        }
        let (target, revision) = (target.to_owned(), revision.to_owned());
        let rows = self
            .store
            .read(move |db| db.rollouts().brought(&target, &revision));
        rows.await.unwrap_or(false)
    }

    /// Checks that `host` may fetch `revision` and that it is valid.
    pub(super) async fn entitled_to(&self, host: &str, revision: &str) -> Result<(), Status> {
        if !self.entitled(host).await?.contains(revision) {
            return Err(Status::permission_denied(
                "the revision is not assigned to this host",
            ));
        }
        Ok(())
    }

    async fn welcome(
        &self,
        host: &str,
        authed: &Authenticated,
        session_id: u64,
        protocol: Protocol,
    ) -> Welcome {
        let h = host.to_owned();
        let record = self
            .store
            .call(move |db| {
                let rec = db.hosts().get(&h)?;
                let facts = db.hosts().facts_or_null(&h)?;
                let paused: Vec<String> = db.paused().of(&h)?.into_iter().map(|u| u.unit).collect();
                Ok((rec, facts, paused))
            })
            .await;
        let (record, facts, paused_modules) = match record {
            // Nothing that an agent of Buckle 2 could work with.
            Ok((Some(r), ..)) if protocol == Protocol::V1 => {
                return Welcome {
                    server_version: self.server_version.clone(),
                    session_id: session_id.to_string(),
                    status: status_str(authed.status).into(),
                    issued_token: authed.issued_token.clone().unwrap_or_default(),
                    labels: r.labels.into_iter().collect(),
                    local_runs: Some(buckle_proto::v1::LocalRuns { apply_off: true }),
                    ..Default::default()
                };
            }
            Ok((Some(r), f, p)) => (r, f, p),
            _ => {
                return Welcome {
                    server_version: self.server_version.clone(),
                    session_id: session_id.to_string(),
                    status: status_str(authed.status).into(),
                    issued_token: authed.issued_token.clone().unwrap_or_default(),
                    local_runs: Some(self.agents.local_runs.to_proto()),
                    ..Default::default()
                };
            }
        };
        let stable = crate::views::stable_revision(&self.store, &self.revisions).await;
        let secrets = match (&stable, record.status) {
            // An in-cluster executor runs no modules, so it holds no host secrets.
            (Some(rev), HostStatus::Active) if record.has_machine() => {
                let ctx = crate::fleet::record_context(&record, &facts, &rev.fleet);
                let trusted = crate::fleet::trust_context(&record, &rev.fleet);
                Some(self.secrets.for_host(rev, &ctx, &trusted).await)
            }
            _ => Some(SecretBundle::default()),
        };
        let stable_tree_digest = match &stable {
            Some(rev) => {
                let id = rev.id.0.clone();
                self.store
                    .call(move |db| Ok(db.revisions().get(&id)?.and_then(|r| r.tarball_digest)))
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_default()
            }
            None => String::new(),
        };
        Welcome {
            paused_modules,
            stable_tree_digest,
            server_version: self.server_version.clone(),
            session_id: session_id.to_string(),
            stable_revision: stable.map(|r| r.id.0.clone()).unwrap_or_default(),
            issued_token: authed.issued_token.clone().unwrap_or_default(),
            labels: record.labels.clone().into_iter().collect(),
            status: status_str(record.status).into(),
            secrets,
            local_runs: Some(self.agents.local_runs.to_proto()),
        }
    }

    /// A durable report the store has committed (now, or on an earlier
    /// arrival when `first` is false). It is acknowledged only once the
    /// controller has saved its reaction (the pending copy is then gone): a
    /// crash in between leaves the pending copy, replayed at start-up, and
    /// the agent re-sends the unacknowledged report.
    async fn durable(&self, host: &str, id: u64, first: bool, msg: agent_message::Msg) {
        let run = crate::rollout::reported_run(&msg);
        let forward = first || {
            let key = crate::rollout::pending_report_key(host, id, &run);
            self.store
                .call(move |db| db.kv().get(&key))
                .await
                .map(|v| v.is_some())
                .unwrap_or(true)
        };
        if !forward {
            tracing::debug!(buckle.host = %host, report = id, "a report already stored and reacted to; acknowledging it again");
            self.ack(host, vec![id]);
            return;
        }
        let saved = self.controller.durable_report(host, id, msg);
        match tokio::time::timeout(DURABLE_ACK_TIMEOUT, saved).await {
            Ok(Ok(true)) => self.ack(host, vec![id]),
            Ok(_) => {
                tracing::warn!(buckle.host = %host, report = id, "the controller stopped before saving its reaction to a report; not acknowledging it");
            }
            Err(_) => {
                tracing::warn!(buckle.host = %host, report = id, "the controller has not saved its reaction to a report yet; not acknowledging it (the agent re-sends it)");
            }
        }
    }

    /// Acknowledges durable reports the store has committed.
    pub(super) fn ack(&self, host: &str, report_ids: Vec<u64>) {
        self.sessions.send(
            host,
            ServerMessage {
                msg: Some(server_message::Msg::Ack(Ack { report_ids })),
            },
        );
    }

    /// An apply event of a run started at the host's own command line: the
    /// run is recorded under the agent's id for it, with who ran it.
    async fn local_event(&self, host: &str, e: &buckle_proto::v1::ApplyEvent) {
        let Some(origin) = e.local.clone().filter(|o| !o.run_id.is_empty()) else {
            return;
        };
        let now = self.now();
        let StepEvent {
            event,
            parsed,
            key,
            module,
            step_id,
            state,
        } = StepEvent::of(e);
        tracing::debug!(buckle.host = %host, run = %origin.run_id, key = %key, event = %event, "local apply event");
        let (h, revision, digest) = (host.to_owned(), e.revision.clone(), e.plan_digest.clone());
        let run = self
            .store
            .transaction(move |db| {
                let run = match db.runs().get(&h, &origin.run_id)? {
                    // Not a local run of this host: the id is someone
                    // else's.
                    Some(run) if run.local.is_none() => return Ok(None),
                    Some(run) => run,
                    None if db.runs().exists(&origin.run_id)? => return Ok(None),
                    None => {
                        let run = RunRecord {
                            id: origin.run_id.clone(),
                            host: h.clone(),
                            rollout: None,
                            revision,
                            plan_digest: digest,
                            started_at: now,
                            finished_at: now,
                            outcome: crate::store::RUNNING.to_owned(),
                            changes: 0,
                            removals: 0,
                            error: None,
                            trace_id: None,
                            outcome_json: None,
                            action: None,
                            local: Some(local_user(&origin)),
                        };
                        db.runs().add(&run)?;
                        run
                    }
                };
                db.runs().record_event(
                    &run.id,
                    &key,
                    module.as_deref(),
                    step_id.as_deref(),
                    state.as_deref(),
                    &event,
                    now,
                )?;
                Ok(Some(run))
            })
            .await;
        match run {
            Ok(Some(run)) => {
                if let Some(event) = &parsed {
                    self.events.publish(LiveEvent::RunProgress {
                        progress: crate::views::progress(&run, event, now),
                    });
                }
            }
            Ok(None) => {
                tracing::warn!(buckle.host = %host, "a local apply event names a run that is not a local run; ignoring it");
            }
            Err(e) => {
                tracing::warn!(buckle.host = %host, error = %e, "a local apply event could not be stored");
            }
        }
    }

    /// The result of a run started at the host's own command line. It
    /// re-applied the revision the host is on, so no rollout hears of it:
    /// the run is recorded with who ran it, audited and acknowledged.
    async fn local_result(&self, host: &str, r: &buckle_proto::v1::ApplyResult) {
        let Some(origin) = r.local.clone().filter(|o| !o.run_id.is_empty()) else {
            return;
        };
        let now = self.now();
        let duration = r
            .duration
            .as_ref()
            .map(|d| {
                chrono::Duration::seconds(d.seconds) + chrono::Duration::nanoseconds(d.nanos as i64)
            })
            .unwrap_or_default();
        let outcome: Option<buckle_core::engine::ApplyOutcome> =
            serde_json::from_slice(&r.outcome_json).ok();
        let user = local_user(&origin);
        let result = RunRecord {
            id: origin.run_id.clone(),
            host: host.to_owned(),
            rollout: None,
            revision: r.revision.clone(),
            plan_digest: r.plan_digest.clone(),
            started_at: now - duration,
            finished_at: now,
            outcome: if r.succeeded {
                "succeeded"
            } else if r.needs_attention {
                "needs_attention"
            } else {
                "failed"
            }
            .into(),
            changes: r.changes,
            removals: r.removals,
            error: (!r.error.is_empty()).then(|| r.error.clone()),
            trace_id: None,
            outcome_json: (!r.outcome_json.is_empty())
                .then(|| String::from_utf8_lossy(&r.outcome_json).into_owned()),
            action: None,
            local: Some(user.clone()),
        };
        let (agent, report_id) = (host.to_owned(), r.report_id);
        let stored = self
            .store
            .transaction(move |db| {
                if report_id != 0
                    && !db.reports().first_arrival(
                        &agent,
                        report_id,
                        &result.id,
                        "local_apply_result",
                        now,
                    )?
                {
                    return Ok(None);
                }
                let mut run = result;
                match db.runs().get(&run.host, &run.id)? {
                    // Not a local run of this host: the id is someone
                    // else's.
                    Some(open) if open.local.is_none() => return Ok(None),
                    Some(open) => {
                        run.started_at = open.started_at;
                        run.trace_id = open.trace_id;
                        db.runs().finish(&run)?;
                    }
                    None if db.runs().exists(&run.id)? => return Ok(None),
                    None => {
                        db.runs().add(&run)?;
                    }
                }
                Ok(Some(run))
            })
            .await;
        let run = match stored {
            Err(e) => {
                // Unacknowledged, so the agent sends it again.
                tracing::warn!(buckle.host = %host, error = %e, "a local apply's result could not be stored");
                return;
            }
            Ok(run) => run,
        };
        if let Some(run) = run {
            self.events.publish(LiveEvent::RunProgress {
                progress: crate::views::finished_progress(&run, outcome.as_ref()),
            });
            let how = match run.outcome.as_str() {
                "succeeded" if run.changes == 1 => "1 change".to_owned(),
                "succeeded" => format!("{} changes", run.changes),
                _ => format!(
                    "it failed: {}",
                    run.error.as_deref().unwrap_or("no reason given")
                ),
            };
            self.audit(
                &format!("{user}@{host}"),
                "host.apply.local",
                host,
                format!(
                    "{user} (uid {}) re-applied revision {} from {host}'s own command line: {how}",
                    origin.uid,
                    run.revision.get(..8).unwrap_or(&run.revision),
                ),
            )
            .await;
            self.publish_host(host).await;
        }
        if report_id != 0 {
            self.ack(host, vec![report_id]);
        }
    }

    /// Whether what `host` says of `target` (empty: of its own machine) counts:
    /// it was given the target or a run there, or may be.
    async fn may_speak_for(&self, host: &str, target: &str) -> buckle_core::Result<bool> {
        if target.is_empty() {
            return Ok(true);
        }
        let (h, t) = (host.to_owned(), target.to_owned());
        let asked = self.store.read(move |db| {
            let of = db.hosts().target(&t)?;
            if of
                .as_ref()
                .is_some_and(|t| t.kind == buckle_api::TargetKind::Host)
            {
                return Ok((Some(false), None, Vec::new()));
            }
            let steward = of.and_then(|t| t.steward);
            let given = steward.as_deref() == Some(h.as_str())
                || db.rollouts().speaks_for(&h, &t)?
                || db.hosts().leased(&t)?.as_deref() == Some(h.as_str());
            let clusters = db.hosts().clusters()?;
            Ok((given.then_some(true), db.hosts().get(&h)?, clusters))
        });
        let (given, record, clusters) = asked.await?;
        if let Some(given) = given {
            return Ok(given);
        }
        if let (Some(stack), Some(states)) = (buckle_core::stacks::of_target(target), &self.stacks)
            && let Ok(Some(lock)) = states.locked(stack).await
            && lock.holder.host == host
        {
            return Ok(true);
        }
        let Some(record) = record else {
            return Ok(false);
        };
        let specs = crate::workload::specs(&clusters);
        let all = crate::views::revisions_in_force(&self.store, &self.revisions).await;
        Ok(all.iter().any(|revision| {
            let unit = buckle_core::stacks::of_target(target).and_then(|s| revision.stack(s));
            let on = unit.map_or(target, |unit| &unit.config.runner);
            crate::workload::serves(&record, on, &revision.fleet, |id| specs.get(id).cloned())
        }))
    }

    async fn route(&self, host: &str, msg: agent_message::Msg) {
        // A steward's answer to a node operation goes to the call waiting
        // for it and nowhere else: it may carry a join token.
        let msg = match msg {
            // Answers to the rollouts' own operations (a node drained
            // around a disruptive run) go to the controller, which checks
            // they come from the steward it asked.
            agent_message::Msg::NodeOperation(done)
                if done.op_id.starts_with(crate::rollout::NODE_OP_PREFIX) =>
            {
                self.controller
                    .agent_message(host, agent_message::Msg::NodeOperation(done));
                return;
            }
            agent_message::Msg::NodeOperation(done) => {
                let outcome = match done.result {
                    Some(result) if done.error.is_empty() => Ok(result),
                    _ => Err(done.error),
                };
                self.node_ops.answer(&done.op_id, host, outcome);
                return;
            }
            // A run started at the host's own command line is recorded
            // with who ran it and is no part of any rollout.
            agent_message::Msg::Apply(e) if e.local.is_some() => {
                return self.local_event(host, &e).await;
            }
            agent_message::Msg::Result(r) if r.local.is_some() => {
                return self.local_result(host, &r).await;
            }
            other => other,
        };
        // A report naming a cluster target is about that target, not the
        // executor that sent it: its facts, plan, run, health and drift are
        // stored under the cluster's row. Report ids stay the agent's.
        let target: String = match &msg {
            agent_message::Msg::Facts(f) => f.target.clone(),
            agent_message::Msg::Plan(p) => p.target.clone(),
            agent_message::Msg::Apply(e) => e.target.clone(),
            agent_message::Msg::Result(r) => r.target.clone(),
            agent_message::Msg::Health(r) => r.target.clone(),
            agent_message::Msg::Drift(d) => d.target.clone(),
            agent_message::Msg::Action(a) => a.target.clone(),
            agent_message::Msg::TargetStatus(s) => s.target.clone(),
            _ => String::new(),
        };
        // Agent ids survive a restart of the plugin, so a report nobody takes
        // is acknowledged, or it would come back for good.
        let durable_id = match &msg {
            agent_message::Msg::Result(r) if r.report_id != 0 => Some(r.report_id),
            agent_message::Msg::Rollback(lr) if lr.report_id != 0 => Some(lr.report_id),
            agent_message::Msg::Action(a) if a.report_id != 0 => Some(a.report_id),
            _ => None,
        };
        let mut msg = msg;
        if let agent_message::Msg::Result(r) = &mut msg
            && !r.target.is_empty()
            && !r.applied_revision.is_empty()
            && !self.was_given(host, &r.target, &r.applied_revision).await
        {
            tracing::warn!(buckle.host = %host, target = %r.target, revision = %r.applied_revision, "a plugin says that a target is on a revision that it was never given; that is not recorded");
            r.applied_revision.clear();
        }
        let about = crate::rollout::reported_run(&msg);
        match self.may_speak_for(host, &target).await {
            Ok(true) => {}
            Ok(false) => {
                if self
                    .guard
                    .disagrees(&format!("speaks {host}"), target.clone())
                {
                    tracing::warn!(buckle.host = %host, %target, "a plugin reported on a target that it does not serve; the report is dropped");
                }
                if let Some(id) = durable_id {
                    self.ack(host, vec![id]);
                }
                return;
            }
            Err(error) => {
                tracing::warn!(buckle.host = %host, %target, %error, "a report could not be taken: whether the plugin serves its target is not known");
                return;
            }
        }
        match &msg {
            agent_message::Msg::Result(r) if r.cut && !r.run_id.is_empty() => {
                self.run_cut(host, &target, &r.workload, &r.run_id).await
            }
            agent_message::Msg::Plan(buckle_proto::v1::PlanResult {
                run_id, workload, ..
            })
            | agent_message::Msg::Result(buckle_proto::v1::ApplyResult {
                run_id, workload, ..
            }) if !run_id.is_empty() => self.run_over(host, &target, workload, run_id).await,
            agent_message::Msg::Apply(e) if e.action_id.is_empty() => {
                self.run_begins(host, &target, &e.workload).await
            }
            _ => {}
        }
        let now = self.now();
        let subject: &str = if target.is_empty() { host } else { &target };
        // What a cluster's steward reports from its watch (facts, idle
        // health, drift, reachability) counts only from the steward: a lane
        // still running on a host whose lease moved is told to stop.
        let watch_report = match &msg {
            agent_message::Msg::Facts(_)
            | agent_message::Msg::Drift(_)
            | agent_message::Msg::TargetStatus(_) => true,
            agent_message::Msg::Health(r) => r.scope == buckle_proto::v1::HealthScope::Drift as i32,
            _ => false,
        };
        if !target.is_empty() && watch_report {
            let t = target.clone();
            let steward = self
                .store
                .call(move |db| db.hosts().leased(&t))
                .await
                .ok()
                .flatten();
            if steward.as_deref() != Some(host) {
                tracing::debug!(buckle.host = %host, target = %target, steward = steward.as_deref().unwrap_or(""), "a watch report from a host that does not steward the cluster; releasing it");
                self.controller.stale_steward(host, &target);
                return;
            }
        }
        let h = subject.to_owned();
        let agent = host.to_owned();
        // Durable reports (ApplyResult, LocalRollback) carry a report id the
        // agent keeps until acknowledged; it re-sends them after every
        // Welcome, so only their first arrival has effects. `first` is
        // `Ok(true)` for every first arrival (and every other message).
        let stored: buckle_core::Result<bool> = match &msg {
            agent_message::Msg::Facts(f) => {
                let facts: serde_json::Value =
                    serde_json::from_slice(&f.json).unwrap_or(serde_json::Value::Null);
                if f.target.is_empty() {
                    self.audit_tag_claims(host, &facts).await;
                }
                self.store
                    .call(move |db| db.hosts().record_facts(&h, &facts, now))
                    .await
                    .map(|()| true)
            }
            agent_message::Msg::Heartbeat(hb) => {
                let applied = hb.applied_revision.clone();
                self.store
                    .call(move |db| {
                        db.hosts().touch(&h, now)?;
                        if !applied.is_empty() {
                            db.hosts().set_applied_revision(&h, &applied)?;
                        }
                        Ok(())
                    })
                    .await
                    .map(|()| true)
            }
            agent_message::Msg::Plan(p) => {
                let digest = p.digest.clone();
                self.store
                    .call(move |db| {
                        if digest.is_empty() {
                            Ok(())
                        } else {
                            db.hosts().set_last_plan_digest(&h, &digest)
                        }
                    })
                    .await
                    .map(|()| true)
            }
            agent_message::Msg::Apply(e) => {
                let StepEvent {
                    event,
                    parsed,
                    key,
                    module,
                    step_id,
                    state,
                } = StepEvent::of(e);
                tracing::debug!(buckle.host = %host, key = %key, event = %event, "apply event");
                let (digest, revision) = (e.plan_digest.clone(), e.revision.clone());
                let action_id = e.action_id.clone();
                let run = self
                    .store
                    .transaction(move |db| {
                        let run = if action_id.is_empty() {
                            open_run(db, &h, &revision, &digest, now)?
                        } else {
                            match db.runs().get(&h, &action_id)? {
                                Some(run) => run,
                                // Not one this server started: nowhere to
                                // record it.
                                None => return Ok(None),
                            }
                        };
                        db.runs().record_event(
                            &run.id,
                            &key,
                            module.as_deref(),
                            step_id.as_deref(),
                            state.as_deref(),
                            &event,
                            now,
                        )?;
                        Ok(Some(run))
                    })
                    .await;
                run.map(|run| {
                    if let (Some(run), Some(event)) = (&run, &parsed) {
                        self.events.publish(LiveEvent::RunProgress {
                            progress: crate::views::progress(run, event, now),
                        });
                    }
                    true
                })
            }
            agent_message::Msg::Action(a) => {
                let duration = a
                    .duration
                    .as_ref()
                    .map(|d| {
                        chrono::Duration::seconds(d.seconds)
                            + chrono::Duration::nanoseconds(d.nanos as i64)
                    })
                    .unwrap_or_default();
                let outcome: Option<buckle_core::engine::ApplyOutcome> =
                    serde_json::from_slice(&a.outcome_json).ok();
                let label = format!("{}/{}", a.module, a.action);
                let result = RunRecord {
                    id: a.action_id.clone(),
                    host: h.clone(),
                    rollout: None,
                    revision: a.revision.clone(),
                    plan_digest: a.plan_digest.clone(),
                    started_at: now - duration,
                    finished_at: now,
                    outcome: if a.succeeded { "succeeded" } else { "failed" }.into(),
                    changes: a.changes,
                    removals: 0,
                    error: (!a.error.is_empty()).then(|| a.error.clone()),
                    trace_id: None,
                    outcome_json: (!a.outcome_json.is_empty())
                        .then(|| String::from_utf8_lossy(&a.outcome_json).into_owned()),
                    action: Some(label.clone()),
                    local: None,
                };
                let pending = durable_id.map(|id| {
                    (
                        crate::rollout::pending_report_key(host, id, &about),
                        crate::rollout::encode_pending_report(host, id, &msg),
                    )
                });
                let stored = self
                    .store
                    .transaction(move |db| {
                        if let Some(id) = durable_id
                            && !db.reports().first_arrival(
                                &agent,
                                id,
                                &result.id,
                                "action_result",
                                now,
                            )?
                        {
                            return Ok(None);
                        }
                        if let Some((key, value)) = &pending {
                            db.kv().set(key, value)?;
                        }
                        let mut run = result;
                        match db.runs().get(&run.host, &run.id)? {
                            Some(open) => {
                                run.started_at = open.started_at;
                                run.trace_id = open.trace_id;
                                db.runs().finish(&run)?;
                            }
                            None => {
                                db.runs().add(&run)?;
                            }
                        }
                        Ok(Some(run))
                    })
                    .await;
                stored.map(|run| match run {
                    Some(run) => {
                        self.events.publish(LiveEvent::RunProgress {
                            progress: crate::views::finished_progress(&run, outcome.as_ref()),
                        });
                        true
                    }
                    None => false,
                })
            }
            agent_message::Msg::Result(r) => {
                let duration = r
                    .duration
                    .as_ref()
                    .map(|d| {
                        chrono::Duration::seconds(d.seconds)
                            + chrono::Duration::nanoseconds(d.nanos as i64)
                    })
                    .unwrap_or_default();
                let outcome: Option<buckle_core::engine::ApplyOutcome> =
                    serde_json::from_slice(&r.outcome_json).ok();
                let run = RunRecord {
                    id: String::new(),
                    host: h.clone(),
                    rollout: None,
                    revision: r.revision.clone(),
                    plan_digest: r.plan_digest.clone(),
                    started_at: now - duration,
                    finished_at: now,
                    outcome: if r.succeeded {
                        "succeeded"
                    } else if r.needs_attention {
                        "needs_attention"
                    } else {
                        "failed"
                    }
                    .into(),
                    changes: r.changes,
                    removals: r.removals,
                    error: (!r.error.is_empty()).then(|| r.error.clone()),
                    trace_id: None,
                    outcome_json: (!r.outcome_json.is_empty())
                        .then(|| String::from_utf8_lossy(&r.outcome_json).into_owned()),
                    action: None,
                    local: None,
                };
                let covered = match &outcome {
                    Some(outcome) if r.succeeded => outcome.units(),
                    _ => BTreeSet::new(),
                };
                // A placement's result speaks for one workload: the cluster
                // is on the revision once every placement is (the
                // controller records that).
                let applied =
                    (r.succeeded && !r.applied_revision.is_empty() && r.workload.is_empty())
                        .then(|| r.applied_revision.clone());
                let pending = durable_id.map(|id| {
                    (
                        crate::rollout::pending_report_key(host, id, &about),
                        crate::rollout::encode_pending_report(host, id, &msg),
                    )
                });
                let about = about.clone();
                let stored = self
                    .store
                    .transaction(move |db| {
                        if let Some(id) = durable_id
                            && !db.reports().first_arrival(
                                &agent,
                                id,
                                &about,
                                "apply_result",
                                now,
                            )?
                        {
                            return Ok(None);
                        }
                        // Kept until the controller has saved its reaction
                        // (replayed at start-up otherwise).
                        if let Some((key, value)) = &pending {
                            db.kv().set(key, value)?;
                        }
                        let run = finish_run(db, run)?;
                        if let Some(a) = applied {
                            db.hosts().set_applied_revision(&run.host, &a)?;
                        }
                        if !covered.is_empty() {
                            db.drift()
                                .clear(&run.host, covered.iter().map(String::as_str))?;
                        }
                        Ok(Some(run))
                    })
                    .await;
                stored.map(|run| match run {
                    Some(run) => {
                        self.events.publish(LiveEvent::RunProgress {
                            progress: crate::views::finished_progress(&run, outcome.as_ref()),
                        });
                        true
                    }
                    None => false,
                })
            }
            agent_message::Msg::Health(report) => {
                let scope = buckle_proto::v1::HealthScope::try_from(report.scope)
                    .ok()
                    .and_then(|s| s.to_core())
                    .map(|s| format!("{s:?}").to_lowercase())
                    .unwrap_or_else(|| "unknown".into());
                let mut events: Vec<HealthEventRecord> = report
                    .results
                    .iter()
                    .map(|r| HealthEventRecord {
                        rollout: None,
                        revision: String::new(),
                        until: None,
                        scope: scope.clone(),
                        module: r.module.clone(),
                        check: r.check.clone(),
                        kind: r.kind.clone(),
                        required: r.required,
                        status: if r.paused {
                            "paused"
                        } else if r.unknown {
                            "unknown"
                        } else if r.passed {
                            "pass"
                        } else {
                            "fail"
                        }
                        .into(),
                        reason: (!r.reason.is_empty()).then(|| r.reason.clone()),
                        at: now,
                    })
                    .collect();
                // A drift pass reads every check there is, and so does any
                // reading of a stack; a bake may read one unit's. Checks that
                // could not run say so in place of the rest.
                let whole = report.workload.is_empty()
                    && (matches!(scope.as_str(), "drift" | "manual")
                        || buckle_core::stacks::of_target(&h).is_some())
                    && !events.iter().any(|e| e.kind == "agent");
                let revision = report.revision.clone();
                self.store
                    .transaction(move |db| {
                        // A workload whose removal applied is gone: a reading
                        // of it (one taken at the revision still applied while
                        // the rest of its rollout finishes) is not a failure.
                        let placed = db
                            .placements()
                            .placed(&h, &events.iter().map(|e| e.module.as_str()).collect())?;
                        events.retain(|e| {
                            e.kind == "agent"
                                || placed.as_ref().is_none_or(|p| p.contains(&e.module))
                        });
                        // The readings belong to the epoch of the revision
                        // they ran against: its newest run's rollout.
                        let run = if revision.is_empty() {
                            db.runs().latest_for_host(&h)?
                        } else {
                            db.runs().latest_for_revision(&h, &revision)?
                        };
                        let rollout = run.as_ref().and_then(|r| r.rollout.clone());
                        let revision = match (revision.is_empty(), run) {
                            (true, Some(r)) => r.revision,
                            _ => revision,
                        };
                        for e in &mut events {
                            e.rollout.clone_from(&rollout);
                            e.revision.clone_from(&revision);
                        }
                        db.health().record(&h, whole, &events)?;
                        let summary = match db.health().failing(&h)? {
                            true => HealthSummary::Failing,
                            false => HealthSummary::Healthy,
                        };
                        db.hosts().set_health(&h, summary, now)
                    })
                    .await
                    .map(|()| true)
            }
            agent_message::Msg::Drift(d) => {
                let (drifted, plan) = self.drift_of(d).await;
                let repaired = d.repaired_units.clone();
                let workload = Some(d.workload.clone()).filter(|w| !w.is_empty());
                // A host's agent repairs what may be repaired unasked; for
                // the rest the controller does.
                if !target.is_empty()
                    && let Ok(plan) = serde_json::from_slice::<buckle_core::plan::Plan>(&plan)
                {
                    let units = plan.drifted_units().into_iter();
                    self.controller.drifted(
                        &target,
                        workload.clone(),
                        units
                            .map(|(unit, deletes)| (unit.to_owned(), deletes))
                            .collect(),
                    );
                }
                if !repaired.is_empty() {
                    let on = match target.is_empty() {
                        true => host,
                        false => &*target,
                    };
                    let units = repaired.join(", ");
                    let message =
                        format!("{units} on {on} differed from the configuration and was put back");
                    self.audit("controller", "unit.repaired", on, message).await;
                }
                self.store
                    .transaction(move |db| {
                        db.drift().record_for(
                            &h,
                            workload.as_deref(),
                            drifted,
                            &plan,
                            &repaired,
                            now,
                        )
                    })
                    .await
                    .map(|()| true)
            }
            agent_message::Msg::Rollback(lr) => {
                let to = lr.to_revision.clone();
                let kind = if lr.modules.is_empty() {
                    "local_rollback"
                } else {
                    "module_rollback"
                };
                let pending = durable_id.map(|id| {
                    (
                        crate::rollout::pending_report_key(host, id, &about),
                        crate::rollout::encode_pending_report(host, id, &msg),
                    )
                });
                let about = about.clone();
                let first = self
                    .store
                    .transaction(move |db| {
                        if let Some(id) = durable_id
                            && !db.reports().first_arrival(&h, id, &about, kind, now)?
                        {
                            return Ok(false);
                        }
                        if let Some((key, value)) = &pending {
                            db.kv().set(key, value)?;
                        }
                        // A module rollback leaves the host on the revision
                        // it was applying (that module back on stable).
                        if !to.is_empty() && kind == "local_rollback" {
                            db.hosts().set_applied_revision(&h, &to)?;
                        }
                        Ok(true)
                    })
                    .await;
                if matches!(first, Ok(true)) {
                    self.audit(
                        host,
                        &format!("host.{kind}"),
                        host,
                        rollback_message(host, lr),
                    )
                    .await;
                }
                first
            }
            agent_message::Msg::Upgrade(u) => {
                let outcome =
                    buckle_proto::v1::UpgradeOutcome::try_from(u.outcome).unwrap_or_default();
                if let Some(settled) = self.upgrades.reported(host, &u.version, outcome, &u.error) {
                    self.settled(host, settled).await;
                }
                Ok(true)
            }
            agent_message::Msg::RebootFailed(f) => {
                self.audit(
                    host,
                    "host.reboot_failed",
                    host,
                    format!(
                        "{host}: the reboot its run asked for did not happen: {}",
                        f.error
                    ),
                )
                .await;
                Ok(true)
            }
            agent_message::Msg::TargetStatus(s) => {
                let s = s.clone();
                self.store
                    .call(move |db| {
                        let said = Some(s.error.as_str()).filter(|e| !e.is_empty());
                        let waiting = said.filter(|_| s.waiting);
                        let machines = s.machines.map(|m| {
                            let named = m.machines.into_iter().filter(|m| !m.name.is_empty());
                            let machine = |m: buckle_proto::v3::TargetMachine| Machine {
                                name: m.name,
                                available: m.available,
                                ..Default::default()
                            };
                            named.map(machine).collect::<Vec<_>>()
                        });
                        let answer = match s.needs_someone {
                            true => Answer::Stuck,
                            false => s.reachable.into(),
                        };
                        let hosts = db.hosts();
                        hosts.set_reachable(&h, answer, said, waiting, machines.as_deref())
                    })
                    .await
                    .map(|()| true)
            }
            agent_message::Msg::Hello(_) | agent_message::Msg::NodeOperation(_) => Ok(true),
        };
        match &stored {
            Err(e) => {
                tracing::warn!(buckle.host = %host, error = %e, "an agent report could not be stored");
            }
            Ok(first) => {
                if let Some(id) = durable_id {
                    self.durable(host, id, *first, msg.clone()).await;
                    if *first {
                        self.publish_host(host).await;
                    }
                    return;
                }
            }
        }
        // Every drift report moves when drift was last checked (and may
        // clear what an earlier one found).
        let notify_ui = matches!(
            msg,
            agent_message::Msg::Drift(_)
                | agent_message::Msg::Health(_)
                | agent_message::Msg::Result(_)
                | agent_message::Msg::Action(_)
                | agent_message::Msg::Rollback(_)
                | agent_message::Msg::Upgrade(_)
                | agent_message::Msg::RebootFailed(_)
                | agent_message::Msg::TargetStatus(_)
        );
        // Readings someone asked for at the host's command line are the
        // host's health, never a rollout's bake or gate.
        let local_health = matches!(&msg, agent_message::Msg::Health(h) if h.local.is_some());
        if matches!(
            msg,
            agent_message::Msg::Plan(_)
                | agent_message::Msg::Result(_)
                | agent_message::Msg::Health(_)
                | agent_message::Msg::Rollback(_)
                | agent_message::Msg::RebootFailed(_)
                // Units may be waiting for the cluster.
                | agent_message::Msg::TargetStatus(_)
        ) && !local_health
        {
            self.controller.agent_message(host, msg);
        }
        if notify_ui {
            if subject != host {
                self.publish_host(subject).await;
            }
            self.publish_host(host).await;
        }
    }
}

/// An apply event as the store keeps it.
struct StepEvent {
    /// `buckle_core::engine::ApplyEvent` as JSON.
    event: String,
    parsed: Option<buckle_core::engine::ApplyEvent>,
    /// What a later event of the same step replaces.
    key: String,
    module: Option<String>,
    step_id: Option<String>,
    state: Option<String>,
}

impl StepEvent {
    fn of(e: &buckle_proto::v1::ApplyEvent) -> Self {
        let event = String::from_utf8_lossy(&e.event_json).into_owned();
        let parsed: Option<buckle_core::engine::ApplyEvent> = serde_json::from_str(&event).ok();
        let key = match &parsed {
            Some(ev) => crate::views::event_key(ev),
            None => format!("raw:{}/{}", e.module, e.step_id),
        };
        // From the wire fields, else the event itself (older agents).
        let step = parsed.as_ref().and_then(|ev| ev.step());
        let module = (!e.module.is_empty())
            .then(|| e.module.clone())
            .or_else(|| step.map(|(m, _)| m.to_owned()));
        let step_id = (!e.step_id.is_empty())
            .then(|| e.step_id.clone())
            .or_else(|| {
                step.map(|(_, id)| id.to_owned())
                    .filter(|id| !id.is_empty())
            });
        let state = (!e.step_state.is_empty())
            .then(|| e.step_state.clone())
            .or_else(|| {
                parsed
                    .as_ref()
                    .and_then(|ev| ev.step_state())
                    .and_then(|st| serde_json::to_value(st).ok())
                    .and_then(|v| v.as_str().map(str::to_owned))
            });
        Self {
            event,
            parsed,
            key,
            module,
            step_id,
            state,
        }
    }
}

/// Who ran a local run, as its record names them.
fn local_user(origin: &buckle_proto::v1::LocalOrigin) -> String {
    if origin.user.is_empty() {
        format!("uid {}", origin.uid)
    } else {
        origin.user.clone()
    }
}

/// The host's open run for the plan `digest`, started now when there is none
/// (a run of another plan still open is abandoned: its result never came).
fn open_run(
    db: &crate::store::Db<'_>,
    host: &str,
    revision: &str,
    digest: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> buckle_core::Result<RunRecord> {
    if let Some(mut open) = db.runs().open_for_host(host)? {
        if open.plan_digest == digest {
            // A run of a rollout always names it; look again in case the
            // rollout's row was not there at the first event.
            if open.rollout.is_none()
                && let Some(rollout) = db.rollouts().applying_with_plan(host, digest)?
            {
                db.runs().set_rollout(&open.id, &rollout)?;
                open.rollout = Some(rollout);
            }
            return Ok(open);
        }
        db.runs().abandon(&open.id, now)?;
    }
    let mut run = RunRecord {
        id: RunRecord::new_id(),
        host: host.to_owned(),
        rollout: db.rollouts().applying_with_plan(host, digest)?,
        revision: revision.to_owned(),
        plan_digest: digest.to_owned(),
        started_at: now,
        finished_at: now,
        outcome: crate::store::RUNNING.to_owned(),
        changes: 0,
        removals: 0,
        error: None,
        trace_id: None,
        outcome_json: None,
        action: None,
        local: None,
    };
    run.id = db.runs().add(&run)?;
    Ok(run)
}

/// Completes the run `result` reports on (the open one, or one abandoned
/// before its result arrived), or records it when there is none. Returns
/// the stored run.
fn finish_run(db: &crate::store::Db<'_>, mut result: RunRecord) -> buckle_core::Result<RunRecord> {
    // A run of another plan still open will get no result of its own.
    if let Some(open) = db.runs().open_for_host(&result.host)?
        && open.plan_digest != result.plan_digest
    {
        db.runs().abandon(&open.id, result.finished_at)?;
    }
    match db.runs().unresolved(&result.host, &result.plan_digest)? {
        Some(open) => {
            result.id = open.id;
            result.started_at = open.started_at;
            result.rollout = match open.rollout {
                Some(rollout) => Some(rollout),
                None => db
                    .rollouts()
                    .applying_with_plan(&result.host, &result.plan_digest)?,
            };
            if let Some(rollout) = &result.rollout {
                db.runs().set_rollout(&result.id, rollout)?;
            }
            db.runs().finish(&result)?;
        }
        None => {
            result.rollout = db
                .rollouts()
                .applying_with_plan(&result.host, &result.plan_digest)?;
            result.id = db.runs().add(&result)?;
        }
    }
    Ok(result)
}

/// The audit message for a local or module rollback, with the rollback's own
/// result when it failed (the host then needs attention).
fn rollback_message(host: &str, lr: &buckle_proto::v1::LocalRollback) -> String {
    let what = if lr.modules.is_empty() {
        format!(
            "{host} rolled itself back from {} to {}",
            lr.from_revision, lr.to_revision
        )
    } else {
        format!(
            "{host} rolled unit(s) {} back to {}",
            lr.modules.join(", "),
            lr.to_revision
        )
    };
    if lr.succeeded {
        format!("{what}: {}", lr.reason)
    } else {
        format!(
            "{what}: {}; the rollback itself failed ({}); the host needs attention",
            lr.reason,
            if lr.rollback_error.is_empty() {
                "no detail"
            } else {
                lr.rollback_error.as_str()
            }
        )
    }
}

fn status_str(s: HostStatus) -> &'static str {
    match s {
        HostStatus::Pending => "pending",
        HostStatus::Active => "active",
        HostStatus::Paused => "paused",
    }
}

async fn file_chunks(path: std::path::PathBuf, digest: String) -> Result<ChunkStream, Status> {
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|_| Status::not_found("the content is not available on this server"))?;
    Ok(chunks(&bytes, digest))
}

/// `bytes` as a stream of chunks, of which there is always one.
pub(crate) fn chunks(bytes: &[u8], digest: String) -> ChunkStream {
    let total = bytes.len() as u64;
    let mut chunks: Vec<Chunk> = bytes
        .chunks(CHUNK)
        .map(|c| Chunk {
            data: c.to_vec(),
            total: 0,
            digest: String::new(),
        })
        .collect();
    if chunks.is_empty() {
        chunks.push(Chunk::default());
    }
    chunks[0].total = total;
    if let Some(last) = chunks.last_mut() {
        last.digest = digest;
    }
    Box::pin(futures::stream::iter(chunks.into_iter().map(Ok)))
}

/// Which protocol an agent speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Protocol {
    /// That of Buckle 2.
    V1,
    /// The plugin protocol.
    V3,
}

/// Whether the server wants to hear `message` from an agent that gets no work:
/// that it is there, and how what it did before ended.
fn still_counts(message: &agent_message::Msg) -> bool {
    use agent_message::Msg;
    matches!(
        message,
        Msg::Heartbeat(_) | Msg::Upgrade(_) | Msg::Result(_) | Msg::Rollback(_) | Msg::Action(_)
    )
}

/// Serves agents of Buckle 2, which can only be upgraded.
struct Agents2(FleetService);

#[tonic::async_trait]
impl Fleet for Agents2 {
    type SessionStream = ServerStream;

    async fn session(
        &self,
        request: Request<Streaming<AgentMessage>>,
    ) -> Result<Response<Self::SessionStream>, Status> {
        let request = request.map(|messages| Box::pin(messages) as AgentStream);
        self.0.open_session(request, Protocol::V1).await
    }
}

impl FleetService {
    /// Opens a session, which starts with Hello. An agent of `Protocol::V1`
    /// is only there to be upgraded.
    async fn open_session(
        &self,
        request: Request<AgentStream>,
        protocol: Protocol,
    ) -> Result<Response<ServerStream>, Status> {
        let conn = Peer::of(&request);
        let peer = conn.addr;
        let metadata_token = request
            .metadata()
            .get(buckle_proto::TOKEN_METADATA_KEY)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let mut inbound = request.into_inner();
        let first = match tokio::time::timeout(self.guard.hello_timeout, inbound.next()).await {
            Ok(m) => m.transpose()?,
            Err(_) => {
                tracing::debug!(peer = ?peer, "a session sent no Hello in time");
                return Ok(Response::new(rejected(
                    "The session must start with Hello.",
                    true,
                )));
            }
        };
        let hello = match first {
            Some(AgentMessage {
                msg: Some(agent_message::Msg::Hello(h)),
            }) => h,
            _ => {
                return Ok(Response::new(rejected(
                    "The session must start with Hello.",
                    false,
                )));
            }
        };
        // Before anything is written: a refused old agent must be able to
        // enrol once it has been upgraded.
        if let Some(min) = &self.agents.minimum_agent_version
            && is_agent(&hello)
            && !auth::version_at_least(&hello.agent_version, min)
        {
            return Ok(Response::new(rejected(
                format!(
                    "Agent version {} is older than this server's minimum {min}; upgrade the agent.",
                    hello.agent_version
                ),
                false,
            )));
        }
        let proxy = conn.proxy.as_ref().map(ProxyHop::to_string);
        let admitted = match hello.workload_token.is_empty() {
            true => {
                let known = self.authenticate(&conn, &hello, metadata_token).await;
                known.map(Admitted::Enrolled)
            }
            false => self.authenticate_workload(&hello).await,
        };
        let authed = match admitted {
            Ok(Admitted::Enrolled(a)) => a,
            Ok(Admitted::Idle(verified)) if protocol == Protocol::V1 => {
                let reason = format!(
                    "No target's `served_by` selects '{}' of the issuer {}.",
                    verified.subject, verified.issuer
                );
                return Ok(Response::new(rejected(reason, false)));
            }
            Ok(Admitted::Idle(verified)) => {
                let session = self.idle_session(hello, verified, inbound);
                return Ok(Response::new(session.await));
            }
            Err((reason, retry)) => {
                if !retry {
                    self.refused(peer, &hello.host_id, &reason).await;
                }
                tracing::warn!(peer = ?peer, proxy = ?proxy, host = %hello.host_id, reason = %reason, "agent rejected");
                return Ok(Response::new(rejected(reason, retry)));
            }
        };
        let brought = offered(&hello).unwrap_or_default();
        let kept = self.keep_schemas(&authed.host, &hello.drivers, brought);
        if let Err(reason) = kept.await {
            tracing::warn!(peer = ?peer, host = %authed.host, %reason, "plugin rejected");
            return Ok(Response::new(rejected(reason, false)));
        }
        let host = authed.host.clone();
        let now = self.now();
        let (abandoned, known) = {
            let (h, hello2) = (host.clone(), hello.clone());
            let labels: BTreeMap<String, String> = hello.labels.clone().into_iter().collect();
            let tags = authed.tags.clone();
            let drivers = offered(&hello);
            self.store
                .call(move |db| {
                    db.hosts().set_drivers(&h, drivers.as_deref())?;
                    db.hosts().set_verified_tags(&h, tags.as_deref())?;
                    let known = db.hosts().target(&h)?.and_then(|r| r.applied_revision);
                    db.hosts().record_hello(
                        &h,
                        &hello2.agent_version,
                        &hello2.platform,
                        &hello2.arch,
                        &labels,
                        Some(hello2.applied_revision.as_str()),
                        Some(hello2.last_plan_digest.as_str()),
                        now,
                    )?;
                    if protocol == Protocol::V1 {
                        db.hosts().set_connection(&h, LinkState::Outdated, now)?;
                    }
                    // A run the new session does not say is still running
                    // (or reporting) will get no more events or result; nor
                    // will an action (the agent re-sends a finished one's
                    // result, which completes it again).
                    let mut closed = db.runs().abandon_actions(&h, now)?;
                    closed.extend(db.runs().abandon_unless_unreported(
                        &h,
                        &hello2.unreported_apply_revisions,
                        now,
                    )?);
                    closed.extend(db.runs().abandon_local_unless_unreported(
                        &h,
                        &hello2.unreported_local_runs,
                        now,
                    )?);
                    Ok((closed, known))
                })
                .await
                .map_err(internal)?
        };
        for run in abandoned {
            tracing::info!(buckle.host = %host, run = %run.id, "the agent reconnected without the run's apply; the run is closed as abandoned");
            self.events.publish(LiveEvent::RunProgress {
                progress: crate::views::finished_progress(&run, None),
            });
        }
        self.audit_label_claims(&host).await;
        let outdated = protocol == Protocol::V1;
        let (session_id, rx) = match outdated {
            true => self.sessions.attach_outdated(&host),
            false => self.sessions.attach(&host),
        };
        let sessions = &self.guard.sessions;
        if sessions.contested(&host, std::time::Instant::now()) {
            let message = format!(
                "Two plugins seem to run as {host}: each ends the other's session. Stop one, or give it a name of its own."
            );
            tracing::warn!(buckle.host = %host, peer = ?peer, "{message}");
            self.audit_entry(NewAudit {
                at: now,
                actor: host.clone(),
                action: "plugin.contested".into(),
                outcome: "failed".into(),
                subject: Some(host.clone()),
                message,
                detail: peer.map(|peer| serde_json::json!({ "peer": peer.to_string() })),
                trace_id: None,
            })
            .await;
        }
        let ending = self.guard.sessions.register(&host, session_id);
        let welcome = self.welcome(&host, &authed, session_id, protocol).await;
        // Queued behind the Welcome: a re-sent Upgrade reaches the new session.
        if let Some(settled) = self.upgrades.connected(&host, &hello.agent_version) {
            self.settled(&host, settled).await;
        }
        tracing::info!(buckle.host = %host, session = session_id, status = %welcome.status, version = %hello.agent_version, proxy = ?proxy, "agent connected");
        if outdated {
            tracing::warn!(buckle.host = %host, version = %hello.agent_version, "this agent predates Buckle 3: it gets no work until it is upgraded");
        } else {
            self.controller.connected(Connected {
                host: host.clone(),
                applied_revision: (!hello.applied_revision.is_empty())
                    .then(|| hello.applied_revision.clone()),
                known_revision: known,
                last_plan_digest: (!hello.last_plan_digest.is_empty())
                    .then(|| hello.last_plan_digest.clone()),
                unreported_apply_revisions: hello.unreported_apply_revisions.clone(),
                unreported_runs: Some(hello.unreported_local_runs.iter().cloned().collect()),
                new_session: true,
                boot_id: (!hello.boot_id.is_empty()).then(|| hello.boot_id.clone()),
                dns_name: self.tailnet_name_at(&conn, &host).await,
            });
        }
        self.publish_host(&host).await;

        let svc = self.clone();
        let reader_host = host.clone();
        let reader_ending = ending.clone();
        let mut until = authed.until;
        tokio::spawn(async move {
            loop {
                let next = tokio::select! {
                    _ = expiry(until, svc.now()) => {
                        tracing::info!(buckle.host = %reader_host, session = session_id, "the session ends with the token that it was opened with");
                        reader_ending.end(EXPIRED);
                        break;
                    }
                    _ = reader_ending.ended() => {
                        tracing::info!(buckle.host = %reader_host, session = session_id, "session closed by the server");
                        break;
                    }
                    m = inbound.next() => m,
                };
                match next {
                    Some(Ok(AgentMessage {
                        msg: Some(agent_message::Msg::Hello(hello)),
                    })) => match svc.presented_again(&reader_host, &hello).await {
                        Ok(fresh) => until = fresh.or(until),
                        Err(reason) => {
                            tracing::warn!(buckle.host = %reader_host, session = session_id, %reason, "a fresh token was refused; the one before still counts");
                        }
                    },
                    Some(Ok(AgentMessage { msg: Some(m) })) => {
                        if !outdated || still_counts(&m) {
                            svc.route(&reader_host, m).await;
                        }
                    }
                    Some(Ok(_)) => {}
                    None => break,
                    Some(Err(e)) => {
                        tracing::debug!(buckle.host = %reader_host, error = %e, "session stream ended with an error");
                        break;
                    }
                }
            }
            svc.guard.sessions.release(&reader_host, session_id);
            if svc.sessions.detach(&reader_host, session_id) {
                let now = svc.now();
                let h = reader_host.clone();
                let _ = svc
                    .store
                    .call(move |db| db.hosts().set_connection(&h, LinkState::Offline, now))
                    .await;
                if !outdated {
                    svc.controller.disconnected(&reader_host);
                }
                svc.publish_host(&reader_host).await;
                tracing::info!(buckle.host = %reader_host, session = session_id, "agent disconnected");
            }
        });

        let first = ServerMessage {
            msg: Some(server_message::Msg::Welcome(welcome)),
        };
        let stream = futures::stream::once(async move { Ok(first) })
            .chain(UnboundedReceiverStream::new(rx).map(Ok))
            .take_until(ending.ended());
        let why = futures::stream::iter([()])
            .filter_map(move |()| futures::future::ready(ending.status().map(Err)));
        Ok(Response::new(Box::pin(stream.chain(why))))
    }
}

#[tonic::async_trait]
impl Backend for FleetService {
    fn patience(&self) -> std::time::Duration {
        self.guard.hello_timeout
    }

    async fn session(
        &self,
        request: Request<AgentStream>,
    ) -> Result<Response<ServerStream>, Status> {
        self.open_session(request, Protocol::V3).await
    }

    async fn revision(
        &self,
        request: Request<FetchRevisionRequest>,
    ) -> Result<Response<ChunkStream>, Status> {
        let host = self.caller(&request).await?;
        let id = self.or_stable(request.into_inner().revision).await?;
        self.entitled_to(&host, &id).await?;
        let id2 = id.clone();
        let record = self
            .store
            .call(move |db| db.revisions().get(&id2))
            .await
            .map_err(internal)?
            .ok_or_else(|| Status::not_found("no such revision"))?;
        let Some(digest) = record.tarball_digest else {
            return Err(Status::failed_precondition(
                "the revision was rejected and has no content",
            ));
        };
        Ok(Response::new(
            file_chunks(self.revisions.tarball(&id), digest).await?,
        ))
    }

    async fn secrets(
        &self,
        request: Request<FetchSecretsRequest>,
    ) -> Result<Response<SecretBundle>, Status> {
        let host = self.caller(&request).await?;
        let mut req = request.into_inner();
        req.revision = self.or_stable(req.revision).await?;
        if !req.unit.is_empty() {
            return self.unit_secrets(host, req).await;
        }
        self.entitled_to(&host, &req.revision).await?;
        let (h, r) = (host.clone(), req.revision.clone());
        let (record, facts, revision_record) = self
            .store
            .call(move |db| {
                let rec = db.hosts().get(&h)?;
                let facts = db.hosts().facts_or_null(&h)?;
                Ok((rec, facts, db.revisions().get(&r)?))
            })
            .await
            .map_err(internal)?;
        let record = record.ok_or_else(|| Status::unauthenticated("unknown host"))?;
        if record.status != HostStatus::Active {
            return Err(Status::permission_denied("the host is not active"));
        }
        if revision_record.map(|r| r.status) != Some(RevisionStatus::Valid) {
            return Err(Status::failed_precondition("the revision is not valid"));
        }
        let revision = self
            .revisions
            .load(&req.revision)
            .await
            .map_err(|_| Status::not_found("no such revision"))?;
        let ctx = crate::fleet::record_context(&record, &facts, &revision.fleet);
        let trusted = crate::fleet::trust_context(&record, &revision.fleet);
        let bundle = self
            .secrets
            .fetch(&revision, &ctx, &trusted, &req.names)
            .await;
        tracing::info!(buckle.host = %host, requested = req.names.len(), granted = bundle.secrets.len(), "secrets fetched");
        Ok(Response::new(bundle))
    }

    async fn explained(
        &self,
        request: Request<buckle_proto::v3::FromPlugin>,
    ) -> buckle_proto::v3::FromPlugin {
        self.in_full(request).await
    }

    async fn answered(
        &self,
        request: Request<buckle_proto::v3::ToPlugin>,
    ) -> Option<buckle_proto::v3::FromPlugin> {
        self.kept(request).await
    }

    async fn rendered(
        &self,
        request: Request<buckle_proto::v3::Ref>,
    ) -> Result<buckle_proto::v3::RenderedUnit, Status> {
        self.render(request).await
    }

    async fn state(
        &self,
        request: Request<buckle_proto::v3::Ref>,
    ) -> Result<Response<super::stacks::StateStream>, Status> {
        self.read_state(request).await
    }

    async fn write(
        &self,
        request: Request<Streaming<buckle_proto::v3::Part>>,
    ) -> Result<Response<buckle_proto::v3::Kept>, Status> {
        self.keep(request).await
    }

    async fn hold(
        &self,
        request: Request<buckle_proto::v3::Ask>,
        release: bool,
    ) -> Result<Response<buckle_proto::v3::Held>, Status> {
        self.hold_unit(request, release).await
    }

    async fn node(
        &self,
        request: Request<buckle_proto::v1::NodeOperationRequest>,
    ) -> Result<Response<buckle_proto::v1::NodeOperationResult>, Status> {
        use buckle_core::model::PoolChoice;
        use buckle_proto::v1::NodeOp;
        let host = self.caller(&request).await?;
        let dns_name = self.tailnet_name(&request, &host).await;
        let req = request.into_inner();
        let op = req.op();
        let name = match op {
            NodeOp::Unspecified => return Err(Status::invalid_argument("name the operation")),
            NodeOp::Status => "status",
            NodeOp::Undrain => "undrain",
            NodeOp::Drain => "drain",
            NodeOp::Join => "join",
        };
        let revision = self.or_stable(req.revision.clone()).await?;
        self.entitled_to(&host, &revision).await?;
        let (h, t) = (host.clone(), req.cluster.clone());
        let (record, facts, stored) = self
            .store
            .call(move |db| {
                Ok((
                    db.hosts().get(&h)?,
                    db.hosts().facts_or_null(&h)?,
                    db.hosts().target(&t)?,
                ))
            })
            .await
            .map_err(internal)?;
        let record = record.ok_or_else(|| Status::unauthenticated("unknown host"))?;
        let loaded = self
            .revisions
            .load(&revision)
            .await
            .map_err(|_| Status::not_found("no such revision"))?;
        let ctx = crate::fleet::record_context(&record, &facts, &loaded.fleet);
        let trusted = crate::fleet::trust_context(&record, &loaded.fleet);
        // The scheduler names a node after the machine's hostname. The host
        // says which of its verified names that is; it cannot add one.
        let (node, aliases) = crate::node_ops::names(
            &host,
            dns_name.as_deref(),
            facts["net"]["hostname"].as_str(),
        );
        // Reading a node's state is not worth an audit line each drift
        // pass; everything that changes one (or is refused) is.
        let audit = |outcome: &str, message: String, pool: Option<&str>| NewAudit {
            at: self.now(),
            actor: host.clone(),
            action: format!("target.node.{name}"),
            outcome: outcome.into(),
            subject: Some(req.cluster.clone()),
            message,
            detail: Some(serde_json::json!({ "node": node, "pool": pool, "revision": revision })),
            trace_id: None,
        };
        let refuse = |reason: String| {
            audit(
                "denied",
                format!(
                    "{host} was refused a node {name} on {}: {reason}",
                    req.cluster
                ),
                None,
            )
        };
        let Some(trust) = crate::fleet::cluster_trust(&loaded.fleet, stored.as_ref(), &req.cluster)
        else {
            let reason = format!("revision {revision} declares no cluster {}", req.cluster);
            self.audit_entry(refuse(reason.clone())).await;
            return Err(Status::not_found(reason));
        };
        if let Err(reason) = trust.node(&ctx) {
            self.audit_entry(refuse(reason.clone())).await;
            return Err(Status::permission_denied(reason));
        }
        // The pool is the server's choice, from what it verified itself.
        let declared = loaded.fleet.fleet.clusters.get(&req.cluster);
        let pool = match (op, declared.map(|d| d.pool(&trusted))) {
            (NodeOp::Join, Some(PoolChoice::Named(pool))) => pool.to_owned(),
            (NodeOp::Join, Some(PoolChoice::Refused)) => {
                let reason = format!("{host} matches none of {}'s pools", req.cluster);
                self.audit_entry(refuse(reason.clone())).await;
                return Err(Status::permission_denied(reason));
            }
            _ => String::new(),
        };
        let op_id = uuid::Uuid::new_v4().to_string();
        let answer = self.node_ops.open(&op_id);
        let sent = self
            .controller
            .command(
                &host,
                crate::rollout::Command::NodeOperation {
                    target: req.cluster.clone(),
                    op_id: op_id.clone(),
                    op,
                    node: node.clone(),
                    aliases: aliases.clone(),
                    pool: pool.clone(),
                    revision: revision.clone(),
                    deadline: req.deadline.and_then(|d| d.try_into().ok()),
                },
            )
            .await;
        let outcome = match sent {
            Err(e) => {
                use crate::rollout::CommandErrorKind as Kind;
                let reason = e.error.description().to_string();
                Err(match e.kind {
                    Kind::NotFound => Status::not_found(reason),
                    Kind::Conflict => Status::unavailable(reason),
                    Kind::Invalid => Status::failed_precondition(reason),
                    Kind::Internal => Status::internal(reason),
                })
            }
            Ok(steward) => {
                self.node_ops.sent_to(&op_id, &steward);
                match tokio::time::timeout(NODE_OPERATION_TIMEOUT, answer).await {
                    Ok(Ok(Ok(result))) => Ok(result),
                    Ok(Ok(Err(error))) => Err(Status::aborted(format!(
                        "{steward}, the steward of {}, could not {name} {host}: {error}",
                        req.cluster
                    ))),
                    Ok(Err(_)) | Err(_) => Err(Status::deadline_exceeded(format!(
                        "{steward}, the steward of {}, did not answer in time",
                        req.cluster
                    ))),
                }
            }
        };
        self.node_ops.close(&op_id);
        match &outcome {
            Ok(result) if op != NodeOp::Status => {
                tracing::info!(buckle.host = %host, buckle.target = %req.cluster, op = name, changed = result.changed, "node operation");
                let pool = (op == NodeOp::Join).then_some(pool.as_str());
                self.audit_entry(audit(
                    "ok",
                    format!(
                        "{host} asked for a node {name} on {}: {}",
                        req.cluster, result.summary
                    ),
                    pool,
                ))
                .await;
            }
            Err(status) if op != NodeOp::Status => {
                let mut entry = refuse(status.message().to_owned());
                entry.outcome = "failed".into();
                self.audit_entry(entry).await;
            }
            _ => {}
        }
        outcome.map(Response::new)
    }

    async fn identity(
        &self,
        request: Request<IssueIdentityRequest>,
    ) -> Result<Response<IssuedIdentity>, Status> {
        use crate::identity::{Grant, Purpose};
        use buckle_proto::v1::IdentityPurpose;
        let host = self.caller(&request).await?;
        let req = request.into_inner();
        if !req.audience.is_empty() {
            return self.issue_audience_identity(host, req).await;
        }
        let purpose = match req.purpose() {
            IdentityPurpose::Read => Purpose::Read,
            IdentityPurpose::Deploy => Purpose::Deploy,
            IdentityPurpose::Drain => Purpose::Drain,
            IdentityPurpose::Acl => Purpose::Acl,
            IdentityPurpose::Node => Purpose::Node,
            IdentityPurpose::Plan | IdentityPurpose::Apply => {
                return self.stack_token(host, req).await;
            }
            IdentityPurpose::Unspecified => {
                return Err(Status::invalid_argument("name the identity's purpose"));
            }
        };
        let revision = self.or_stable(req.revision.clone()).await?;
        self.entitled_to(&host, &revision).await?;
        let (h, rollout, t) = (host.clone(), req.rollout_id.clone(), req.target.clone());
        let (record, facts, rollout_known, stored, clusters) = self
            .store
            .call(move |db| {
                Ok((
                    db.hosts().get(&h)?,
                    db.hosts().facts_or_null(&h)?,
                    rollout.is_empty() || db.rollouts().get(&rollout)?.is_some(),
                    db.hosts().target(&t)?,
                    crate::workload::specs(&db.hosts().clusters()?),
                ))
            })
            .await
            .map_err(internal)?;
        let record = record.ok_or_else(|| Status::unauthenticated("unknown host"))?;
        if !rollout_known {
            return Err(Status::invalid_argument("no such rollout"));
        }
        let loaded = self
            .revisions
            .load(&revision)
            .await
            .map_err(|_| Status::not_found("no such revision"))?;
        let ctx = crate::fleet::record_context(&record, &facts, &loaded.fleet);
        let trusted = crate::fleet::trust_context(&record, &loaded.fleet);
        let denied = |reason: String| NewAudit {
            at: self.now(),
            actor: host.clone(),
            action: "identity.denied".into(),
            outcome: "denied".into(),
            subject: Some(req.target.clone()),
            message: format!(
                "{host} was refused a {purpose} identity for {}: {reason}",
                req.target
            ),
            detail: Some(serde_json::json!({ "purpose": purpose, "revision": revision })),
            trace_id: None,
        };
        let Some(trust) = crate::fleet::cluster_trust(&loaded.fleet, stored.as_ref(), &req.target)
        else {
            let reason = format!("revision {revision} declares no cluster {}", req.target);
            self.audit_entry(denied(reason.clone())).await;
            return Err(Status::not_found(reason));
        };
        // One that is known by a token has to be named for the target.
        let named = |fleet: &buckle_core::model::FleetConfig| {
            let specs = |id: &str| clusters.get(id).cloned();
            record.has_machine() || crate::workload::serves(&record, &req.target, fleet, specs)
        };
        let mut granted = match named(&loaded.fleet) {
            false => Err(format!("its `served_by` does not name {host}")),
            true => trust.authorise(&ctx, &trusted, purpose),
        };
        // An older commit that the cluster is still on grants nothing by itself.
        let in_force = crate::views::revisions_in_force(&self.store, &self.revisions).await;
        let grants = |r: &std::sync::Arc<Revision>| {
            let now = crate::fleet::cluster_trust(&r.fleet, stored.as_ref(), &req.target);
            let ctx = crate::fleet::record_context(&record, &facts, &r.fleet);
            let trusted = crate::fleet::trust_context(&record, &r.fleet);
            named(&r.fleet)
                && now.is_some_and(|now| {
                    now.cluster == trust.cluster && now.authorise(&ctx, &trusted, purpose).is_ok()
                })
        };
        if granted.is_ok() && !in_force.iter().any(grants) {
            granted = Err(format!("only the older revision {revision} lets {host}"));
        }
        if let Err(reason) = granted {
            self.audit_entry(denied(reason.clone())).await;
            return Err(Status::permission_denied(reason));
        }
        let grant = Grant {
            host: host.clone(),
            target: trust.target.clone(),
            cluster: trust.cluster.clone(),
            purpose,
            rollout: (!req.rollout_id.is_empty()).then(|| req.rollout_id.clone()),
            attributes: attributes_of(&record, &trusted),
        };
        let issued = self.identity.issue(&grant, self.now()).map_err(internal)?;
        tracing::info!(
            buckle.host = %host,
            buckle.target = %grant.target,
            %purpose,
            jti = %issued.id,
            "identity issued"
        );
        self.audit_entry(NewAudit {
            at: issued.issued_at,
            actor: host.clone(),
            action: "identity.issued".into(),
            outcome: "ok".into(),
            subject: Some(grant.target.clone()),
            message: format!(
                "{host} was issued a {purpose} identity for {} until {}",
                grant.target,
                issued.expires_at.format("%H:%M:%S UTC")
            ),
            detail: Some(serde_json::json!({
                "jti": issued.id,
                "purpose": purpose,
                "revision": revision,
                "rollout": grant.rollout,
                "expires_at": issued.expires_at,
            })),
            trace_id: None,
        })
        .await;
        Ok(Response::new(IssuedIdentity {
            token: issued.token,
            expires_at: Some(prost_types::Timestamp {
                seconds: issued.expires_at.timestamp(),
                nanos: 0,
            }),
            issuer: self.identity.issuer().to_owned(),
            audience: grant.target,
            id: issued.id,
        }))
    }
}
