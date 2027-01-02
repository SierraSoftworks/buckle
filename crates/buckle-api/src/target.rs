//! Targets: what a revision is applied to. A host is a target with an agent;
//! a cluster is a virtual target (a Nomad or Kubernetes API) that hosts speak
//! for, and so is a Terraform stack (see [`crate::stack`]). All share the
//! `/api/v1/targets` routes and the `HostSummary` row; `kind` says which is
//! which. A rollout moves a cluster one workload placement (workload ×
//! cluster) at a time: those rows carry the `workload` kind and name the
//! workload beside the cluster.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// What kind of thing a target is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    #[default]
    Host,
    Cluster,
    /// One workload on one cluster: a rollout row, never a stored target.
    Workload,
    /// A Terraform stack (`stack:NAME`), run by a host its runner selects.
    Stack,
}

impl TargetKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TargetKind::Host => "host",
            TargetKind::Cluster => "cluster",
            TargetKind::Workload => "workload",
            TargetKind::Stack => "stack",
        }
    }

    /// Whether the target lives on a cluster (a cluster, or a placement on
    /// one).
    pub fn on_cluster(self) -> bool {
        matches!(self, TargetKind::Cluster | TargetKind::Workload)
    }

    /// Whether the target has no agent of its own, so a host's speaks for
    /// it: a cluster's steward, or the runner of a stack.
    pub fn is_executed(self) -> bool {
        self != TargetKind::Host
    }
}

impl std::fmt::Display for TargetKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for TargetKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "host" => Ok(TargetKind::Host),
            "cluster" => Ok(TargetKind::Cluster),
            "workload" => Ok(TargetKind::Workload),
            "stack" => Ok(TargetKind::Stack),
            other => Err(format!(
                "'{other}' is not a target kind (host, cluster, workload, stack)"
            )),
        }
    }
}

/// How a list of target names writes a workload placement: `cluster/workload`
/// (neither a target id nor a workload name contains `/`). A host is its id.
pub fn placement_key(target: &str, workload: Option<&str>) -> String {
    match workload {
        Some(w) if !w.is_empty() => format!("{target}/{w}"),
        _ => target.to_owned(),
    }
}

/// The target and workload a [`placement_key`] names.
pub fn split_placement_key(key: &str) -> (&str, Option<&str>) {
    match key.split_once('/') {
        Some((target, workload)) if !workload.is_empty() => (target, Some(workload)),
        _ => (key, None),
    }
}

/// The driver of a target that is not a host and takes each unit by itself.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum ClusterKind {
    Nomad,
    Kubernetes,
    /// One that a plugin outside Buckle brings, by its name.
    Outside(String),
}

impl From<String> for ClusterKind {
    fn from(name: String) -> Self {
        match name.as_str() {
            "nomad" => ClusterKind::Nomad,
            "kubernetes" => ClusterKind::Kubernetes,
            _ => ClusterKind::Outside(name),
        }
    }
}

impl From<ClusterKind> for String {
    fn from(kind: ClusterKind) -> Self {
        match kind {
            ClusterKind::Outside(name) => name,
            known => known.as_str().to_owned(),
        }
    }
}

impl ClusterKind {
    pub fn as_str(&self) -> &str {
        match self {
            ClusterKind::Nomad => "nomad",
            ClusterKind::Kubernetes => "kubernetes",
            ClusterKind::Outside(name) => name,
        }
    }
}

impl std::fmt::Display for ClusterKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The part of a cluster a scoped target may touch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterScope {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub namespaces: Vec<String>,
}

impl ClusterScope {
    pub fn is_empty(&self) -> bool {
        self.namespaces.is_empty()
    }
}

/// What makes a target a cluster: the same fields as a `fleet.targets`
/// entry in `buckle.yaml`, so a declared cluster and one created through
/// `POST /api/v1/targets` are described alike. Selectors are selector text
/// over `target.*`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterSpec {
    pub kind: ClusterKind,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// The cluster's API as an executor reaches it. Absent: the executor's
    /// local default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<String>,
    /// Where people open the cluster's own web UI (Nomad's `/ui`), for the
    /// links beside each workload. Absent: `api`, when it is an HTTP URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui: Option<String>,
    /// Which hosts are members of the cluster (`hosts` in buckle.yaml).
    #[serde(default, alias = "hosts", skip_serializing_if = "Option::is_none")]
    pub nodes: Option<String>,
    /// Which plugins may speak for the cluster, a selector over `plugin.*`.
    /// Absent: only one inside it, by `trust` (`served_by` in buckle.yaml).
    #[serde(default, alias = "served_by", skip_serializing_if = "Option::is_none")]
    pub executors: Option<String>,
    /// How an executor authenticates: `buckle_jwt` (default), `local`,
    /// `workload` or `secret://NAME`.
    #[serde(default = "ClusterSpec::default_identity")]
    pub identity: String,
    /// For a scoped target: the cluster it is a part of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster: Option<String>,
    #[serde(default, skip_serializing_if = "ClusterScope::is_empty")]
    pub scope: ClusterScope,
    /// How executors running inside the cluster prove they speak for it
    /// (`agents.auth: workload_identity`). Absent: none may.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust: Option<Box<ClusterTrust>>,
    /// How often the cluster's steward reads it unprompted. Absent: the
    /// defaults (health every 60s, drift every 10m).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch: Option<ClusterWatch>,
}

