//! Who a plugin is that runs inside a cluster (`agents.auth:
//! workload_identity`), and which targets a plugin may serve.
//!
//! The plugin presents the token its scheduler gave it (a Nomad workload
//! identity, a projected ServiceAccount token). The server accepts it when one
//! of the issuers in `fleet.issuers` signed it and it is meant for `buckle`.
//! That says who the plugin is and nothing more: each target's `served_by`
//! says whom it takes ([`serves`]). A cluster that was added through the API
//! has an issuer and subjects of its own instead (`trust`).
//!
//! Keys come from three places: those pinned in the configuration, those
//! learned from a plugin, and the URL the server fetches (cached for an hour,
//! refetched at most once a minute for an unknown `kid`), which is asked only
//! where no other has the key. Where there is no URL, a plugin may relay the
//! key set it reads inside the cluster; the server learns it once the token has
//! verified against a key it already trusted and the relayed set holds that
//! same key. It then counts for tokens that name this plugin again, and no
//! other. So a relay follows the cluster's key rotation, and could at most say
//! who else is the plugin that sent it.

use crate::store::HostRecord;
use buckle_api::{ClusterSpec, ClusterTrust};
use buckle_core::Filter;
use buckle_core::engine::Revision;
use buckle_core::model::{Driver, FleetConfig};
use buckle_core::selectors::admits_workload;
use chrono::{DateTime, Utc};
use jsonwebtoken::jwk::{Jwk, JwkSet};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The audience an executor's token must carry.
pub const AUDIENCE: &str = "buckle";

/// How far the clocks may be apart, in seconds.
const LEEWAY: u64 = 30;

const JWKS_TTL: Duration = Duration::from_secs(3600);
const JWKS_REFETCH_INTERVAL: Duration = Duration::from_secs(60);
/// How long an address that did not answer is left alone.
const JWKS_RETRY_INTERVAL: Duration = Duration::from_secs(30);

/// How long a token counts at most before it is checked again.
const LONGEST: chrono::Duration = chrono::Duration::hours(24);

const ACCEPTED_ALGORITHMS: &[jsonwebtoken::Algorithm] = &[
    jsonwebtoken::Algorithm::RS256,
    jsonwebtoken::Algorithm::RS384,
    jsonwebtoken::Algorithm::RS512,
    jsonwebtoken::Algorithm::PS256,
    jsonwebtoken::Algorithm::PS384,
    jsonwebtoken::Algorithm::PS512,
    jsonwebtoken::Algorithm::ES256,
    jsonwebtoken::Algorithm::ES384,
    jsonwebtoken::Algorithm::EdDSA,
];

/// Where the key set that `subject` relayed is kept. It goes with what the
/// issuer was declared with.
pub fn learned_key(issuer: &Issuer, subject: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut declared = Sha256::new();
    let trust = &issuer.trust;
    for part in [&trust.jwks_url, &trust.keys, &trust.issuer] {
        let part = part.as_deref().unwrap_or_default();
        declared.update((part.len() as u64).to_le_bytes());
        declared.update(part);
    }
    declared.update(subject);
    let digest = hex::encode(declared.finalize());
    format!("trust/{}/{}/jwks", issuer.name, &digest[..32])
}

/// The name of the issuer of a cluster that was added through the API. No
/// issuer of the repository can have it.
fn own_issuer(cluster: &str) -> String {
    format!("target:{cluster}")
}

/// Whether `served_by`, of a target of `driver` in `fleet`, takes the plugin on
/// `host`.
///
/// A plugin that is known by a token has to be named, by issuer and subject: a
/// selector written for hosts never lets one in by accident.
pub fn takes(
    served_by: Option<&Filter>,
    driver: Driver,
    host: &HostRecord,
    fleet: &FleetConfig,
) -> bool {
    let Some(served_by) = served_by.filter(|_| host.offers(driver)) else {
        return false;
    };
    match host.issuer.as_deref() {
        None => crate::fleet::trust_context(host, fleet).matches(served_by),
        Some(issuer) => host.workload().is_some_and(|(_, subject)| {
            fleet.fleet.issuers.contains_key(issuer) && admits_workload(served_by, issuer, subject)
        }),
    }
}

