//! The cluster targets of a fleet. A cluster is a virtual target (design: cluster workloads, D1 and
//! D6): nothing enrols for it; the server hands its workloads to an
//! executor, a host agent matching `executors`, with a credential Buckle
//! issues for the occasion.

use super::{Need, Outside};
use crate::Filter;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

/// The scheduler a cluster target speaks to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ClusterKind {
    Nomad,
    Kubernetes,
    /// A system that only its plugin knows.
    Outside(Outside),
}
by_name!(ClusterKind);

impl ClusterKind {
    /// The name as written in `buckle.yaml` and reported by the API.
    pub fn as_str(self) -> &'static str {
        match self {
            ClusterKind::Nomad => "nomad",
            ClusterKind::Kubernetes => "kubernetes",
            ClusterKind::Outside(driver) => driver.as_str(),
        }
    }
}

impl std::fmt::Display for ClusterKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ClusterKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "nomad" => Ok(ClusterKind::Nomad),
            "kubernetes" => Ok(ClusterKind::Kubernetes),
            other => match other.parse::<super::Driver>()?.cluster() {
                Some(kind) => Ok(kind),
                None => Err(format!(
                    "'{other}' has no targets that take each unit by itself"
                )),
            },
        }
    }
}

/// How an executor authenticates to the cluster. Written as one string:
/// `buckle_jwt` (the default), `local`, `workload` or `secret://NAME`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum ClusterIdentity {
    /// A short-lived JWT the Buckle server signs, exchanged through the
    /// cluster's JWT trust (a Nomad `jwt` auth method, a Kubernetes JWT
    /// authenticator).
    #[default]
    BuckleJwt,
    /// The executor host's own credential (root's kubeconfig on a k3s
    /// server, a Nomad management token in the agent's environment).
    Local,
    /// The executor runs inside the cluster and uses the identity its
    /// scheduler gave it (a Nomad workload identity, a projected
    /// ServiceAccount token).
    Workload,
    /// A static credential from the named `buckle.yaml` secret.
    Secret(String),
}

impl ClusterIdentity {
    /// Parses the `identity` field.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        if let Some(name) = raw.strip_prefix("secret://") {
            if name.is_empty() {
                return Err("`secret://` must name a secret declared in buckle.yaml".to_owned());
            }
            return Ok(ClusterIdentity::Secret(name.to_owned()));
        }
        match raw.to_ascii_lowercase().as_str() {
            "" | "buckle_jwt" | "buckle-jwt" | "jwt" => Ok(ClusterIdentity::BuckleJwt),
            "local" => Ok(ClusterIdentity::Local),
            "workload" => Ok(ClusterIdentity::Workload),
            other => Err(format!(
                "'{other}' is not a cluster identity; expected buckle_jwt, local, workload or secret://NAME"
            )),
        }
    }

    /// The secret a `secret://NAME` identity reads, if it is one.
    pub fn secret(&self) -> Option<&str> {
        match self {
            ClusterIdentity::Secret(name) => Some(name),
            _ => None,
        }
    }
}

impl std::fmt::Display for ClusterIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClusterIdentity::BuckleJwt => f.write_str("buckle_jwt"),
            ClusterIdentity::Local => f.write_str("local"),
            ClusterIdentity::Workload => f.write_str("workload"),
            ClusterIdentity::Secret(name) => write!(f, "secret://{name}"),
        }
    }
}

impl Serialize for ClusterIdentity {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for ClusterIdentity {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(d)?;
        ClusterIdentity::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// The part of a cluster a scoped target may touch (D12).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClusterScope {
    /// The namespaces the target owns. An object outside them (or one that
    /// belongs to no namespace) is refused on this target, and the cluster's
    /// own target refuses objects inside them.
    #[serde(default)]
    pub namespaces: Vec<String>,
}

impl ClusterScope {
    pub fn is_empty(&self) -> bool {
        self.namespaces.is_empty()
    }
}

/// The part of a cluster one target may touch, as an executor enforces it:
/// a scoped target stays inside its namespaces, and the cluster's own target
/// stays out of the namespaces handed to its scoped targets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bounds {
    /// A scoped target's namespaces; empty: the whole cluster.
    pub namespaces: Vec<String>,
    /// Namespaces that belong to the targets scoped to this cluster.
    pub excluded: Vec<String>,
}