/// How often a cluster's steward reads it when nothing wakes it, in
/// seconds: health (the read covering a dropped long poll) and drift (the
/// applied revision re-planned).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterWatch {
    pub health_seconds: u64,
    pub drift_seconds: u64,
}

/// Which workload identities the server accepts as the cluster's in-cluster
/// executor: tokens signed by one of the cluster's keys, for `buckle`, naming
/// one of `subjects`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterTrust {
    /// Where the server reads the cluster's signing keys (Nomad:
    /// `/.well-known/jwks.json`, Kubernetes: `/openid/v1/jwks`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jwks_url: Option<String>,
    /// The key set itself (JWKS JSON), for a cluster the server cannot reach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keys: Option<String>,
    /// The `iss` the tokens must carry; absent: any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    /// Who may speak for the cluster: `namespace/job` for Nomad, the `sub`
    /// for Kubernetes. Empty: the kind's default executor.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subjects: Vec<String>,
}

impl ClusterTrust {
    /// The subjects a token may name, with the kind's default.
    pub fn subjects(&self, kind: &ClusterKind) -> Vec<String> {
        if !self.subjects.is_empty() {
            return self.subjects.clone();
        }
        vec![match kind {
            ClusterKind::Nomad => "default/buckle-executor".to_owned(),
            ClusterKind::Kubernetes => {
                "system:serviceaccount:buckle-system:buckle-executor".to_owned()
            }
            ClusterKind::Outside(_) => return Vec::new(),
        }]
    }
}

/// What an operator runs to put an executor inside a cluster
/// (`GET /api/v1/targets/{id}/executor`): the job, the ACL policy it runs
/// under, the commands that install both, and the `trust` the cluster
/// needs so the server accepts the executor's workload identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutorSpec {
    pub target: String,
    /// The executor's host id.
    pub host_id: String,
    /// The job file name and contents (`buckle-executor.nomad.hcl`).
    pub job_file: String,
    pub job: String,
    /// The ACL policy file name and contents.
    pub policy_file: String,
    pub policy: String,
    /// Shell commands, in order, run with a management token.
    pub commands: Vec<String>,
    /// The `trust` to give the cluster (merged into its spec by the UI).
    pub trust: ClusterTrust,
    /// What the operator should know first (server settings, gaps).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

impl ClusterSpec {
    pub fn default_identity() -> String {
        "buckle_jwt".to_owned()
    }

    /// The base URL of the cluster's web UI: `ui`, else an HTTP `api`.
    pub fn ui_base(&self) -> Option<&str> {
        self.ui
            .as_deref()
            .or(self
                .api
                .as_deref()
                .filter(|a| a.starts_with("http://") || a.starts_with("https://")))
            .map(|u| u.trim_end_matches('/'))
    }

    /// Where the cluster's UI shows a job (`namespace/name`), when it has
    /// a UI Buckle knows of and the scheduler is one it links into.
    pub fn job_url(&self, job: &str) -> Option<String> {
        let base = self.ui_base()?;
        match self.kind {
            ClusterKind::Nomad => {
                let (ns, name) = job.split_once('/').unwrap_or(("default", job));
                let base = base.strip_suffix("/ui").unwrap_or(base);
                Some(format!("{base}/ui/jobs/{name}@{ns}"))
            }
            ClusterKind::Kubernetes | ClusterKind::Outside(_) => None,
        }
    }
}

/// A plugin or agent that serves nothing now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Away {
    pub name: String,
    /// Since when it is offline. Absent: it is connected, but paused or still
    /// to be approved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<chrono::DateTime<chrono::Utc>>,
}

