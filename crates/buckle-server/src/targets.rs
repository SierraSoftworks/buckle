//! Cluster targets on the server: the clusters `buckle.yaml` declares are
//! kept as rows beside the hosts (so status, labels, notes, health and drift
//! work for them too), with the repository's spec and seed labels winning
//! over the row's whenever the reference revision is read. Operators create
//! further clusters through `POST /api/v1/targets`. Terraform stacks have
//! rows of their own as well, which only the repository creates.

use crate::store::{Db, HostRecord, NewCluster};
use buckle_api::{ClusterInfo, ClusterSpec, HostStatus, StackInfo, StackRemoval, TargetKind};
use buckle_core::Filter;
use buckle_core::engine::{LoadedStack, Revision};
use buckle_core::model::{ClusterDecl, ClusterIdentity, FleetConfig};
use buckle_core::selectors::{SelectorUse, selector_problems};
use chrono::{DateTime, Utc};
use std::collections::BTreeMap;
use std::sync::Arc;

/// The API's view of a cluster target that `buckle.yaml` declares. Whose
/// tokens it accepts is in `fleet.issuers`, so it has no `trust` of its own.
pub fn spec_from_decl(decl: &ClusterDecl) -> ClusterSpec {
    ClusterSpec {
        kind: api_kind(decl.kind),
        description: decl.description.clone(),
        api: decl.api.clone(),
        ui: decl.ui.clone(),
        nodes: decl.hosts.as_ref().map(|f| f.raw().to_owned()),
        executors: decl.served_by.as_ref().map(|f| f.raw().to_owned()),
        identity: decl.identity.to_string(),
        cluster: decl.cluster.clone(),
        scope: buckle_api::ClusterScope {
            namespaces: decl.scope.namespaces.clone(),
        },
        trust: None,
        watch: (!decl.watch.is_default()).then_some(buckle_api::ClusterWatch {
            health_seconds: decl.watch.health.as_secs(),
            drift_seconds: decl.watch.drift.as_secs(),
        }),
    }
}

pub fn api_kind(kind: buckle_core::model::ClusterKind) -> buckle_api::ClusterKind {
    match kind {
        buckle_core::model::ClusterKind::Nomad => buckle_api::ClusterKind::Nomad,
        buckle_core::model::ClusterKind::Kubernetes => buckle_api::ClusterKind::Kubernetes,
    }
}

pub fn core_kind(kind: buckle_api::ClusterKind) -> buckle_core::model::ClusterKind {
    match kind {
        buckle_api::ClusterKind::Nomad => buckle_core::model::ClusterKind::Nomad,
        buckle_api::ClusterKind::Kubernetes => buckle_core::model::ClusterKind::Kubernetes,
    }
}