/// The plugin that serves cluster `target`, or where none does, the one to
/// bring back: of those that may, as `fleet` has it, one that is connected and
/// not active, or else the one heard from last.
pub fn server_of(
    db: &crate::store::Db<'_>,
    target: &HostRecord,
    steward: Option<&str>,
    fleet: &FleetConfig,
) -> buckle_core::Result<Option<HostRecord>> {
    let spec = target.cluster.as_ref().map(|c| &c.spec);
    let may = |h: &HostRecord| {
        h.kind == buckle_api::TargetKind::Host && serves(h, &target.id, fleet, |_| spec.cloned())
    };
    if let Some(steward) = steward
        && let Some(steward) = db.hosts().get(steward)?.filter(may)
    {
        return Ok(Some(steward));
    }
    let hosts = db.hosts().list()?.into_iter().filter(may);
    let active = |h: &HostRecord| h.status == buckle_api::HostStatus::Active;
    let online = |h: &HostRecord| h.connection != buckle_api::Connection::Offline;
    Ok(hosts.max_by_key(|h| (online(h), active(h), h.last_seen)))
}

/// Whether the plugin on `host` may serve `target`: its `served_by` in
/// `fleet` takes the plugin. `stored` has what the store says of a cluster,
/// which decides for one that `fleet` does not declare.
pub fn serves(
    host: &HostRecord,
    target: &str,
    fleet: &FleetConfig,
    stored: impl Fn(&str) -> Option<ClusterSpec>,
) -> bool {
    if let Some(declared) = fleet.fleet.runners.get(target) {
        return takes(declared.served_by.as_ref(), Driver::Terraform, host, fleet);
    }
    if let Some(declared) = fleet.fleet.clusters.get(target) {
        return takes(
            declared.served_by.as_ref(),
            declared.kind.into(),
            host,
            fleet,
        );
    }
    let Some(spec) = stored(target) else {
        return false;
    };
    let driver = crate::targets::core_kind(&spec.kind).into();
    match host.issuer.as_deref() {
        None => {
            let executors = spec.executors.as_deref();
            let executors = executors.and_then(|s| crate::fleet::stored_trust(s, fleet));
            takes(executors.as_ref(), driver, host, fleet)
        }
        // A part of a cluster goes by the cluster's own trust.
        Some(issuer) => {
            let cluster = spec.cluster.as_deref().unwrap_or(target);
            let trust = match spec.cluster.as_deref() {
                Some(parent) => stored(parent).and_then(|p| Some((p.kind, p.trust?))),
                None => spec.trust.map(|trust| (spec.kind, trust)),
            };
            host.offers(driver)
                && issuer == own_issuer(cluster)
                && host.workload().is_some_and(|(_, subject)| {
                    trust.is_some_and(|(kind, t)| t.subjects(&kind).iter().any(|s| s == subject))
                })
        }
    }
}

/// The fleet of `revision`, or one without anything in it.
pub fn fleet_of(revision: Option<&Revision>) -> Option<&FleetConfig> {
    static EMPTY: std::sync::LazyLock<Option<FleetConfig>> =
        std::sync::LazyLock::new(|| FleetConfig::parse("version: 3\n").ok());
    revision.map(|r| &r.fleet).or(EMPTY.as_ref())
}

/// Every target that [`serves`] is true of.
pub fn served(
    host: &HostRecord,
    fleet: &FleetConfig,
    clusters: &BTreeMap<String, ClusterSpec>,
) -> Vec<String> {
    let declared = fleet
        .fleet
        .clusters
        .keys()
        .chain(fleet.fleet.runners.keys());
    let all: BTreeSet<&String> = declared.chain(clusters.keys()).collect();
    all.into_iter()
        .filter(|t| serves(host, t, fleet, |id| clusters.get(id).cloned()))
        .cloned()
        .collect()
}

