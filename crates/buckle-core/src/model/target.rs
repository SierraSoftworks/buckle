//! `fleet.targets` in `buckle.yaml`: the systems a driver reaches, and
//! `fleet.issuers`: whose tokens a plugin may prove itself with. Hosts are
//! targets too, but join by enrolling and are not written here.

use super::{
    ClusterDecl, ClusterIdentity, ClusterPool, ClusterScope, ClusterWatch, Driver, Need,
    NodeMaintenance, RunnerDecl,
};
use crate::Filter;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

/// One entry of `fleet.targets` as written: Buckle's keys, the same for
/// every driver, and the driver's own under `spec`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TargetDecl {
    driver: String,
    #[serde(default)]
    description: String,
    /// Read as `target.labels.*`.
    #[serde(default)]
    labels: IndexMap<String, serde_yaml::Value>,
    /// Which plugin may plan and apply here: a trust selector over
    /// `plugin.*`.
    #[serde(default)]
    served_by: Option<Filter>,
    /// What each of its placements waits for. A host unit is waited for on
    /// the target's own machines.
    #[serde(default)]
    needs: Vec<Need>,
    /// Hosts that belong to it beside those its driver lists, and the only
    /// ones that may drain or join their own node.
    #[serde(default)]
    hosts: Option<Filter>,
    #[serde(default)]
    spec: serde_yaml::Value,
}

/// `spec` of a `nomad` or `kubernetes` target.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct ClusterTargetSpec {
    api: Option<String>,
    ui: Option<String>,
    identity: Option<ClusterIdentity>,
    cluster: Option<String>,
    namespaces: Vec<String>,
    watch: Option<ClusterWatch>,
    pools: Vec<ClusterPool>,
    maintenance: Option<NodeMaintenance>,
}

/// `spec` of a `terraform` target.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct TerraformTargetSpec {
    parallel: u32,
    env: IndexMap<String, String>,
}

impl Default for TerraformTargetSpec {
    fn default() -> Self {
        Self {
            parallel: 1,
            env: IndexMap::new(),
        }
    }
}

/// One entry of `fleet.issuers`: a system whose signed tokens say who a
/// plugin is (a cluster's workload identities, say).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssuerDecl {
    /// Where the server reads its signing keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jwks: Option<String>,
    /// The key set itself (a JWKS document, as a mapping or JSON text), for
    /// an issuer the server cannot reach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keys: Option<serde_json::Value>,
    /// The `iss` its tokens must carry; absent: any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
}

impl IssuerDecl {
    /// The pinned key set as JSON text.
    pub fn keys_json(&self) -> Option<String> {
        self.keys.as_ref().map(|k| match k {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        })
    }

    /// Why this issuer cannot be used, if it cannot.
    pub fn problem(&self) -> Option<String> {
        keys_problem(self.jwks.as_deref(), self.keys_json().as_deref())
    }
}

/// Why keys given as the URL `jwks` or the document `keys` cannot be used,
/// if they cannot.
pub fn keys_problem(jwks: Option<&str>, keys: Option<&str>) -> Option<String> {
    if jwks.is_none() && keys.is_none() {
        return Some(
            "needs `jwks` (the URL of its signing keys) or `keys` (the keys themselves)".to_owned(),
        );
    }
    if let Some(url) = jwks
        && !(url.starts_with("https://") || url.starts_with("http://"))
    {
        return Some(format!(
            "gives '{url}' as `jwks`, which is not an http(s) URL"
        ));
    }
    if let Some(keys) = keys {
        let parsed: Option<serde_json::Value> = serde_json::from_str(keys).ok();
        let any = parsed
            .as_ref()
            .and_then(|v| v.get("keys")?.as_array())
            .is_some_and(|k| !k.is_empty());
        if !any {
            return Some(
                "gives `keys` that are not a JWKS document: `{ keys: [ ... ] }` with at least one key"
                    .to_owned(),
            );
        }
    }
    None
}