/// Why a cluster spec cannot be accepted, as the operator should read it.
/// `targets` are the existing targets (for the parent of a scoped target)
/// and `revision` the reference revision (for a `secret://` identity).
pub fn check_spec(
    id: &str,
    spec: &ClusterSpec,
    targets: &[HostRecord],
    revision: Option<&Revision>,
) -> Result<(), String> {
    let reserved = revision.map_or(&[][..], |r| r.fleet.reserved_labels());
    for (key, selector, used) in [
        ("nodes", &spec.nodes, SelectorUse::Select),
        (
            "executors",
            &spec.executors,
            SelectorUse::Trust { reserved },
        ),
    ] {
        if let Some(raw) = selector {
            Filter::new(raw.as_str())
                .map_err(|e| format!("`{key}` is not a valid selector: {e}"))?;
            if let Some(problem) = selector_problems(raw, used).first() {
                return Err(format!("`{key}` {problem}."));
            }
        }
    }
    if spec.cluster.is_none() && spec.executors.is_none() && spec.trust.is_none() {
        return Err("Nothing may plan or apply there: give `executors`, a selector over `plugin.*`, or the `trust` of an executor inside the cluster.".to_owned());
    }
    let identity = ClusterIdentity::parse(&spec.identity)
        .map_err(|e| format!("`identity` is not valid: {e}"))?;
    if let Some(secret) = identity.secret()
        && let Some(rev) = revision
        && !rev.fleet.secrets.contains_key(secret)
    {
        return Err(format!(
            "`identity` names the secret '{secret}', which buckle.yaml does not declare under `secrets`."
        ));
    }
    if let Some(trust) = &spec.trust {
        if spec.cluster.is_some() {
            return Err("A scoped target is served by its cluster's executors; set `trust` on the cluster instead.".to_owned());
        }
        if let Some(problem) =
            buckle_core::model::keys_problem(trust.jwks_url.as_deref(), trust.keys.as_deref())
        {
            return Err(format!(
                "`trust` {}.",
                problem.replace("`jwks`", "`jwks_url`")
            ));
        }
        if let Some(keys) = &trust.keys
            && serde_json::from_str::<jsonwebtoken::jwk::JwkSet>(keys).is_err()
        {
            return Err("`trust.keys` holds a key Buckle cannot read; give RSA, EC or Ed25519 public keys in JWK form.".to_owned());
        }
    }
    match &spec.cluster {
        None if !spec.scope.is_empty() => Err(
            "`scope` needs `cluster`: a scope narrows a parent cluster, so name the cluster it is a part of.".to_owned(),
        ),
        None => Ok(()),
        Some(parent) if parent == id => Err("A target cannot be scoped to itself.".to_owned()),
        Some(parent) => match targets.iter().find(|t| t.id == *parent) {
            None => Err(format!("The cluster '{parent}' does not exist.")),
            Some(t) => match &t.cluster {
                None => Err(format!("'{parent}' is a host, not a cluster.")),
                Some(c) if c.spec.cluster.is_some() => Err(format!(
                    "'{parent}' is itself a scoped target; scope the cluster it belongs to instead."
                )),
                Some(c) if c.spec.kind != spec.kind => Err(format!(
                    "'{parent}' is a {} cluster, so a target scoped to it must be one too.",
                    c.spec.kind
                )),
                Some(_) if spec.scope.is_empty() => Err(format!(
                    "A target scoped to '{parent}' must list the namespaces it owns under `scope.namespaces`."
                )),
                Some(_) => {
                    // A namespace belongs to one target of the cluster.
                    let taken = targets.iter().filter(|t| t.id != id).find_map(|t| {
                        let other = &t.cluster.as_ref()?.spec;
                        (other.cluster.as_deref() == Some(parent.as_str()))
                            .then(|| {
                                spec.scope
                                    .namespaces
                                    .iter()
                                    .find(|ns| other.scope.namespaces.contains(ns))
                                    .map(|ns| (ns.clone(), t.id.clone()))
                            })
                            .flatten()
                    });
                    match taken {
                        Some((ns, owner)) => Err(format!(
                            "The namespace '{ns}' already belongs to the scoped target '{owner}'."
                        )),
                        None => Ok(()),
                    }
                }
            },
        },
    }
}

/// Brings the cluster rows in line with what `revision` declares: a
/// declared cluster without a row is created (active, with the
/// declaration's labels as its seed labels), a row whose spec or seed labels
/// differ is updated, and a row that was declared but no longer is becomes
/// an operator-owned target. A stack's row follows its declaration the same
/// way, but keeps the last one once the stack leaves the repository: that is
/// what its removal goes by. Returns the ids that changed.
pub fn sync_declared(
    db: &Db<'_>,
    revision: &Revision,
    now: DateTime<Utc>,
) -> buckle_core::Result<Vec<String>> {
    let mut changed = Vec::new();
    for Declared {
        id,
        labels,
        info,
        new,
    } in out_of_line(db, revision)?
    {
        match info {
            DeclaredInfo::Cluster(cluster) if new => {
                db.hosts().create_cluster(&NewCluster {
                    id: id.clone(),
                    cluster,
                    agent_labels: labels,
                    labels: BTreeMap::new(),
                    notes: String::new(),
                    status: HostStatus::Active,
                    at: now,
                })?;
            }
            DeclaredInfo::Cluster(cluster) => {
                db.hosts().set_cluster(&id, &cluster, &labels)?;
            }
            DeclaredInfo::Stack(stack) => db.hosts().put_stack(&id, &stack, &labels, now)?,
        }
        changed.push(id);
    }
    Ok(changed)
}

/// Whether [`sync_declared`] has nothing to do.
pub fn in_line(db: &Db<'_>, revision: &Revision) -> buckle_core::Result<bool> {
    Ok(out_of_line(db, revision)?.is_empty())
}

/// What a target's row should say, where it does not.
struct Declared {
    id: String,
    /// The labels its declaration seeds.
    labels: BTreeMap<String, String>,
    info: DeclaredInfo,
    /// It has no row yet.
    new: bool,
}

enum DeclaredInfo {
    Cluster(ClusterInfo),
    Stack(StackInfo),
}