/// Every target that [`serves`] is true of in one of `revisions`.
pub fn served_in_any(
    host: &HostRecord,
    revisions: &[Arc<Revision>],
    clusters: &BTreeMap<String, ClusterSpec>,
) -> BTreeSet<String> {
    let fleets: Vec<&FleetConfig> = match revisions {
        [] => fleet_of(None).into_iter().collect(),
        all => all.iter().map(|r| &r.fleet).collect(),
    };
    let all = fleets.into_iter().flat_map(|f| served(host, f, clusters));
    all.collect()
}

/// The ids of the keys in a JWKS document.
pub fn key_ids(set: &str) -> Vec<String> {
    let keys = parse(set).map(|set| set.keys).unwrap_or_default();
    let ids = keys.into_iter().filter_map(|k| k.common.key_id);
    ids.collect()
}

/// What the store says of each cluster among `targets`.
pub fn specs(targets: &[HostRecord]) -> BTreeMap<String, ClusterSpec> {
    let clusters = targets.iter().filter_map(|t| {
        let spec = t.cluster.as_ref()?.spec.clone();
        Some((t.id.clone(), spec))
    });
    clusters.collect()
}

/// An issuer whose tokens the server accepts.
#[derive(Debug, Clone)]
pub struct Issuer {
    /// What `plugin.issuer` reads: its name in `fleet.issuers`, or
    /// `target:ID` for a cluster added through the API.
    pub name: String,
    pub trust: ClusterTrust,
    /// The only ones that it may name, for a cluster added through the API.
    pub subjects: Option<Vec<String>>,
    /// The key set that the plugin relayed before (JWKS JSON).
    pub learned: Option<String>,
}

/// The issuers that `revision` declares, and the one of each of `clusters` that
/// was added through the API with a `trust` of its own.
pub fn issuers(revision: Option<&Revision>, clusters: &[HostRecord]) -> Vec<Issuer> {
    let declared = revision.into_iter().flat_map(|r| &r.fleet.fleet.issuers);
    let declared = declared.map(|(name, issuer)| Issuer {
        name: name.clone(),
        trust: ClusterTrust {
            jwks_url: issuer.jwks.clone(),
            keys: issuer.keys_json(),
            issuer: issuer.issuer.clone(),
            subjects: Vec::new(),
        },
        subjects: None,
        learned: None,
    });
    let own = clusters.iter().filter_map(|row| {
        let info = row.cluster.as_ref().filter(|c| !c.declared)?;
        let spec = &info.spec;
        let trust = spec.trust.as_ref().filter(|_| spec.cluster.is_none())?;
        Some(Issuer {
            name: own_issuer(&row.id),
            subjects: Some(trust.subjects(&spec.kind)),
            trust: (**trust).clone(),
            learned: None,
        })
    });
    declared.chain(own).collect()
}

/// Whom `token` names, by its own account: nothing is verified.
pub fn claimed_subject(token: &str) -> Option<String> {
    use base64::Engine as _;
    let claims = token.split('.').nth(1)?;
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(claims);
    subject(&serde_json::from_slice(&claims.ok()?).ok()?)
}

/// Who presented a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    pub issuer: String,
    pub subject: String,
    /// When the token stops counting.
    pub until: DateTime<Utc>,
    /// A key set to remember and where ([`learned_key`]), when the plugin
    /// relayed one that holds the key that verified its token and differs
    /// from what was learned before.
    pub learn: Option<(String, String)>,
}

/// What an address said of its signing keys.
#[derive(Default)]
struct Address {
    keys: Option<JwkSet>,
    read: Option<Instant>,
    /// When it was last asked for a key it did not have before.
    forced: Option<Instant>,
    failed: Option<Instant>,
}

/// Checks workload identity tokens against their issuers' keys.
pub struct WorkloadTrust {
    http: reqwest::Client,
    addresses: Mutex<HashMap<String, Arc<tokio::sync::Mutex<Address>>>>,
}

impl Default for WorkloadTrust {
    fn default() -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap_or_default(),
            addresses: Mutex::new(HashMap::new()),
        }
    }
}

