//! Hosts: enrolment, labels, status, connection state and latest facts.
//!
//! Cluster targets live in the same table with `kind = 'cluster'` and their
//! spec in `cluster`, so status, labels, notes, health and drift work alike
//! for both; Terraform stacks do too, with `kind = 'stack'` and what the
//! repository declares of them in `stack`. [`Hosts::get`] and [`Hosts::list`]
//! see hosts only, [`Hosts::targets`] hosts and clusters, [`Hosts::stacks`]
//! stacks, and [`Hosts::target`] every kind.

use super::cache::Caches;
use super::kv::keys;
use super::{db_error, from_json, parse_ts, parse_ts_opt, to_json, ts};
use buckle_api::{
    ClusterInfo, Connection as LinkState, HealthSummary, HostStatus, Machine, OfferedDriver,
    StackInfo, TargetKind,
};
use buckle_core::Result;
use buckle_core::model::{Driver, Traits};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::collections::BTreeMap;
use std::sync::Arc;

/// One row of `hosts`: a host, a cluster target or a stack.
#[derive(Debug, Clone, PartialEq)]
pub struct HostRecord {
    pub id: String,
    pub kind: TargetKind,
    /// The cluster half of a cluster target; `None` for a host.
    pub cluster: Option<ClusterInfo>,
    /// What the repository declares of a stack; `None` for anything else.
    pub stack: Option<StackInfo>,
    /// For a host, the labels its agent reports; for a cluster or a stack,
    /// the labels its declaration (or creation) seeded.
    pub agent_labels: BTreeMap<String, String>,
    pub labels: BTreeMap<String, String>,
    /// The ACL tags the server's own tailscaled reported for the host when
    /// it last authenticated it; `None` for a host the server did not
    /// authenticate over the tailnet (and until its first session since
    /// tags were recorded).
    pub verified_tags: Option<Vec<String>>,
    pub status: HostStatus,
    pub notes: String,
    pub token_hash: Option<String>,
    pub platform: Option<String>,
    pub arch: Option<String>,
    pub agent_version: Option<String>,
    pub applied_revision: Option<String>,
    /// The revision a rollout found a host to be on without applying
    /// anything there (see [`HostRecord::revision`]).
    pub settled_revision: Option<String>,
    pub last_plan_digest: Option<String>,
    pub connection: LinkState,
    pub auth_method: Option<String>,
    pub first_seen: DateTime<Utc>,
    pub last_seen: Option<DateTime<Utc>>,
    pub health: HealthSummary,
    pub health_at: Option<DateTime<Utc>>,
    pub drifted: bool,
    /// When the latest drift report arrived (for a cluster, of any of its
    /// placements); `None` before the first.
    pub drift_at: Option<DateTime<Utc>>,
    /// For a cluster or a stack: the host agent holding its lease (its
    /// steward, or the host that runs the stack).
    pub steward: Option<String>,
    /// For a cluster: whether its API answers the steward, as last reported;
    /// `None` until a steward reports.
    pub reachable: Option<bool>,
    /// Why the cluster is unreachable, when it is.
    pub reachable_error: Option<String>,
    /// Whose token the plugin presented, by the issuer's name in
    /// `fleet.issuers`, or `target:ID` for the cluster ID that was added
    /// through the API. `None` for one that is known by its host.
    pub issuer: Option<String>,
    /// Whom that token names. `None` until a plugin that Buckle 2 enrolled is
    /// back.
    pub subject: Option<String>,
    /// When the token that Buckle gave the plugin stops counting.
    pub token_until: Option<DateTime<Utc>>,
    /// What the plugin offers; `None` until one of Buckle 3 said so.
    pub drivers: Option<Vec<OfferedDriver>>,
    /// For a cluster: why it answers and cannot take work yet.
    pub waiting: Option<String>,
    /// Whether that lasts until somebody does something about it.
    pub needs_someone: bool,
    /// For a cluster: the machines that it runs on, by the names that it has
    /// for them. `None` until its steward could list them.
    pub machines: Option<Vec<Machine>>,
}

/// `auth_method` of a plugin that proves itself with a token from where it
/// runs.
pub const WORKLOAD_IDENTITY: &str = "workload_identity";

impl HostRecord {
    /// The revision the target is on: the one it last applied, or a later
    /// one that gives its units nothing else.
    pub fn revision(&self) -> Option<&str> {
        let settled = self.settled_revision.as_deref();
        settled.or(self.applied_revision.as_deref())
    }