fn out_of_line(db: &Db<'_>, revision: &Revision) -> buckle_core::Result<Vec<Declared>> {
    let existing = db.hosts().clusters()?;
    let declared = &revision.fleet.fleet.clusters;
    let mut out = Vec::new();
    for (name, decl) in declared {
        let info = ClusterInfo {
            spec: spec_from_decl(decl),
            declared: true,
        };
        let labels = decl.text_labels();
        let row = existing.iter().find(|r| r.id == *name);
        if row.is_some_and(|r| r.cluster.as_ref() == Some(&info) && r.agent_labels == labels) {
            continue;
        }
        if row.is_none() && db.hosts().target(name)?.is_some() {
            tracing::warn!(
                buckle.target = %name,
                "buckle.yaml declares a cluster named like an existing host; the host keeps the name"
            );
            continue;
        }
        out.push(Declared {
            id: name.clone(),
            labels,
            info: DeclaredInfo::Cluster(info),
            new: row.is_none(),
        });
    }
    for r in &existing {
        let Some(info) = &r.cluster else { continue };
        if info.declared && !declared.contains_key(&r.id) {
            out.push(Declared {
                id: r.id.clone(),
                labels: r.agent_labels.clone(),
                info: DeclaredInfo::Cluster(ClusterInfo {
                    declared: false,
                    ..info.clone()
                }),
                new: false,
            });
        }
    }
    if revision.stacks.is_empty() {
        return Ok(out);
    }
    let existing = db.hosts().stacks()?;
    for stack in &revision.stacks {
        let id = buckle_core::stacks::target(&stack.config.name);
        let info = stack_info(stack, revision);
        let labels: BTreeMap<String, String> = stack
            .config
            .labels
            .iter()
            .map(|(k, v)| (k.clone(), buckle_core::model::yaml_scalar_text(v)))
            .collect();
        let row = existing.iter().find(|r| r.id == id);
        if row.is_some_and(|r| r.stack.as_ref() == Some(&info) && r.agent_labels == labels) {
            continue;
        }
        out.push(Declared {
            id,
            labels,
            info: DeclaredInfo::Stack(info),
            new: row.is_none(),
        });
    }
    Ok(out)
}

/// What `revision` declares of a stack, as its row keeps it.
pub fn stack_info(stack: &LoadedStack, revision: &Revision) -> StackInfo {
    let config = &stack.config;
    let runner = revision.fleet.fleet.runners.get(&config.runner);
    StackInfo {
        description: config.description.clone(),
        runner: config.runner.clone(),
        runner_hosts: runner.map_or_else(String::new, |r| {
            r.served_by
                .as_ref()
                .map_or_else(String::new, |f| f.raw().to_owned())
        }),
        removal: match config.removal {
            buckle_core::model::StackRemoval::Keep => StackRemoval::Keep,
            buckle_core::model::StackRemoval::Destroy => StackRemoval::Destroy,
        },
        drift_seconds: config.watch.drift.as_secs(),
    }
}

/// The hosts of `targets` that a terraform target's `served_by` selects.
pub fn runner_hosts<'a>(
    served_by: Option<&'a Filter>,
    fleet: &'a FleetConfig,
    targets: &'a [(HostRecord, Arc<serde_json::Value>)],
) -> impl Iterator<Item = &'a (HostRecord, Arc<serde_json::Value>)> {
    targets.iter().filter(move |(h, _)| {
        h.kind == TargetKind::Host
            && h.executor_of().is_none()
            && served_by.is_some_and(|f| crate::fleet::trust_context(h, fleet).matches(f))
    })
}

/// What keeps `host` from running a stack: it is `connected`, and its agent
/// knows of stacks (`capable`).
pub fn runner_lacks(
    host: &HostRecord,
    facts: &serde_json::Value,
    connected: bool,
    capable: bool,
) -> Option<String> {
    if host.status != HostStatus::Active {
        Some("is not active".to_owned())
    } else if !connected {
        Some("is offline".to_owned())
    } else if !capable {
        Some("has an agent that predates stacks".to_owned())
    } else {
        buckle_core::stacks::opentofu(facts).err()
    }
}

/// Why none of the hosts that runner `name` selects can run a stack now, by
/// what each `lacks`; `None` when one can.
pub fn without_runner(
    name: &str,
    hosts: &Filter,
    fleet: &FleetConfig,
    targets: &[(HostRecord, Arc<serde_json::Value>)],
    lacks: impl Fn(&HostRecord, &Arc<serde_json::Value>) -> Option<String>,
) -> Option<String> {
    let mut problems = Vec::new();
    for (host, facts) in runner_hosts(Some(hosts), fleet, targets) {
        problems.push(format!("{} {}", host.id, lacks(host, facts)?));
    }
    if problems.is_empty() {
        return Some(format!(
            "no host can run it: the `served_by` of the target {name} selects none"
        ));
    }
    problems.sort();
    let shown = crate::rollout::some_of(&problems);
    Some(format!("no host can run it: {shown}"))
}

/// The name of the stack whose row `record` is.
pub fn stack_name(record: &HostRecord) -> &str {
    buckle_core::stacks::of_target(&record.id).unwrap_or(&record.id)
}