impl WorkloadTrust {
    /// Whose `token` is, going by `issuers`. `relayed` is the key set the
    /// plugin read inside its cluster.
    pub async fn verify(
        &self,
        issuers: &[Issuer],
        token: &str,
        relayed: Option<&str>,
    ) -> Result<Verified, String> {
        let header = jsonwebtoken::decode_header(token)
            .map_err(|_| "The workload identity token is not a JWT.".to_owned())?;
        if !ACCEPTED_ALGORITHMS.contains(&header.alg) {
            return Err(format!(
                "The workload identity token is signed with {:?}; only asymmetric signatures are accepted.",
                header.alg
            ));
        }
        let kid = header.kid.ok_or_else(|| {
            "The workload identity token names no signing key (`kid`).".to_owned()
        })?;
        let mut accepted = Vec::new();
        let mut refusals = Vec::new();
        for (issuer, jwk) in self.keys(issuers, &kid).await {
            match check(issuer, &jwk, header.alg, token) {
                Ok((subject, until)) => accepted.push((issuer, subject, until, jwk)),
                Err(why) => refusals.push(format!("{}: {why}", issuer.name)),
            }
        }
        // The repository's issuers go before that of a cluster added through
        // the API.
        if accepted.iter().any(|(i, ..)| i.subjects.is_none()) {
            accepted.retain(|(i, ..)| i.subjects.is_none());
        }
        match accepted.len() {
            0 if refusals.is_empty() => Err(
                "No issuer in `fleet.issuers` holds the key that signed this workload identity token."
                    .to_owned(),
            ),
            0 => Err(format!(
                "The workload identity token was refused ({}).",
                refusals.join("; ")
            )),
            1 => {
                let (issuer, subject, until, jwk) = accepted.remove(0);
                Ok(Verified {
                    issuer: issuer.name.clone(),
                    learn: learnable(
                        relayed.filter(|_| issuer.trust.jwks_url.is_none()),
                        &kid,
                        &jwk,
                        issuer.learned.as_deref(),
                    )
                    .map(|keys| (learned_key(issuer, &subject), keys)),
                    subject,
                    until,
                })
            }
            _ => Err(format!(
                "The workload identity token may be of several issuers ({}): they share its key. Declare the cluster once in `fleet.issuers`, or give each its own `issuer`.",
                accepted
                    .iter()
                    .map(|(i, ..)| i.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }

    /// The issuers that hold the key `kid`, with it: those that pinned or
    /// learned it, or else those whose address has it.
    async fn keys<'a>(&self, issuers: &'a [Issuer], kid: &str) -> Vec<(&'a Issuer, Jwk)> {
        let held = issuers.iter().filter_map(|issuer| {
            let sets = [issuer.trust.keys.as_deref(), issuer.learned.as_deref()];
            let mut sets = sets.into_iter().flatten().filter_map(parse);
            Some((issuer, sets.find_map(|set| set.find(kid).cloned())?))
        });
        let held: Vec<_> = held.collect();
        if !held.is_empty() {
            return held;
        }
        let asked = issuers.iter().map(|issuer| async move {
            let url = issuer.trust.jwks_url.as_deref()?;
            Some((issuer, self.fetched(url, kid).await?))
        });
        let asked = futures::future::join_all(asked).await;
        asked.into_iter().flatten().collect()
    }

    /// The key `kid` at `url`, which one caller asks at a time.
    async fn fetched(&self, url: &str, kid: &str) -> Option<Jwk> {
        let address = {
            let mut all = self.addresses.lock().ok()?;
            all.entry(url.to_owned()).or_default().clone()
        };
        let mut address = address.lock().await;
        let within = |at: Option<Instant>, limit| at.is_some_and(|at| at.elapsed() < limit);
        let find = |keys: &Option<JwkSet>| keys.as_ref().and_then(|set| set.find(kid).cloned());
        let fresh = within(address.read, JWKS_TTL);
        let had = find(&address.keys);
        // A stale set is better than none while the cluster is unreachable.
        if fresh && had.is_some()
            || fresh && within(address.forced, JWKS_REFETCH_INTERVAL)
            || within(address.failed, JWKS_RETRY_INTERVAL)
        {
            return had;
        }
        if fresh {
            address.forced = Some(Instant::now());
        }
        let got = async {
            let answer = self.http.get(url).send().await?.error_for_status()?;
            answer.json::<JwkSet>().await
        };
        match got.await {
            Ok(keys) => {
                address.keys = Some(keys);
                address.read = Some(Instant::now());
                address.failed = None;
            }
            Err(err) => {
                tracing::warn!(%url, error = %err, "could not read a cluster's signing keys");
                address.failed = Some(Instant::now());
            }
        }
        find(&address.keys)
    }
}

fn parse(set: &str) -> Option<JwkSet> {
    serde_json::from_str(set).ok()
}

/// Whom the token names and until when it counts, if its signature, audience,
/// lifetime and issuer are as `issuer` has them.
fn check(
    issuer: &Issuer,
    jwk: &Jwk,
    alg: jsonwebtoken::Algorithm,
    token: &str,
) -> Result<(String, DateTime<Utc>), String> {
    let key = jsonwebtoken::DecodingKey::from_jwk(jwk)
        .map_err(|_| "its signing key cannot be read".to_owned())?;
    let mut validation = jsonwebtoken::Validation::new(alg);
    validation.leeway = LEEWAY;
    validation.set_audience(&[AUDIENCE]);
    validation.validate_exp = true;
    validation.validate_nbf = true;
    validation.set_required_spec_claims(&["exp", "aud"]);
    if let Some(iss) = &issuer.trust.issuer {
        validation.set_issuer(&[iss]);
    }
    let claims = jsonwebtoken::decode::<serde_json::Map<String, serde_json::Value>>(
        token,
        &key,
        &validation,
    )
    .map_err(|e| match e.kind() {
        jsonwebtoken::errors::ErrorKind::ExpiredSignature => "the token has expired".to_owned(),
        jsonwebtoken::errors::ErrorKind::InvalidAudience => {
            format!("the token is not meant for `{AUDIENCE}`")
        }
        jsonwebtoken::errors::ErrorKind::InvalidIssuer => "the token's issuer differs".to_owned(),
        _ => "the token's signature or claims do not verify".to_owned(),
    })?
    .claims;
    let subject = subject(&claims).ok_or_else(|| "the token names no subject".to_owned())?;
    if let Some(only) = &issuer.subjects
        && !only.contains(&subject)
    {
        return Err(format!("'{subject}' is not one of its trusted subjects"));
    }
    let until = claims.get("exp").and_then(|e| e.as_f64());
    let until = until.and_then(|e| DateTime::from_timestamp(e as i64 + LEEWAY as i64, 0));
    let until = until.ok_or("the token's end cannot be read")?;
    Ok((subject, until.min(Utc::now() + LONGEST)))
}

/// Who a token names: `namespace/job` for a Nomad workload identity, else
/// `sub`.
fn subject(claims: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    let text = |k: &str| {
        claims
            .get(k)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
    };
    match (text("nomad_namespace"), text("nomad_job_id")) {
        (Some(ns), Some(job)) => Some(format!("{ns}/{job}")),
        _ => text("sub").map(str::to_owned),
    }
}

/// The relayed set, when it holds the key that verified the token (the
/// same key, not just its `kid`) and is not what was learned already.
fn learnable(
    relayed: Option<&str>,
    kid: &str,
    used: &Jwk,
    learned: Option<&str>,
) -> Option<String> {
    let relayed = relayed.filter(|r| !r.trim().is_empty())?;
    let set = parse(relayed)?;
    let same = set.find(kid).is_some_and(|k| k.algorithm == used.algorithm);
    let known = learned.and_then(parse).is_some_and(|l| l.keys == set.keys);
    (same && !known).then(|| serde_json::to_string(&set).unwrap_or_default())
}

#[cfg(test)]
pub(crate) mod tests;