/// What `fleet.targets` declares, by the model each driver works with.
#[derive(Debug, Default)]
pub(super) struct Targets {
    pub clusters: IndexMap<String, ClusterDecl>,
    pub runners: IndexMap<String, RunnerDecl>,
}

/// Sorts the targets by driver. A scoped target takes what it leaves out
/// from the cluster it is a part of.
/// What became of a key that 2.x wrote under `fleet`, a cluster, a runner, a
/// secret or an identity.
pub(super) fn moved_key(key: &str) -> Option<&'static str> {
    Some(match key {
        "clusters" | "runners" => "is now part of `fleet.targets`, each with its `driver`",
        "stacks" | "state_key" => "is now `fleet.state.key`",
        "kind" => "is now `driver`",
        "executors" => "is now `served_by`, over `plugin.*`",
        "nodes" => "is now `hosts`",
        "hosts" => "is now `allow`, over `plugin.*`",
        "trust" => "is now an entry of `fleet.issuers`, named in `served_by`",
        "api" | "ui" | "identity" | "cluster" | "namespaces" | "watch" | "pools"
        | "maintenance" | "parallel" | "env" => "goes under `spec`",
        _ => return None,
    })
}

/// What to do with `key`, which a target of `driver` does not take beside
/// `driver`: [`moved_key`], unless it belongs under the `spec` of another
/// driver's targets, where this one's would refuse it too.
pub(super) fn moved_target_key(key: &str, driver: Option<&str>) -> Option<String> {
    let takes: &[&str] = match key {
        "api" | "ui" | "identity" | "cluster" | "namespaces" | "watch" | "pools"
        | "maintenance" => &["nomad", "kubernetes"],
        "parallel" | "env" => &["terraform"],
        _ => &[],
    };
    let Some(driver) = driver.filter(|d| !takes.is_empty() && !takes.contains(d)) else {
        return moved_key(key).map(str::to_owned);
    };
    let of = takes
        .iter()
        .map(|d| format!("`{d}`"))
        .collect::<Vec<_>>()
        .join(" and ");
    Some(match key {
        "watch" => format!(
            "is only for {of} targets; a unit's `drift.every` says how often one of `{driver}` is compared"
        ),
        _ => format!(
            "is only for {of} targets; what a `{driver}` target takes goes under `spec`, as its plugin says"
        ),
    })
}

/// Why `name` cannot be a target's: ids, paths and addresses hold it.
fn name_problem(name: &str) -> Option<&'static str> {
    let valid = name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    (!valid).then_some("cannot name a target; use letters, digits, '-', '_' and '.', starting with a letter or digit")
}