    /// A plugin that nothing is stored of, as it says it is.
    pub fn unknown(
        id: &str,
        (issuer, subject): (&str, &str),
        drivers: Option<Vec<OfferedDriver>>,
        at: DateTime<Utc>,
    ) -> Self {
        Self {
            id: id.to_owned(),
            kind: TargetKind::Host,
            cluster: None,
            stack: None,
            agent_labels: BTreeMap::new(),
            labels: BTreeMap::new(),
            verified_tags: None,
            status: HostStatus::Active,
            notes: String::new(),
            token_hash: None,
            platform: None,
            arch: None,
            agent_version: None,
            applied_revision: None,
            settled_revision: None,
            last_plan_digest: None,
            connection: LinkState::Online,
            auth_method: Some(WORKLOAD_IDENTITY.to_owned()),
            first_seen: at,
            last_seen: Some(at),
            health: HealthSummary::Unknown,
            health_at: None,
            drifted: false,
            drift_at: None,
            steward: None,
            reachable: None,
            reachable_error: None,
            issuer: Some(issuer.to_owned()),
            subject: Some(subject.to_owned()),
            token_until: None,
            drivers,
            waiting: None,
            needs_someone: false,
            machines: None,
        }
    }

    /// Whether the plugin manages the machine that it runs on. One that
    /// proves itself with a token from a cluster, or that has no `host` driver,
    /// does not: it runs no units of its own, and only serves targets.
    pub fn has_machine(&self) -> bool {
        self.issuer.is_none() && self.offers(Driver::Host)
    }

    /// The issuer and subject of the token that the plugin proved itself
    /// with, as last verified.
    pub fn workload(&self) -> Option<(&str, &str)> {
        Some((self.issuer.as_deref()?, self.subject.as_deref()?))
    }

    /// Whether the plugin offers `driver`. One that did not say has those that
    /// come with Buckle.
    pub fn offers(&self, driver: Driver) -> bool {
        match &self.drivers {
            Some(all) => all.iter().any(|d| d.name == driver.as_str()),
            None => !matches!(driver, Driver::Outside(_)),
        }
    }

    /// What the server does differently for the plugin's `driver`.
    pub fn traits(&self, driver: Driver) -> Traits {
        if !matches!(driver, Driver::Outside(_)) {
            return driver.traits();
        }
        let mut offered = self.drivers.iter().flatten();
        let Some(said) = offered.find(|d| d.name == driver.as_str()) else {
            return Traits::default();
        };
        let has = |name: &str| said.traits.iter().any(|t| t == name);
        Traits {
            state: has("state"),
            lock: has("lock"),
            exact_approval: has("exact_approval"),
            ..Traits::default()
        }
    }

    /// Agent labels overlaid with server labels (server labels win).
    pub fn effective_labels(&self) -> BTreeMap<String, String> {
        let mut out = self.agent_labels.clone();
        for (k, v) in &self.labels {
            out.insert(k.clone(), v.clone());
        }
        out
    }
}

/// What is needed to create a host.
#[derive(Debug, Clone)]
pub struct NewHost {
    pub id: String,
    pub status: HostStatus,
    pub token_hash: Option<String>,
    pub auth_method: String,
    pub at: DateTime<Utc>,
}

/// What is needed to create a cluster target.
#[derive(Debug, Clone)]
pub struct NewCluster {
    pub id: String,
    pub cluster: ClusterInfo,
    /// Seed labels: the declaration's, or the creating request's.
    pub agent_labels: BTreeMap<String, String>,
    pub labels: BTreeMap<String, String>,
    pub notes: String,
    pub status: HostStatus,
    pub at: DateTime<Utc>,
}

/// Repository over `hosts` and `host_facts`.
pub struct Hosts<'c> {
    conn: &'c Connection,
    caches: &'c Caches,
}

const COLUMNS: &str = "host_id, agent_labels, labels, status, notes, token_hash, platform, arch, agent_version, applied_revision, last_plan_digest, connection, auth_method, first_seen, last_seen, health, health_at, drifted, kind, cluster, steward, reachable, reachable_error, drift_at, verified_tags, stack, settled_revision, issuer, subject, token_until, drivers, waiting, machines";

pub(crate) fn status_str(s: HostStatus) -> &'static str {
    match s {
        HostStatus::Pending => "pending",
        HostStatus::Active => "active",
        HostStatus::Paused => "paused",
    }
}

fn parse_status(s: &str) -> HostStatus {
    match s {
        "active" => HostStatus::Active,
        "paused" => HostStatus::Paused,
        _ => HostStatus::Pending,
    }
}

pub(crate) fn health_str(h: HealthSummary) -> &'static str {
    match h {
        HealthSummary::Healthy => "healthy",
        HealthSummary::Failing => "failing",
        HealthSummary::Held => "held",
        HealthSummary::Unknown => "unknown",
    }
}

fn parse_health(s: &str) -> HealthSummary {
    match s {
        "healthy" => HealthSummary::Healthy,
        "failing" => HealthSummary::Failing,
        "held" => HealthSummary::Held,
        _ => HealthSummary::Unknown,
    }
}