/// Whether `record` is a cluster target.
pub fn is_cluster(record: &HostRecord) -> bool {
    record.kind == TargetKind::Cluster
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use buckle_core::plan::RevisionId;
    use std::sync::Arc;

    fn revision(yaml: &str) -> Revision {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("buckle.yaml"), yaml).unwrap();
        buckle_core::engine::loader::load_dir(dir.path(), RevisionId::new("r")).unwrap()
    }

    const DECLARED: &str = "version: 3
fleet:
  targets:
    home-nomad: { driver: nomad, labels: { site: home }, served_by: 'plugin.host == \"n1\"', hosts: 'target.groups contains \"nomad\"' }
secrets:
  NOMAD: { env: NOMAD }
";

    #[tokio::test]
    async fn declared_clusters_are_materialised_and_follow_the_repository() {
        let store = Store::in_memory().await.unwrap();
        let now = Utc::now();
        let rev = Arc::new(revision(DECLARED));
        let (changed, rows) = {
            let rev = rev.clone();
            store
                .call(move |db| {
                    let changed = sync_declared(db, &rev, now)?;
                    Ok((changed, db.hosts().clusters()?))
                })
                .await
                .unwrap()
        };
        assert_eq!(changed, vec!["home-nomad"]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].agent_labels["site"], "home");
        assert!(rows[0].cluster.as_ref().unwrap().declared);
        assert_eq!(rows[0].status, HostStatus::Active);

        // A second sync changes nothing; a changed declaration is applied
        // and operator labels survive.
        let again = {
            let rev = rev.clone();
            store
                .call(move |db| {
                    let mut ops = BTreeMap::new();
                    ops.insert("tier".to_string(), "gold".to_string());
                    db.hosts().set_labels("home-nomad", &ops)?;
                    sync_declared(db, &rev, now)
                })
                .await
                .unwrap()
        };
        assert!(again.is_empty());
        let rev2 = Arc::new(revision(&DECLARED.replace("site: home", "site: lab")));
        let rows = store
            .call(move |db| {
                assert_eq!(sync_declared(db, &rev2, now)?, vec!["home-nomad"]);
                db.hosts().clusters()
            })
            .await
            .unwrap();
        assert_eq!(rows[0].agent_labels["site"], "lab");
        assert_eq!(rows[0].labels["tier"], "gold");

        // Dropped from the repository: the row stays, operator-owned.
        let rev3 = Arc::new(revision("version: 3\n"));
        let rows = store
            .call(move |db| {
                assert_eq!(sync_declared(db, &rev3, now)?, vec!["home-nomad"]);
                db.hosts().clusters()
            })
            .await
            .unwrap();
        assert!(!rows[0].cluster.as_ref().unwrap().declared);
    }

    fn spec(kind: buckle_api::ClusterKind) -> ClusterSpec {
        ClusterSpec {
            kind,
            description: String::new(),
            api: None,
            ui: None,
            nodes: Some("target.labels.nomad == true".into()),
            executors: Some("plugin.host == \"n1\"".into()),
            identity: ClusterSpec::default_identity(),
            cluster: None,
            scope: Default::default(),
            trust: None,
            watch: None,
        }
    }

    #[test]
    fn specs_are_checked_before_they_are_stored() {
        let rev = revision(DECLARED);
        let ok = spec(buckle_api::ClusterKind::Nomad);
        assert_eq!(check_spec("c", &ok, &[], Some(&rev)), Ok(()));

        let mut bad = ok.clone();
        bad.nodes = Some("plugin.host == \"n1\"".into());
        assert!(
            check_spec("c", &bad, &[], None)
                .unwrap_err()
                .contains("plugin.")
        );

        let mut bad = ok.clone();
        bad.nodes = Some("target.labels.x ==".into());
        assert!(
            check_spec("c", &bad, &[], None)
                .unwrap_err()
                .contains("not a valid selector")
        );

        let mut bad = ok.clone();
        bad.identity = "secret://NOPE".into();
        assert!(
            check_spec("c", &bad, &[], Some(&rev))
                .unwrap_err()
                .contains("NOPE")
        );
        bad.identity = "secret://NOMAD".into();
        assert_eq!(check_spec("c", &bad, &[], Some(&rev)), Ok(()));

        let mut scoped = spec(buckle_api::ClusterKind::Kubernetes);
        scoped.cluster = Some("nope".into());
        assert!(
            check_spec("c", &scoped, &[], None)
                .unwrap_err()
                .contains("does not exist")
        );
        scoped.cluster = Some("c".into());
        assert!(
            check_spec("c", &scoped, &[], None)
                .unwrap_err()
                .contains("itself")
        );
    }
}