pub(super) fn sort(targets: IndexMap<String, TargetDecl>) -> crate::Result<Targets> {
    let fail = |name: &str, why: String| {
        crate::error::user(
            format!("buckle.yaml fleet.targets.{name} {why}."),
            &["Fix the target and run `buckle validate` again."],
        )
    };
    let mut out = Targets::default();
    let mut specs: IndexMap<String, (ClusterDecl, bool, bool)> = IndexMap::new();
    for (name, decl) in targets {
        if let Some(problem) = name_problem(&name) {
            return Err(fail(&name, problem.to_owned()));
        }
        if let Some((key, _)) = decl
            .labels
            .iter()
            .find(|(_, v)| !(v.is_string() || v.is_bool() || v.is_number()))
        {
            return Err(fail(
                &name,
                format!("has the label '{key}', which is not a string, number or boolean"),
            ));
        }
        let driver: Driver = decl
            .driver
            .parse()
            .map_err(|e| fail(&name, format!("is for an unknown driver: {e}")))?;
        let spec = match decl.spec {
            serde_yaml::Value::Null => serde_yaml::Value::Mapping(Default::default()),
            spec => spec,
        };
        let invalid =
            |e: serde_yaml::Error| fail(&name, format!("has a `spec` that is not valid: {e}"));
        match driver {
            Driver::Host => {
                return Err(fail(
                    &name,
                    "is a host, and hosts join by enrolling: remove it, and label the host instead"
                        .into(),
                ));
            }
            Driver::Terraform => {
                let spec: TerraformTargetSpec = serde_yaml::from_value(spec).map_err(invalid)?;
                if decl.hosts.is_some() {
                    return Err(fail(
                        &name,
                        "sets `hosts`, but a terraform target has no machines of its own; `served_by` says where it runs".into(),
                    ));
                }
                out.runners.insert(
                    name.clone(),
                    RunnerDecl {
                        description: decl.description,
                        labels: decl.labels,
                        served_by: decl.served_by,
                        needs: decl.needs,
                        parallel: spec.parallel,
                        env: spec.env,
                    },
                );
            }
            Driver::Nomad | Driver::Kubernetes => {
                let spec: ClusterTargetSpec = serde_yaml::from_value(spec).map_err(invalid)?;
                let written = (spec.identity.is_some(), spec.watch.is_some());
                let cluster = ClusterDecl {
                    kind: driver.cluster().unwrap_or(super::ClusterKind::Nomad),
                    description: decl.description,
                    labels: decl.labels,
                    served_by: decl.served_by,
                    needs: decl.needs,
                    hosts: decl.hosts,
                    api: spec.api,
                    ui: spec.ui,
                    identity: spec.identity.unwrap_or_default(),
                    cluster: spec.cluster,
                    scope: ClusterScope {
                        namespaces: spec.namespaces,
                    },
                    watch: spec.watch.unwrap_or_default(),
                    pools: spec.pools,
                    maintenance: spec.maintenance,
                    spec: None,
                };
                specs.insert(name, (cluster, written.0, written.1));
            }
            Driver::Outside(outside) => {
                if !spec.is_mapping() {
                    return Err(fail(
                        &name,
                        "has a `spec` that is not a set of keys and values".into(),
                    ));
                }
                if decl.hosts.is_some() {
                    return Err(fail(
                        &name,
                        format!("sets `hosts`, which the {driver} driver has no use for"),
                    ));
                }
                // The likeliest reason for a name that nobody knows is a typo.
                if decl.served_by.is_none() {
                    return Err(fail(
                        &name,
                        format!(
                            "has the driver `{driver}`, which does not come with Buckle ({} do); set `served_by` to the plugin that brings it",
                            Driver::names()
                        ),
                    ));
                }
                let target = ClusterDecl {
                    kind: super::ClusterKind::Outside(outside),
                    description: decl.description,
                    labels: decl.labels,
                    served_by: decl.served_by,
                    needs: decl.needs,
                    hosts: None,
                    api: None,
                    ui: None,
                    identity: Default::default(),
                    cluster: None,
                    scope: Default::default(),
                    watch: Default::default(),
                    pools: Vec::new(),
                    maintenance: None,
                    spec: Some(crate::engine::yaml_to_json(&spec)),
                };
                out.clusters.insert(name, target);
            }
        }
    }
    let parents: IndexMap<String, ClusterDecl> = specs
        .iter()
        .filter(|(_, (c, ..))| c.cluster.is_none())
        .map(|(n, (c, ..))| (n.clone(), c.clone()))
        .collect();
    for (name, (mut decl, identity, watch)) in specs {
        if let Some(parent) = decl.cluster.as_ref().and_then(|p| parents.get(p)) {
            decl.api = decl.api.or_else(|| parent.api.clone());
            decl.ui = decl.ui.or_else(|| parent.ui.clone());
            decl.hosts = decl.hosts.or_else(|| parent.hosts.clone());
            decl.served_by = decl.served_by.or_else(|| parent.served_by.clone());
            if decl.needs.is_empty() {
                decl.needs = parent.needs.clone();
            }
            if !identity {
                decl.identity = parent.identity.clone();
            }
            if !watch {
                decl.watch = parent.watch;
            }
        }
        out.clusters.insert(name, decl);
    }
    Ok(out)
}