fn row(r: &Row<'_>) -> rusqlite::Result<RawHost> {
    Ok(RawHost {
        id: r.get(0)?,
        agent_labels: r.get(1)?,
        labels: r.get(2)?,
        status: r.get(3)?,
        notes: r.get(4)?,
        token_hash: r.get(5)?,
        platform: r.get(6)?,
        arch: r.get(7)?,
        agent_version: r.get(8)?,
        applied_revision: r.get(9)?,
        last_plan_digest: r.get(10)?,
        connection: r.get(11)?,
        auth_method: r.get(12)?,
        first_seen: r.get(13)?,
        last_seen: r.get(14)?,
        health: r.get(15)?,
        health_at: r.get(16)?,
        drifted: r.get(17)?,
        kind: r.get(18)?,
        cluster: r.get(19)?,
        steward: r.get(20)?,
        reachable: r.get(21)?,
        reachable_error: r.get(22)?,
        drift_at: r.get(23)?,
        verified_tags: r.get(24)?,
        stack: r.get(25)?,
        settled_revision: r.get(26)?,
        issuer: r.get(27)?,
        subject: r.get(28)?,
        token_until: r.get(29)?,
        drivers: r.get(30)?,
        waiting: r.get(31)?,
        machines: r.get(32)?,
    })
}

struct RawHost {
    id: String,
    agent_labels: String,
    labels: String,
    status: String,
    notes: String,
    token_hash: Option<String>,
    platform: Option<String>,
    arch: Option<String>,
    agent_version: Option<String>,
    applied_revision: Option<String>,
    last_plan_digest: Option<String>,
    connection: String,
    auth_method: Option<String>,
    first_seen: String,
    last_seen: Option<String>,
    health: String,
    health_at: Option<String>,
    drifted: bool,
    kind: String,
    cluster: Option<String>,
    steward: Option<String>,
    reachable: Option<String>,
    reachable_error: Option<String>,
    drift_at: Option<String>,
    verified_tags: Option<String>,
    stack: Option<String>,
    settled_revision: Option<String>,
    issuer: Option<String>,
    subject: Option<String>,
    token_until: Option<String>,
    drivers: Option<String>,
    waiting: Option<String>,
    machines: Option<String>,
}

impl RawHost {
    fn into_record(self) -> Result<HostRecord> {
        Ok(HostRecord {
            id: self.id,
            kind: match self.kind.as_str() {
                "cluster" => TargetKind::Cluster,
                "stack" => TargetKind::Stack,
                _ => TargetKind::Host,
            },
            stack: self.stack.map(|s| from_json(&s)).transpose()?,
            cluster: self.cluster.map(|c| from_json(&c)).transpose()?,
            agent_labels: from_json(&self.agent_labels)?,
            labels: from_json(&self.labels)?,
            verified_tags: self.verified_tags.map(|t| from_json(&t)).transpose()?,
            status: parse_status(&self.status),
            notes: self.notes,
            token_hash: self.token_hash,
            platform: self.platform,
            arch: self.arch,
            agent_version: self.agent_version,
            applied_revision: self.applied_revision,
            settled_revision: self.settled_revision,
            last_plan_digest: self.last_plan_digest,
            connection: match self.connection.as_str() {
                "online" => LinkState::Online,
                "outdated" => LinkState::Outdated,
                _ => LinkState::Offline,
            },
            auth_method: self.auth_method,
            first_seen: parse_ts(&self.first_seen)?,
            last_seen: parse_ts_opt(self.last_seen)?,
            health: parse_health(&self.health),
            health_at: parse_ts_opt(self.health_at)?,
            drifted: self.drifted,
            drift_at: parse_ts_opt(self.drift_at)?,
            steward: self.steward.filter(|s| !s.is_empty()),
            needs_someone: self.reachable.as_deref() == Some(Answer::Stuck.as_str()),
            reachable: match self.reachable.as_deref() {
                Some("reachable" | "stuck") => Some(true),
                Some("unreachable") => Some(false),
                _ => None,
            },
            reachable_error: self.reachable_error.filter(|e| !e.is_empty()),
            issuer: self.issuer,
            subject: self.subject,
            token_until: parse_ts_opt(self.token_until)?,
            drivers: self.drivers.map(|d| from_json(&d)).transpose()?,
            waiting: self.waiting.filter(|w| !w.is_empty()),
            machines: self.machines.map(|m| from_json(&m)).transpose()?,
        })
    }
}

/// What a target's API says to its steward.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Reachable,
    /// It answers, and takes no work until somebody does something about it.
    Stuck,
    Unreachable,
}

impl Answer {
    fn as_str(self) -> &'static str {
        match self {
            Answer::Reachable => "reachable",
            Answer::Stuck => "stuck",
            Answer::Unreachable => "unreachable",
        }
    }
}

impl From<bool> for Answer {
    fn from(reachable: bool) -> Self {
        match reachable {
            true => Answer::Reachable,
            false => Answer::Unreachable,
        }
    }
}

impl<'c> Hosts<'c> {
    pub(super) fn new(conn: &'c Connection, caches: &'c Caches) -> Self {
        Self { conn, caches }
    }