impl Bounds {
    /// Whether the target is a scoped one.
    pub fn scoped(&self) -> bool {
        !self.namespaces.is_empty()
    }

    /// The namespace the target keeps its own bookkeeping in (its index):
    /// the first it owns, so a credential limited to its scope can write
    /// it; `default` for a whole cluster.
    pub fn home(&self) -> &str {
        self.namespaces.first().map_or("default", String::as_str)
    }

    /// Whether the target may hold objects in `namespace`.
    pub fn holds(&self, namespace: &str) -> bool {
        if self.scoped() {
            self.namespaces.iter().any(|n| n == namespace)
        } else {
            !self.excluded.iter().any(|n| n == namespace)
        }
    }

    /// Why `target` may not manage `what` in `namespace` (empty for an
    /// object that belongs to no namespace), when it may not.
    pub fn refusal(&self, target: &str, what: &str, namespace: &str) -> Option<String> {
        if namespace.is_empty() {
            return self.scoped().then(|| {
                format!(
                    "{what} is cluster-wide, and '{target}' is a scoped target (namespaces: {}); manage it from a workload on the cluster itself.",
                    self.namespaces.join(", ")
                )
            });
        }
        if self.holds(namespace) {
            return None;
        }
        Some(if self.scoped() {
            format!(
                "{what} is outside the scoped target '{target}' (namespaces: {}); place the workload on the target that owns '{namespace}'.",
                self.namespaces.join(", ")
            )
        } else {
            format!(
                "{what} is in the namespace '{namespace}', which belongs to a target scoped to '{target}'; place the workload on that target."
            )
        })
    }
}

/// A cluster target: an entry of `fleet.targets` whose driver is `nomad`,
/// `kubernetes` or one that a plugin brings. Clusters Buckle did not build may also be added through
/// `POST /api/v1/targets`; where both exist the repository wins on the
/// fields it sets.
#[derive(Debug, Clone)]
pub struct ClusterDecl {
    pub kind: ClusterKind,
    pub description: String,
    /// Operators may add to them through the API and the UI;
    /// `target.labels.*` selects on the result.
    pub labels: IndexMap<String, serde_yaml::Value>,
    /// Which plugin may speak for the cluster: a trust selector. `None`: no
    /// one may.
    pub served_by: Option<Filter>,
    /// What each placement on the cluster waits for; a host unit is waited
    /// for on the cluster's machines.
    pub needs: Vec<Need>,
    /// Hosts that are machines of the cluster beside those its driver
    /// lists, and the only ones that may drain or join their own node.
    pub hosts: Option<Filter>,
    /// The cluster's API as its plugin reaches it (`http://127.0.0.1:4646`,
    /// `https://10.0.0.1:6443`). Absent: the plugin's local default.
    pub api: Option<String>,
    /// Where people open the cluster's web UI, for the UI's links to each
    /// unit. Absent: `api`, when it is HTTP.
    pub ui: Option<String>,
    pub identity: ClusterIdentity,
    /// For a scoped target: the cluster (another target) it is a part of.
    pub cluster: Option<String>,
    pub scope: ClusterScope,
    /// How often its plugin reads it when nothing wakes it.
    pub watch: ClusterWatch,
    /// The node pools a host may join, read top to bottom: a `cluster.node`
    /// `join` is for the first entry the host matches. None declared: the
    /// scheduler's default pool.
    pub pools: Vec<ClusterPool>,
    /// What a rollout does with a host's node of this cluster around a run
    /// that disrupts the node's work: take it out of scheduling first, and
    /// hand it back once the host is healthy. Absent: nothing (`never`).
    pub maintenance: Option<NodeMaintenance>,
    /// The `spec` of an outside driver's target, as written.
    pub spec: Option<serde_json::Value>,
}