/// How a cluster target stands now, beside its spec in the summary row:
/// who speaks for it and how its workloads fare. Filled by the server when
/// it lists the target.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterStatus {
    /// The host that last spoke for the cluster (applied or planned it):
    /// its steward while it has one. Kept for older clients; see `steward`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor: Option<String>,
    /// The host agent holding the cluster's lease: it watches the cluster
    /// and runs its placements and actions. `None`: no connected host may
    /// speak for the cluster.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steward: Option<String>,
    /// The plugin or agent that served it, or would, while that is offline and
    /// no other does: what the cluster said before says nothing about now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub away: Option<Away>,
    /// The agent that would serve it, were its version not too old for this
    /// server to give it work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outdated_agent: Option<String>,
    /// Whether the cluster's API answers its steward, as last reported;
    /// `None` until a steward reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reachable: Option<bool>,
    /// Why the cluster is unreachable, when it is, or what of it could not be
    /// read although it answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reachable_error: Option<String>,
    /// Why it cannot take work yet, when it answers and cannot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<String>,
    /// Whether that lasts until somebody does something about it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub needs_someone: bool,
    /// The machines that it runs on, as its driver lists them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub machines: Vec<Machine>,
    /// When the steward last read the cluster's health (its watch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watched_at: Option<chrono::DateTime<chrono::Utc>>,
    /// How many workloads the reference revision selects for the cluster.
    #[serde(default)]
    pub workloads: u32,
    /// Workloads with a required check failing now.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failing: Vec<String>,
    /// Workloads the cluster's run in progress is applying.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deploying: Vec<Deploying>,
}

/// A machine that a cluster runs on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Machine {
    pub name: String,
    /// Whether the cluster can place work on it now.
    #[serde(default)]
    pub available: bool,
    /// The host that it is, when Buckle has an agent there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// The hosts that it may be, when its name fits more than one, or fits
    /// one that another of the machines is called as well: it is then linked
    /// to neither.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unclear: Vec<String>,
}

/// A workload being applied, with its latest progress (`deploying: server
/// 1/2 healthy`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deploying {
    pub workload: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<String>,
}

/// One workload a cluster runs, as the cluster page lists it: what the
/// revision declares, beside the applied resources, health and runs the
/// detail already carries by module name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkloadView {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// `needs` as written (`nomad/postgresql`, `host/nomad`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
    /// The kinds of its resources, in order (`job`, `volume`, `secret`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resources: Vec<String>,
    /// What removing it does: `stop`, `purge` or `keep`.
    #[serde(default)]
    pub removal: String,
}

/// The cluster half of a target's summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterInfo {
    #[serde(flatten)]
    pub spec: ClusterSpec,
    /// Whether `buckle.yaml` declares the cluster (its spec and seed labels
    /// follow the repository) or an operator created it through the API.
    #[serde(default)]
    pub declared: bool,
}

/// `POST /api/v1/targets`: creates a target that has no agent to register
/// it. Only clusters can be created this way; hosts register themselves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateTarget {
    pub id: String,
    #[serde(default)]
    pub kind: TargetKind,
    /// Required when `kind` is `cluster`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster: Option<ClusterSpec>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notes: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_cluster_spec_defaults_its_identity_and_scope() {
        let spec: ClusterSpec = serde_json::from_value(json!({
            "kind": "nomad", "executors": "plugin.host == \"nas\""
        }))
        .unwrap();
        assert_eq!(spec.identity, "buckle_jwt");
        assert!(spec.scope.is_empty());
        assert_eq!(spec.executors.as_deref(), Some("plugin.host == \"nas\""));
        let text = serde_json::to_value(&spec).unwrap();
        assert_eq!(text.get("scope"), None);
        assert_eq!(text["identity"], "buckle_jwt");
    }

    #[test]
    fn target_kinds_are_snake_case_and_default_to_host() {
        assert_eq!(
            serde_json::to_string(&TargetKind::Cluster).unwrap(),
            "\"cluster\""
        );
        assert_eq!(TargetKind::default(), TargetKind::Host);
        assert_eq!("cluster".parse::<TargetKind>(), Ok(TargetKind::Cluster));
        assert_eq!("workload".parse::<TargetKind>(), Ok(TargetKind::Workload));
        assert!(TargetKind::Workload.on_cluster());
        assert!("pod".parse::<TargetKind>().is_err());
        let create: CreateTarget = serde_json::from_value(json!({ "id": "home-nomad" })).unwrap();
        assert_eq!(create.kind, TargetKind::Host);
        assert_eq!(create.cluster, None);
    }

    #[test]
    fn placement_keys_round_trip() {
        assert_eq!(
            placement_key("home-nomad", Some("grafana")),
            "home-nomad/grafana"
        );
        assert_eq!(placement_key("pi-1", None), "pi-1");
        assert_eq!(placement_key("pi-1", Some("")), "pi-1");
        assert_eq!(
            split_placement_key("home-nomad/grafana"),
            ("home-nomad", Some("grafana"))
        );
        assert_eq!(split_placement_key("pi-1"), ("pi-1", None));
    }
}