    /// Creates a host. Fails if it exists.
    pub fn create(&self, host: &NewHost) -> Result<HostRecord> {
        self.conn
            .execute(
                "INSERT INTO hosts (host_id, status, token_hash, auth_method, first_seen) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![host.id, status_str(host.status), host.token_hash, host.auth_method, ts(host.at)],
            )
            .map_err(db_error)?;
        self.get(&host.id)?.ok_or_else(|| {
            buckle_core::error::system("A host vanished right after it was created.", &[])
        })
    }

    /// Creates a cluster target. Fails if a target of that id exists.
    pub fn create_cluster(&self, cluster: &NewCluster) -> Result<HostRecord> {
        self.conn
            .execute(
                "INSERT INTO hosts (host_id, kind, cluster, agent_labels, labels, notes, status, first_seen) VALUES (?1, 'cluster', ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    cluster.id,
                    to_json(&cluster.cluster)?,
                    to_json(&cluster.agent_labels)?,
                    to_json(&cluster.labels)?,
                    cluster.notes,
                    status_str(cluster.status),
                    ts(cluster.at)
                ],
            )
            .map_err(db_error)?;
        self.target(&cluster.id)?.ok_or_else(|| {
            buckle_core::error::system("A cluster target vanished right after it was created.", &[])
        })
    }

    /// The host, if known. A cluster target of that id is not a host.
    pub fn get(&self, id: &str) -> Result<Option<HostRecord>> {
        self.conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM hosts WHERE host_id = ?1 AND kind = 'host'"),
                params![id],
                row,
            )
            .optional()
            .map_err(db_error)?
            .map(RawHost::into_record)
            .transpose()
    }

    /// The target (host, cluster or stack) of this id, if known.
    pub fn target(&self, id: &str) -> Result<Option<HostRecord>> {
        self.conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM hosts WHERE host_id = ?1"),
                params![id],
                row,
            )
            .optional()
            .map_err(db_error)?
            .map(RawHost::into_record)
            .transpose()
    }

    /// The host owning the token with this SHA-256 hash.
    pub fn by_token_hash(&self, hash: &str) -> Result<Option<HostRecord>> {
        self.conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM hosts WHERE token_hash = ?1"),
                params![hash],
                row,
            )
            .optional()
            .map_err(db_error)?
            .map(RawHost::into_record)
            .transpose()
    }

    /// Every host, by id (cluster targets excluded).
    pub fn list(&self) -> Result<Vec<HostRecord>> {
        self.select("WHERE kind = 'host'")
    }

    /// Every host and cluster, by id.
    pub fn targets(&self) -> Result<Vec<HostRecord>> {
        self.select("WHERE kind != 'stack'")
    }

    /// Every stack, by id.
    pub fn stacks(&self) -> Result<Vec<HostRecord>> {
        self.select("WHERE kind = 'stack'")
    }

    /// Every cluster target, by id.
    pub fn clusters(&self) -> Result<Vec<HostRecord>> {
        self.select("WHERE kind = 'cluster'")
    }

    fn select(&self, filter: &str) -> Result<Vec<HostRecord>> {
        let mut stmt = self
            .conn
            .prepare(&format!(
                "SELECT {COLUMNS} FROM hosts {filter} ORDER BY host_id"
            ))
            .map_err(db_error)?;
        let rows = stmt
            .query_map([], row)
            .map_err(db_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_error)?;
        rows.into_iter().map(RawHost::into_record).collect()
    }

    /// Replaces a cluster target's spec and seed labels (a declaration that
    /// changed, or an operator's edit).
    pub fn set_cluster(
        &self,
        id: &str,
        cluster: &ClusterInfo,
        agent_labels: &BTreeMap<String, String>,
    ) -> Result<bool> {
        let n = self
            .conn
            .execute(
                "UPDATE hosts SET cluster = ?2, agent_labels = ?3 WHERE host_id = ?1 AND kind = 'cluster'",
                params![id, to_json(cluster)?, to_json(agent_labels)?],
            )
            .map_err(db_error)?;
        Ok(n > 0)
    }

    /// Creates the stack `id` (`stack:NAME`), or records what the repository
    /// now declares of it.
    pub fn put_stack(
        &self,
        id: &str,
        stack: &StackInfo,
        labels: &BTreeMap<String, String>,
        at: DateTime<Utc>,
    ) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO hosts (host_id, kind, stack, agent_labels, status, first_seen) VALUES (?1, 'stack', ?2, ?3, 'active', ?4)
                 ON CONFLICT (host_id) DO UPDATE SET stack = excluded.stack, agent_labels = excluded.agent_labels WHERE kind = 'stack'",
                params![id, to_json(stack)?, to_json(labels)?, ts(at)],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// Records a Hello: version, platform, seed labels and connection.
    #[allow(clippy::too_many_arguments)]
    pub fn record_hello(
        &self,
        id: &str,
        agent_version: &str,
        platform: &str,
        arch: &str,
        agent_labels: &BTreeMap<String, String>,
        applied_revision: Option<&str>,
        last_plan_digest: Option<&str>,
        at: DateTime<Utc>,
    ) -> Result<()> {
        let none_if_empty = |s: &str| (!s.is_empty()).then(|| s.to_owned());
        self.conn
            .execute(
                "UPDATE hosts SET agent_version = ?2, platform = COALESCE(?3, platform), arch = COALESCE(?4, arch), agent_labels = ?5, settled_revision = CASE WHEN applied_revision = ?6 THEN settled_revision END, applied_revision = COALESCE(?6, applied_revision), last_plan_digest = COALESCE(?7, last_plan_digest), connection = 'online', last_seen = ?8 WHERE host_id = ?1",
                params![
                    id,
                    agent_version,
                    none_if_empty(platform),
                    none_if_empty(arch),
                    to_json(agent_labels)?,
                    applied_revision.and_then(none_if_empty),
                    last_plan_digest.and_then(none_if_empty),
                    ts(at)
                ],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// Marks the host online or offline.
    pub fn set_connection(&self, id: &str, state: LinkState, at: DateTime<Utc>) -> Result<()> {
        let s = match state {
            LinkState::Online => "online",
            LinkState::Outdated => "outdated",
            LinkState::Offline => "offline",
        };
        self.conn
            .execute(
                "UPDATE hosts SET connection = ?2, last_seen = ?3 WHERE host_id = ?1",
                params![id, s, ts(at)],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// Marks every host offline (server start).
    pub fn mark_all_offline(&self) -> Result<()> {
        self.conn
            .execute("UPDATE hosts SET connection = 'offline'", [])
            .map_err(db_error)?;
        Ok(())
    }

    /// Updates liveness.
    pub fn touch(&self, id: &str, at: DateTime<Utc>) -> Result<()> {
        self.conn
            .execute(
                "UPDATE hosts SET last_seen = ?2 WHERE host_id = ?1",
                params![id, ts(at)],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// Records whose token the plugin proved itself with, and until when that
    /// holds.
    pub fn set_workload(
        &self,
        id: &str,
        (issuer, subject): (&str, &str),
        until: DateTime<Utc>,
    ) -> Result<()> {
        self.conn
            .execute(
                "UPDATE hosts SET auth_method = ?2, issuer = ?3, subject = ?4, token_until = ?5 WHERE host_id = ?1",
                params![id, WORKLOAD_IDENTITY, issuer, subject, ts(until)],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// The plugin that has the lease of `target`.
    pub fn leased(&self, target: &str) -> Result<Option<String>> {
        let key = format!("{}{target}", keys::EXECUTOR_PREFIX);
        crate::store::kv::Kv::new(self.conn).get(&key)
    }

    /// Records the drivers that the plugin offers.
    pub fn set_drivers(&self, id: &str, drivers: Option<&[OfferedDriver]>) -> Result<()> {
        self.conn
            .execute(
                "UPDATE hosts SET drivers = ?2 WHERE host_id = ?1",
                params![id, drivers.map(|d| to_json(&d)).transpose()?],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// Sets the issued per-host token's hash.
    pub fn set_token_hash(&self, id: &str, hash: &str) -> Result<()> {
        self.conn
            .execute(
                "UPDATE hosts SET token_hash = ?2 WHERE host_id = ?1",
                params![id, hash],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// Sets the registration status.
    pub fn set_status(&self, id: &str, status: HostStatus) -> Result<bool> {
        let n = self
            .conn
            .execute(
                "UPDATE hosts SET status = ?2 WHERE host_id = ?1",
                params![id, status_str(status)],
            )
            .map_err(db_error)?;
        Ok(n > 0)
    }

    /// Replaces the server-managed labels.
    pub fn set_labels(&self, id: &str, labels: &BTreeMap<String, String>) -> Result<bool> {
        let n = self
            .conn
            .execute(
                "UPDATE hosts SET labels = ?2 WHERE host_id = ?1",
                params![id, to_json(labels)?],
            )
            .map_err(db_error)?;
        Ok(n > 0)
    }

    /// Records the tags the server verified for the host (`None`: it was
    /// not authenticated over the tailnet). Returns whether they changed.
    pub fn set_verified_tags(&self, id: &str, tags: Option<&[String]>) -> Result<bool> {
        let json = tags.map(|t| to_json(&t)).transpose()?;
        let n = self
            .conn
            .execute(
                "UPDATE hosts SET verified_tags = ?2 WHERE host_id = ?1 AND verified_tags IS NOT ?2",
                params![id, json],
            )
            .map_err(db_error)?;
        Ok(n > 0)
    }

    /// Replaces the operator notes.
    pub fn set_notes(&self, id: &str, notes: &str) -> Result<bool> {
        let n = self
            .conn
            .execute(
                "UPDATE hosts SET notes = ?2 WHERE host_id = ?1",
                params![id, notes],
            )
            .map_err(db_error)?;
        Ok(n > 0)
    }

    /// Records the applied revision.
    pub fn set_applied_revision(&self, id: &str, revision: &str) -> Result<()> {
        self.conn
            .execute(
                "UPDATE hosts SET settled_revision = CASE WHEN applied_revision = ?2 THEN settled_revision END, applied_revision = ?2 WHERE host_id = ?1",
                params![id, revision],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// Records that host `id` is on `revision` as it is: nothing it is given
    /// differs from what it last applied.
    pub fn settle(&self, id: &str, revision: &str) -> Result<()> {
        self.conn
            .execute(
                "UPDATE hosts SET settled_revision = ?2 WHERE host_id = ?1",
                params![id, revision],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// Records the latest plan digest.
    pub fn set_last_plan_digest(&self, id: &str, digest: &str) -> Result<()> {
        self.conn
            .execute(
                "UPDATE hosts SET last_plan_digest = ?2 WHERE host_id = ?1",
                params![id, digest],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// Records the health roll-up.
    pub fn set_health(&self, id: &str, health: HealthSummary, at: DateTime<Utc>) -> Result<()> {
        self.conn
            .execute(
                "UPDATE hosts SET health = ?2, health_at = ?3 WHERE host_id = ?1",
                params![id, health_str(health), ts(at)],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// Records which host agent holds a cluster target's lease (`None`:
    /// nobody). A cluster without a steward is neither reachable nor not:
    /// nobody is asking.
    pub fn set_steward(&self, id: &str, steward: Option<&str>) -> Result<()> {
        self.conn
            .execute(
                "UPDATE hosts SET steward = ?2, reachable = CASE WHEN ?2 IS NULL THEN NULL ELSE reachable END, reachable_error = CASE WHEN ?2 IS NULL THEN NULL ELSE reachable_error END, waiting = CASE WHEN ?2 IS NULL THEN NULL ELSE waiting END WHERE host_id = ?1",
                params![id, steward],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// Records whether a cluster target's API answers its steward (else the
    /// `error`), why it is `waiting` to take work, and its `machines`, which
    /// stay as they are when it did not say.
    pub fn set_reachable(
        &self,
        id: &str,
        answer: impl Into<Answer>,
        error: Option<&str>,
        waiting: Option<&str>,
        machines: Option<&[Machine]>,
    ) -> Result<()> {
        let answer = answer.into();
        self.conn
            .execute(
                "UPDATE hosts SET reachable = ?2, reachable_error = ?3, waiting = ?4, machines = COALESCE(?5, machines) WHERE host_id = ?1",
                params![
                    id,
                    answer.as_str(),
                    error.filter(|_| waiting.is_none()),
                    waiting.filter(|_| answer != Answer::Unreachable),
                    machines.map(|m| to_json(&m)).transpose()?,
                ],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// Records whether the last drift pass found changes.
    pub fn set_drifted(&self, id: &str, drifted: bool) -> Result<()> {
        self.conn
            .execute(
                "UPDATE hosts SET drifted = ?2 WHERE host_id = ?1",
                params![id, drifted],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// Forgets the target and everything known of its current state.
    ///
    /// What was recorded about its past stays: see [`Self::remove`].
    pub fn delete(&self, id: &str) -> Result<bool> {
        for (table, column) in [
            ("health", "host"),
            ("host_facts", "host_id"),
            ("host_drift", "host_id"),
            ("paused_units", "target"),
            ("placements", "target"),
            ("agent_reports", "host"),
        ] {
            self.conn
                .execute(&format!("DELETE FROM {table} WHERE {column} = ?1"), [id])
                .map_err(db_error)?;
        }
        self.caches.forget_facts(id);
        let n = self
            .conn
            .execute("DELETE FROM hosts WHERE host_id = ?1", params![id])
            .map_err(db_error)?;
        Ok(n > 0)
    }

    /// Removes a target with everything there is about it; whether there was
    /// one. What a rollout under way has of it goes once that has ended
    /// ([`Self::purge_removed`]).
    pub fn remove(&self, id: &str, at: DateTime<Utc>) -> Result<bool> {
        if !self.delete(id)? {
            return Ok(false);
        }
        self.conn
            .execute(
                "DELETE FROM kv WHERE key = ?1",
                [format!("{}{id}", keys::EXECUTOR_PREFIX)],
            )
            .map_err(db_error)?;
        self.conn
            .execute(
                "INSERT OR REPLACE INTO removed_targets (id, at) VALUES (?1, ?2)",
                params![id, ts(at)],
            )
            .map_err(db_error)?;
        self.purge_removed()?;
        Ok(true)
    }

    /// Drops the history of the targets that were removed. One that came
    /// back under the same name keeps what it did since.
    pub(super) fn purge_removed(&self) -> Result<()> {
        const OVER: &str = "NOT IN (SELECT id FROM rollouts WHERE live = 1)";
        let removed: Vec<(String, String)> = {
            let mut query = self
                .conn
                .prepare("SELECT id, at FROM removed_targets")
                .map_err(db_error)?;
            let rows = query.query_map([], |r| Ok((r.get(0)?, r.get(1)?)));
            rows.and_then(Iterator::collect).map_err(db_error)?
        };
        if removed.is_empty() {
            return Ok(());
        }
        for (id, at) in removed {
            let of = params![id, at];
            let runs = format!("host = ?1 AND started_at <= ?2 AND COALESCE(rollout, '') {OVER}");
            for gone in [
                format!(
                    "DELETE FROM run_events WHERE run_id IN (SELECT run_id FROM runs WHERE {runs})"
                ),
                format!("DELETE FROM runs WHERE {runs}"),
                format!(
                    "DELETE FROM rollout_hosts WHERE host = ?1 AND created_at <= ?2 AND rollout {OVER}"
                ),
                "DELETE FROM removed_targets WHERE id = ?1 AND at = ?2
                 AND NOT EXISTS (SELECT 1 FROM rollout_hosts WHERE host = ?1 AND created_at <= ?2)
                 AND NOT EXISTS (SELECT 1 FROM runs WHERE host = ?1 AND started_at <= ?2)"
                    .to_owned(),
            ] {
                self.conn.execute(&gone, of).map_err(db_error)?;
            }
        }
        super::plans::sweep(self.conn)?;
        Ok(())
    }

    /// Stores a target's facts document, replacing the one it held: only
    /// the latest is ever read.
    pub fn record_facts(
        &self,
        id: &str,
        facts: &serde_json::Value,
        at: DateTime<Utc>,
    ) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO host_facts (host_id, facts, collected_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT (host_id) DO UPDATE SET facts = excluded.facts, collected_at = excluded.collected_at",
                params![id, to_json(facts)?, ts(at)],
            )
            .map_err(db_error)?;
        // For facts replaced within the clock's resolution.
        self.caches.forget_facts(id);
        Ok(())
    }

    /// The latest facts and when they were collected. They are shared: a
    /// document is tens of kilobytes, parsed once for each time it changes.
    pub fn latest_facts(
        &self,
        id: &str,
    ) -> Result<Option<(Arc<serde_json::Value>, DateTime<Utc>)>> {
        let at: Option<String> = self
            .conn
            .prepare_cached("SELECT collected_at FROM host_facts WHERE host_id = ?1")
            .and_then(|mut s| s.query_row(params![id], |r| r.get(0)).optional())
            .map_err(db_error)?;
        let Some(at) = at else { return Ok(None) };
        if let Some(facts) = self.caches.facts(id, &at) {
            return Ok(Some((facts, parse_ts(&at)?)));
        }
        let (text, at): (String, String) = self
            .conn
            .query_row(
                "SELECT facts, collected_at FROM host_facts WHERE host_id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(db_error)?;
        let facts: Arc<serde_json::Value> = Arc::new(from_json(&text)?);
        let collected = parse_ts(&at)?;
        self.caches.keep_facts(id, at, facts.clone());
        Ok(Some((facts, collected)))
    }

    /// The latest facts, or null before the target reported any.
    pub fn facts_or_null(&self, id: &str) -> Result<Arc<serde_json::Value>> {
        Ok(self
            .latest_facts(id)?
            .map(|(facts, _)| facts)
            .unwrap_or_default())
    }
}

#[cfg(test)]
impl HostRecord {
    /// An active host as the store returns it, for tests: what its agent
    /// reports, what the server set, and the tags the tailnet verified.
    pub(crate) async fn fixture(
        id: &str,
        agent_labels: &[(&str, &str)],
        labels: &[(&str, &str)],
        tags: Option<&[&str]>,
    ) -> Self {
        let map = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let (id, agent, server) = (id.to_owned(), map(agent_labels), map(labels));
        let tags: Option<Vec<String>> = tags.map(|t| t.iter().map(|t| t.to_string()).collect());
        super::Store::in_memory()
            .await
            .unwrap()
            .call(move |db| {
                let now = Utc::now();
                db.hosts().create(&NewHost {
                    id: id.clone(),
                    status: HostStatus::Active,
                    token_hash: None,
                    auth_method: "tailscale".into(),
                    at: now,
                })?;
                db.hosts()
                    .record_hello(&id, "2.0.0", "linux", "aarch64", &agent, None, None, now)?;
                db.hosts().set_labels(&id, &server)?;
                db.hosts().set_verified_tags(&id, tags.as_deref())?;
                Ok(db.hosts().get(&id)?.expect("just created"))
            })
            .await
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::super::Store;
    use super::*;

    #[tokio::test]
    async fn verified_tags_are_kept_per_host_and_say_when_they_change() {
        let host = HostRecord::fixture("pi-1", &[], &[], None).await;
        assert_eq!(
            host.verified_tags, None,
            "not authenticated over the tailnet"
        );
        let tagged = HostRecord::fixture("pi-1", &[], &[], Some(&["tag:z2"])).await;
        assert_eq!(tagged.verified_tags, Some(vec!["tag:z2".to_owned()]));
        let untagged = HostRecord::fixture("pi-1", &[], &[], Some(&[])).await;
        assert_eq!(
            untagged.verified_tags,
            Some(vec![]),
            "on the tailnet, without tags"
        );

        let store = Store::in_memory().await.unwrap();
        let changes = store
            .call(|db| {
                db.hosts().create(&NewHost {
                    id: "pi-1".into(),
                    status: HostStatus::Active,
                    token_hash: None,
                    auth_method: "tailscale".into(),
                    at: Utc::now(),
                })?;
                let tags = vec!["tag:z2".to_owned()];
                Ok([
                    db.hosts().set_verified_tags("pi-1", Some(&tags))?,
                    db.hosts().set_verified_tags("pi-1", Some(&tags))?,
                    db.hosts().set_verified_tags("pi-1", None)?,
                ])
            })
            .await
            .unwrap();
        assert_eq!(changes, [true, false, true]);
    }

    #[tokio::test]
    async fn hosts_enrol_with_a_token_and_are_found_by_its_hash() {
        let store = Store::in_memory().await.unwrap();
        let now = Utc::now();
        let found = store
            .call(move |db| {
                db.hosts().create(&NewHost {
                    id: "pi-1".into(),
                    status: HostStatus::Pending,
                    token_hash: Some("abc".into()),
                    auth_method: "token".into(),
                    at: now,
                })?;
                db.hosts().set_status("pi-1", HostStatus::Active)?;
                let mut labels = BTreeMap::new();
                labels.insert("role".to_string(), "worker".to_string());
                db.hosts().record_hello(
                    "pi-1", "2.0.0", "linux", "aarch64", &labels, None, None, now,
                )?;
                let mut server = BTreeMap::new();
                server.insert("role".to_string(), "canary".to_string());
                db.hosts().set_labels("pi-1", &server)?;
                Ok((
                    db.hosts().by_token_hash("abc")?,
                    db.hosts().by_token_hash("nope")?,
                ))
            })
            .await
            .unwrap();
        let host = found.0.expect("token hash finds the host");
        assert_eq!(host.id, "pi-1");
        assert_eq!(host.status, HostStatus::Active);
        assert_eq!(host.connection, LinkState::Online);
        assert_eq!(host.effective_labels()["role"], "canary");
        assert_eq!(host.agent_labels["role"], "worker");
        assert!(found.1.is_none());
    }

    #[tokio::test]
    async fn cluster_targets_share_the_table_but_not_the_host_views() {
        let store = Store::in_memory().await.unwrap();
        let now = Utc::now();
        let spec = buckle_api::ClusterSpec {
            kind: buckle_api::ClusterKind::Nomad,
            description: String::new(),
            api: None,
            ui: None,
            nodes: Some("target.groups contains \"nomad\"".into()),
            executors: None,
            identity: buckle_api::ClusterSpec::default_identity(),
            cluster: None,
            scope: Default::default(),
            trust: None,
            watch: None,
        };
        let (host, target, hosts, targets, clusters) = store
            .call(move |db| {
                db.hosts().create(&NewHost {
                    id: "pi-1".into(),
                    status: HostStatus::Active,
                    token_hash: None,
                    auth_method: "token".into(),
                    at: now,
                })?;
                db.hosts().create_cluster(&NewCluster {
                    id: "home-nomad".into(),
                    cluster: ClusterInfo {
                        spec: spec.clone(),
                        declared: true,
                    },
                    agent_labels: [("site".to_string(), "home".to_string())].into(),
                    labels: BTreeMap::new(),
                    notes: String::new(),
                    status: HostStatus::Active,
                    at: now,
                })?;
                db.hosts()
                    .set_health("home-nomad", HealthSummary::Healthy, now)?;
                Ok((
                    db.hosts().get("home-nomad")?,
                    db.hosts().target("home-nomad")?,
                    db.hosts().list()?,
                    db.hosts().targets()?,
                    db.hosts().clusters()?,
                ))
            })
            .await
            .unwrap();
        assert!(host.is_none(), "a cluster is not a host");
        let target = target.expect("the cluster is a target");
        assert_eq!(target.kind, TargetKind::Cluster);
        assert_eq!(
            target.cluster.as_ref().map(|c| &c.spec.kind),
            Some(&buckle_api::ClusterKind::Nomad)
        );
        assert!(target.cluster.as_ref().is_some_and(|c| c.declared));
        assert_eq!(target.effective_labels()["site"], "home");
        assert_eq!(target.health, HealthSummary::Healthy);
        assert_eq!(
            hosts.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(),
            vec!["pi-1"]
        );
        assert_eq!(targets.len(), 2);
        assert_eq!(clusters.len(), 1);
    }

    #[tokio::test]
    async fn token_hashes_are_unique() {
        let store = Store::in_memory().await.unwrap();
        let now = Utc::now();
        let result = store
            .call(move |db| {
                for id in ["a", "b"] {
                    db.hosts().create(&NewHost {
                        id: id.into(),
                        status: HostStatus::Active,
                        token_hash: Some("same".into()),
                        auth_method: "token".into(),
                        at: now,
                    })?;
                }
                Ok(())
            })
            .await;
        assert!(result.is_err());
    }
}