/// `maintenance` on a cluster: whether a rollout drains a host's node
/// before it applies a run that disrupts the node, and how long the node's
/// work gets to move. The cluster's steward drains and undrains the node,
/// as for a `cluster.node` task; the host holds no cluster credential.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeMaintenance {
    #[serde(default)]
    pub drain: DrainPolicy,
    /// How long the node's work gets to move before the scheduler stops
    /// it. Absent: the steward's default (one hour).
    #[serde(
        default,
        with = "humantime_serde",
        skip_serializing_if = "Option::is_none"
    )]
    pub deadline: Option<std::time::Duration>,
}

/// Which runs take a host's node out of scheduling first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DrainPolicy {
    /// None: the node keeps its work through every run.
    #[default]
    Never,
    /// Runs that reboot the host, or change a module marked
    /// `disrupts: node`.
    Disruptive,
    /// Every run that changes something on the host.
    Always,
}

impl DrainPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            DrainPolicy::Never => "never",
            DrainPolicy::Disruptive => "disruptive",
            DrainPolicy::Always => "always",
        }
    }

    /// Whether a run drains the node first: `changes` says whether it
    /// changes anything at all, `disruptions` why it disrupts the node
    /// (see [`crate::engine::maintenance`]).
    pub fn drains(self, changes: bool, disruptions: &[String]) -> bool {
        match self {
            DrainPolicy::Never => false,
            DrainPolicy::Disruptive => changes && !disruptions.is_empty(),
            DrainPolicy::Always => changes,
        }
    }
}

impl std::fmt::Display for DrainPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One entry of a cluster's `pools`: a pool's name, or a name with the
/// `when` choosing its hosts. `when` is a trust selector (it reads only
/// `target.id`, verified tags and reserved labels); without one the entry
/// matches every node.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "PoolRepr", into = "PoolRepr")]
pub struct ClusterPool {
    pub name: String,
    pub when: Option<Filter>,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum PoolRepr {
    Name(String),
    Entry(PoolEntry),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolEntry {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    when: Option<Filter>,
}

impl From<PoolRepr> for ClusterPool {
    fn from(repr: PoolRepr) -> Self {
        match repr {
            PoolRepr::Name(name) => Self { name, when: None },
            PoolRepr::Entry(PoolEntry { name, when }) => Self { name, when },
        }
    }
}

impl From<ClusterPool> for PoolRepr {
    fn from(pool: ClusterPool) -> Self {
        match pool.when {
            None => PoolRepr::Name(pool.name),
            when => PoolRepr::Entry(PoolEntry {
                name: pool.name,
                when,
            }),
        }
    }
}

/// The node pool a host joins a cluster in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolChoice<'a> {
    /// The cluster declares no pools: the scheduler's default one.
    Default,
    Named(&'a str),
    /// Pools are declared and the host matches none of them.
    Refused,
}

/// How often a cluster's steward (the agent leasing it) reads the cluster
/// unprompted: health every `health` when no change woke it (Nomad's
/// blocking queries and Kubernetes' watch do between), and the applied
/// revision re-planned for drift every `drift`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClusterWatch {
    #[serde(default = "ClusterWatch::default_health", with = "humantime_serde")]
    pub health: std::time::Duration,
    #[serde(default = "ClusterWatch::default_drift", with = "humantime_serde")]
    pub drift: std::time::Duration,
}

impl ClusterWatch {
    fn default_health() -> std::time::Duration {
        std::time::Duration::from_secs(60)
    }

    fn default_drift() -> std::time::Duration {
        std::time::Duration::from_secs(10 * 60)
    }

    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl Default for ClusterWatch {
    fn default() -> Self {
        Self {
            health: Self::default_health(),
            drift: Self::default_drift(),
        }
    }
}

impl ClusterDecl {
    /// The pool the host behind `plugin` joins the cluster in: the
    /// first entry of `pools` it matches.
    pub fn pool(&self, plugin: &crate::selectors::PluginIdentity) -> PoolChoice<'_> {
        if self.pools.is_empty() {
            return PoolChoice::Default;
        }
        self.pools
            .iter()
            .find(|p| p.when.as_ref().is_none_or(|f| plugin.matches(f)))
            .map_or(PoolChoice::Refused, |p| PoolChoice::Named(&p.name))
    }

    /// How a rollout drains this cluster's nodes, when it drains them at
    /// all: a cluster with `hosts` of its own (not a scoped target) whose
    /// `maintenance.drain` is not `never`.
    pub fn drains(&self) -> Option<&NodeMaintenance> {
        self.maintenance.as_ref().filter(|m| {
            m.drain != DrainPolicy::Never && self.cluster.is_none() && self.hosts.is_some()
        })
    }

    /// The labels as text, the way host labels travel (`true`, `3`, `home`).
    pub fn text_labels(&self) -> std::collections::BTreeMap<String, String> {
        self.labels
            .iter()
            .map(|(k, v)| (k.clone(), yaml_scalar_text(v)))
            .collect()
    }
}

/// A YAML scalar as the text an operator would have typed for a host label.
pub fn yaml_scalar_text(value: &serde_yaml::Value) -> String {
    match value {
        serde_yaml::Value::String(s) => s.clone(),
        serde_yaml::Value::Bool(b) => b.to_string(),
        serde_yaml::Value::Number(n) => n.to_string(),
        serde_yaml::Value::Null => String::new(),
        other => serde_yaml::to_string(other)
            .map(|s| s.trim().to_owned())
            .unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case::scoped_inside(&["edge", "public"], &[], "edge", true)]
    #[case::scoped_outside(&["edge", "public"], &[], "default", false)]
    #[case::scoped_cluster_wide(&["edge"], &[], "", false)]
    #[case::cluster_free(&[], &["edge"], "default", true)]
    #[case::cluster_in_a_scope(&[], &["edge"], "edge", false)]
    #[case::cluster_wide_on_the_cluster(&[], &["edge"], "", true)]
    #[case::unbounded(&[], &[], "anything", true)]
    fn a_target_manages_only_what_its_bounds_hold(
        #[case] namespaces: &[&str],
        #[case] excluded: &[&str],
        #[case] namespace: &str,
        #[case] allowed: bool,
    ) {
        let owned = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect();
        let bounds = Bounds {
            namespaces: owned(namespaces),
            excluded: owned(excluded),
        };
        let refusal = bounds.refusal("t", "job x", namespace);
        assert_eq!(refusal.is_none(), allowed, "{refusal:?}");
    }

    #[test]
    fn a_scoped_target_keeps_its_bookkeeping_in_its_own_namespace() {
        let scoped = Bounds {
            namespaces: vec!["edge".into(), "public".into()],
            excluded: Vec::new(),
        };
        assert_eq!(scoped.home(), "edge");
        assert_eq!(Bounds::default().home(), "default");
    }
    use rstest::rstest;

    #[rstest]
    #[case("buckle_jwt", ClusterIdentity::BuckleJwt)]
    #[case("", ClusterIdentity::BuckleJwt)]
    #[case("Local", ClusterIdentity::Local)]
    #[case("workload", ClusterIdentity::Workload)]
    #[case("secret://nomad/home/token", ClusterIdentity::Secret("nomad/home/token".into()))]
    fn identities_parse_from_their_written_form(
        #[case] raw: &str,
        #[case] expected: ClusterIdentity,
    ) {
        assert_eq!(ClusterIdentity::parse(raw).unwrap(), expected);
        let yaml = serde_yaml::to_string(&expected).unwrap();
        let again: ClusterIdentity = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(again, expected);
    }

    #[rstest]
    #[case("secret://")]
    #[case("password")]
    fn bad_identities_are_rejected(#[case] raw: &str) {
        assert!(ClusterIdentity::parse(raw).is_err());
    }

    /// The one target `yaml` declares, and what else it needs to be there.
    fn target(yaml: &str) -> crate::Result<ClusterDecl> {
        let fleet = crate::model::FleetConfig::parse(&format!(
            "version: 3\nfleet:\n  targets:\n    lab: {{ driver: kubernetes, served_by: 'plugin.host == \"pi\"', hosts: 'true', needs: [host/k3s], spec: {{ api: 'https://lab', identity: local }} }}\n    t: {yaml}\n"
        ))?;
        Ok(fleet.fleet.clusters["t"].clone())
    }

    #[test]
    fn a_declaration_parses() {
        let decl = target(
            "{ driver: nomad, labels: { cluster: home, canary: true, rank: 3 }, hosts: 'target.groups contains \"nomad-clients\"', spec: { api: 'http://127.0.0.1:4646' } }",
        )
        .unwrap();
        assert_eq!(decl.kind, ClusterKind::Nomad);
        assert_eq!(decl.identity, ClusterIdentity::BuckleJwt);
        assert!(decl.served_by.is_none() && decl.hosts.is_some());
        let labels = decl.text_labels();
        assert_eq!(labels["cluster"], "home");
        assert_eq!(labels["canary"], "true");
        assert_eq!(labels["rank"], "3");
    }

    #[test]
    fn a_scoped_target_takes_what_it_leaves_out_from_its_cluster() {
        let decl =
            target("{ driver: kubernetes, spec: { cluster: lab, namespaces: [team-a] } }").unwrap();
        assert_eq!(decl.cluster.as_deref(), Some("lab"));
        assert_eq!(decl.scope.namespaces, vec!["team-a"]);
        assert_eq!(decl.api.as_deref(), Some("https://lab"));
        assert_eq!(decl.identity, ClusterIdentity::Local);
        assert!(decl.served_by.is_some() && decl.hosts.is_some());
        assert_eq!(decl.needs.len(), 1);
    }

    #[rstest]
    #[case::unknown_key("{ driver: nomad, token: abc }", "unknown field")]
    #[case::unknown_spec_key("{ driver: nomad, spec: { nodes: 'true' } }", "unknown field")]
    #[case::unknown_driver("{ driver: swarm }", "set `served_by` to the plugin")]
    #[case::bad_driver("{ driver: Swarm_1 }", "cannot name a driver")]
    #[case::hosts_of_an_outside_driver(
        "{ driver: swarm, served_by: 'true', hosts: 'true' }",
        "has no use for"
    )]
    #[case::a_host("{ driver: host }", "hosts join by enrolling")]
    #[case::hosts_of_terraform("{ driver: terraform, hosts: 'true' }", "no machines of its own")]
    #[case::unknown_policy(
        "{ driver: nomad, spec: { maintenance: { drain: sometimes } } }",
        "unknown variant"
    )]
    #[case::unknown_maintenance_key(
        "{ driver: nomad, spec: { maintenance: { drain: always, grace: 1m } } }",
        "unknown field"
    )]
    fn bad_targets_are_refused(#[case] yaml: &str, #[case] why: &str) {
        let err = target(yaml).expect_err(yaml).to_string();
        assert!(err.contains(why), "{err}");
    }

    #[rstest]
    #[case::disruptive("'true'", "{ drain: disruptive, deadline: 10m }", Some((DrainPolicy::Disruptive, Some(600))))]
    #[case::always("'true'", "{ drain: always }", Some((DrainPolicy::Always, None)))]
    // Written but `never`: today's behaviour, nothing is drained.
    #[case::never("'true'", "{ drain: never }", None)]
    #[case::only_a_deadline("'true'", "{ deadline: 5m }", None)]
    #[case::no_hosts("~", "{ drain: always }", None)]
    #[case::no_maintenance("'true'", "~", None)]
    fn maintenance_says_which_runs_drain_the_node(
        #[case] hosts: &str,
        #[case] maintenance: &str,
        #[case] drains: Option<(DrainPolicy, Option<u64>)>,
    ) {
        let decl = target(&format!(
            "{{ driver: nomad, hosts: {hosts}, spec: {{ maintenance: {maintenance} }} }}"
        ))
        .unwrap();
        assert_eq!(
            decl.drains()
                .map(|m| (m.drain, m.deadline.map(|d| d.as_secs()))),
            drains
        );
    }
}
