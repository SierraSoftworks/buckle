//! Evaluating the fleet configuration against targets: labels, groups,
//! phases. Every target reads as `target.*`, a placement's unit as `unit.*`,
//! so the same groups and phase selectors are evaluated against each.

use crate::store::HostRecord;
use buckle_api::TargetKind;
use buckle_core::model::{Driver, FleetConfig, PhasePolicy, RolloutPolicy, UnitId};
use buckle_core::selectors::{
    HostContext, HostIdentity, Labels, PluginIdentity, SelectorUse, UnitScope, selector_problems,
};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Converts string labels into selector values: `true`/`false` become
/// booleans and canonical numbers become numbers, as they would in YAML, so
/// `target.labels.canary == true` works for a label set to `"true"`. The same
/// helper types the agent's labels, so both sides select alike.
pub fn labels_to_core(labels: &BTreeMap<String, String>) -> Labels {
    buckle_core::selectors::typed_labels(labels)
}

/// The labels selectors read for a host on `fleet`: what its agent reports
/// without the keys the fleet reserves, with the labels set on the server
/// overlaid. A reserved label so reads the server's value or null, never
/// the agent's. A target that `fleet` declares has the labels it is declared
/// with there, whatever its row still says of another revision.
pub fn effective_labels(host: &HostRecord, fleet: &FleetConfig) -> BTreeMap<String, String> {
    if let (TargetKind::Cluster, Some(declared)) = (&host.kind, fleet.fleet.clusters.get(&host.id))
    {
        let mut out = declared.text_labels();
        out.extend(host.labels.clone());
        return out;
    }
    let reserved = fleet.reserved_labels();
    let mut out: BTreeMap<String, String> = host
        .agent_labels
        .iter()
        .filter(|(k, _)| {
            host.kind != TargetKind::Host || !reserved.iter().any(|r| r.eq_ignore_ascii_case(k))
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    out.extend(host.labels.iter().map(|(k, v)| (k.clone(), v.clone())));
    out
}

/// The reserved labels of `fleet` an agent reports with a value other than
/// the server's (which may be unset): key, then what the agent says.
pub fn label_conflicts(host: &HostRecord, fleet: &FleetConfig) -> BTreeMap<String, String> {
    if host.kind != TargetKind::Host {
        return BTreeMap::new();
    }
    let reserved = fleet.reserved_labels();
    host.agent_labels
        .iter()
        .filter(|(k, v)| {
            reserved.iter().any(|r| r.eq_ignore_ascii_case(k)) && host.labels.get(*k) != Some(*v)
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// The reserved labels of `fleet` the host has no server-set value for.
pub fn missing_reserved(labels: &BTreeMap<String, String>, fleet: &FleetConfig) -> Vec<String> {
    fleet
        .reserved_labels()
        .iter()
        .filter(|r| {
            !labels
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case(r) && !v.trim().is_empty())
        })
        .cloned()
        .collect()
}

/// Who the plugin on `host` is to `fleet`'s trust decisions (`served_by`,
/// an identity's or a secret's `allow`): for one inside a cluster the token
/// it proved itself with; for one that enrolled with a token or over the
/// tailnet its name, the tags the server verified and its reserved labels,
/// whichever drivers it brings. Nothing the plugin reports is in it.
pub fn trust_context(host: &HostRecord, fleet: &FleetConfig) -> PluginIdentity {
    if host.issuer.is_some() {
        let workload = host.workload();
        return PluginIdentity {
            issuer: workload.map(|(issuer, _)| issuer.to_owned()),
            subject: workload.map(|(_, subject)| subject.to_owned()),
            ..Default::default()
        };
    }
    buckle_core::engine::trust::agent_identity(
        fleet,
        &host.id,
        host.verified_tags.as_deref(),
        &labels_to_core(&host.labels),
    )
}

/// Builds the selector context for a host from its effective labels and
/// latest facts, with groups derived from the fleet config. Groups are
/// evaluated in declaration order, so a group may refer to earlier ones.
pub fn host_context(
    id: &str,
    labels: &BTreeMap<String, String>,
    facts: &serde_json::Value,
    fleet: &FleetConfig,
) -> HostContext {
    let ctx = HostContext::new(HostIdentity {
        id: id.to_owned(),
        labels: labels_to_core(labels),
    })
    .with_facts(facts.clone());
    with_groups(ctx, fleet)
}

/// The selector context of a cluster target.
pub fn cluster_context(
    id: &str,
    kind: &buckle_api::ClusterKind,
    labels: &BTreeMap<String, String>,
    fleet: &FleetConfig,
) -> HostContext {
    let ctx = HostContext::for_cluster(
        HostIdentity {
            id: id.to_owned(),
            labels: labels_to_core(labels),
        },
        crate::targets::core_kind(kind).into(),
    );
    with_groups(ctx, fleet)
}

/// `ctx` with the fleet's groups evaluated in declaration order, so a group
/// may refer to earlier ones.
pub(crate) fn with_groups(mut ctx: HostContext, fleet: &FleetConfig) -> HostContext {
    let mut groups = Vec::new();
    for (name, filter) in &fleet.fleet.groups {
        if ctx.matches(filter) {
            groups.push(name.clone());
            ctx.groups = groups.clone();
        }
    }
    ctx.groups = groups;
    ctx
}

/// The selector context of a stored target: a host's from its effective
/// labels ([`effective_labels`]) and facts, with its verified tags in place
/// of the reported ones; a cluster's from [`cluster_context`]; a stack's
/// from what the repository declares of it. Groups and `phase_for` work for
/// each.
pub fn record_context(
    host: &HostRecord,
    facts: &Arc<serde_json::Value>,
    fleet: &FleetConfig,
) -> HostContext {
    match (&host.kind, &host.cluster) {
        (TargetKind::Cluster, Some(c)) => {
            let declared = fleet.fleet.clusters.get(&host.id);
            let kind = declared.map(|d| crate::targets::api_kind(d.kind));
            let kind = kind.as_ref().unwrap_or(&c.spec.kind);
            cluster_context(&host.id, kind, &effective_labels(host, fleet), fleet)
        }
        (TargetKind::Stack, _) => {
            let info = host.stack.clone().unwrap_or_default();
            let runner = fleet.fleet.runners.get(&info.runner);
            let ctx = HostContext::for_stack(
                HostIdentity {
                    labels: runner
                        .map(|r| buckle_core::model::selector_labels(&r.labels))
                        .unwrap_or_default(),
                    id: info.runner,
                },
                UnitScope {
                    path: UnitId::new(Driver::Terraform, crate::targets::stack_name(host)),
                    labels: labels_to_core(&host.effective_labels()),
                },
            );
            with_groups(ctx, fleet)
        }
        _ => {
            let ctx = HostContext::new(HostIdentity {
                id: host.id.clone(),
                labels: labels_to_core(&effective_labels(host, fleet)),
            })
            .with_facts(facts.clone());
            // What the server verified stands in for what the agent says.
            let ctx = match &host.verified_tags {
                Some(tags) => ctx.with_verified_tags(tags),
                None => ctx,
            };
            with_groups(ctx, fleet)
        }
    }
}

/// The phases a rollout runs: the configured ones, or a single implicit
/// `fleet` phase selecting every host when none are configured.
pub fn effective_phases(policy: &RolloutPolicy) -> Vec<PhasePolicy> {
    if !policy.phases.is_empty() {
        return policy.phases.clone();
    }
    match buckle_core::Filter::new("true") {
        Ok(select) => vec![PhasePolicy {
            name: "fleet".into(),
            select,
            parallel: buckle_core::model::Parallelism::Count(1),
            approval: Default::default(),
            bake: None,
            max_failures: buckle_core::model::Parallelism::Count(0),
        }],
        Err(_) => Vec::new(),
    }
}

/// The trust selector `raw`, kept in the database: written through the API,
/// or by a 2.x server. One that reads what this version does not know would
/// see nulls, and let everyone in once negated, so it matches no one.
pub fn stored_trust(raw: &str, fleet: &FleetConfig) -> Option<buckle_core::Filter> {
    let reserved = fleet.reserved_labels();
    stored(raw, SelectorUse::Trust { reserved })
}

/// As [`stored_trust`], for a selector of hosts.
pub fn stored_select(raw: &str) -> Option<buckle_core::Filter> {
    stored(raw, SelectorUse::Select)
}

fn stored(raw: &str, used: SelectorUse<'_>) -> Option<buckle_core::Filter> {
    if let Some(problem) = selector_problems(raw, used).first() {
        tracing::warn!(selector = %raw, "a stored selector {problem}; it matches nothing until the target is saved again");
        return None;
    }
    buckle_core::Filter::new(raw).ok()
}

/// How the cluster target `name` grants identities: its `fleet.targets`
/// declaration in `fleet`, else the stored cluster record (one created
/// through the API, or no longer declared). `None` when neither defines it.
pub fn cluster_trust(
    fleet: &FleetConfig,
    stored: Option<&HostRecord>,
    name: &str,
) -> Option<crate::identity::ClusterTrust> {
    use buckle_core::model::ClusterIdentity;
    if let Some(decl) = fleet.fleet.clusters.get(name) {
        return Some(crate::identity::ClusterTrust {
            target: name.to_owned(),
            cluster: decl.cluster.clone().unwrap_or_else(|| name.to_owned()),
            nodes: decl.hosts.clone(),
            executors: decl.served_by.clone(),
            scoped: decl.cluster.is_some(),
            buckle_jwt: decl.identity == ClusterIdentity::BuckleJwt,
        });
    }
    let record = stored.filter(|r| r.id == name && r.kind == TargetKind::Cluster)?;
    let info = record.cluster.as_ref()?;
    Some(crate::identity::ClusterTrust {
        target: name.to_owned(),
        cluster: info.spec.cluster.clone().unwrap_or_else(|| name.to_owned()),
        nodes: info.spec.nodes.as_deref().and_then(stored_select),
        executors: info
            .spec
            .executors
            .as_deref()
            .and_then(|s| stored_trust(s, fleet)),
        scoped: info.spec.cluster.is_some(),
        buckle_jwt: ClusterIdentity::parse(&info.spec.identity) == Ok(ClusterIdentity::BuckleJwt),
    })
}

/// The index of the first phase whose selector matches the host.
pub fn phase_for(ctx: &HostContext, phases: &[PhasePolicy]) -> Option<usize> {
    phases.iter().position(|p| ctx.matches(&p.select))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Once negated, a name that this version does not know would let
    /// everyone in.
    #[rstest::rstest]
    #[case::ours("plugin.host == \"a\"", true)]
    #[case::from_2x("!(host.labels.zone == \"public\")", false)]
    #[case::bare("zone != \"public\"", false)]
    fn a_stored_selector_with_an_unknown_name_matches_nobody(
        #[case] raw: &str,
        #[case] usable: bool,
    ) {
        let fleet = FleetConfig::parse("version: 3\n").unwrap();
        assert_eq!(stored_trust(raw, &fleet).is_some(), usable);
    }

    use rstest::rstest;

    const FLEET: &str = r#"
version: 3
fleet:
  groups:
    canary: 'target.labels.canary == true'
    home: 'target.labels.site == "home"'
    home_canary: 'target.groups contains "home" && target.groups contains "canary"'
rollout:
  phases:
    - { name: canary, select: 'target.groups contains "canary"' }
    - { name: home, select: 'target.groups contains "home"' }
"#;

    fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[rstest]
    #[case(&[("canary", "true"), ("site", "home")], &["canary", "home", "home_canary"], Some(0))]
    #[case(&[("site", "home")], &["home"], Some(1))]
    #[case(&[("site", "cloud")], &[], None)]
    fn groups_and_first_matching_phase(
        #[case] l: &[(&str, &str)],
        #[case] groups: &[&str],
        #[case] phase: Option<usize>,
    ) {
        let fleet = FleetConfig::parse(FLEET).unwrap();
        let ctx = host_context("h", &labels(l), &serde_json::Value::Null, &fleet);
        assert_eq!(ctx.groups, groups);
        assert_eq!(phase_for(&ctx, &effective_phases(&fleet.rollout)), phase);
    }

    #[rstest]
    #[case("true", serde_json::json!(true))]
    #[case("3", serde_json::json!(3))]
    #[case("007", serde_json::json!("007"))]
    #[case("home", serde_json::json!("home"))]
    fn labels_coerce_like_yaml(#[case] raw: &str, #[case] expected: serde_json::Value) {
        assert_eq!(buckle_core::selectors::label_value(raw), expected);
    }

    const ZONED: &str = r#"
version: 3
fleet:
  labels:
    reserved: [zone]
  groups:
    home: 'target.labels.zone == "home"'
    edge: 'target.facts.tailscale.tags contains "tag:edge"'
    workers: 'target.labels.role == "worker"'
"#;

    /// What a host is selected on, against what it says about itself: a
    /// reserved label and its tags come from the server, everything else
    /// may be the agent's report.
    #[rstest]
    #[case::report_alone(&[("zone", "home"), ("role", "worker")], &[], None, &["edge", "workers"], false, false)]
    #[case::server_set(&[("zone", "public")], &[("zone", "home")], None, &["home", "edge"], true, false)]
    #[case::reported_tags_stand_without_whois(&[], &[], None, &["edge"], false, false)]
    #[case::verified_tags_replace_the_report(&[], &[], Some(&["tag:core"][..]), &[], false, false)]
    #[case::verified_tag(&[("role", "worker")], &[], Some(&["tag:edge"][..]), &["edge", "workers"], false, true)]
    #[tokio::test]
    async fn selection_reads_reports_and_trust_reads_only_the_server(
        #[case] reported: &[(&str, &str)],
        #[case] set: &[(&str, &str)],
        #[case] verified: Option<&[&str]>,
        #[case] groups: &[&str],
        #[case] trusted_zone: bool,
        #[case] trusted_tag: bool,
    ) {
        let fleet = FleetConfig::parse(ZONED).unwrap();
        let host = HostRecord::fixture("pi-1", reported, set, verified).await;
        // The agent always claims the edge tag.
        let facts = serde_json::json!({"tailscale": {"tags": ["tag:edge"]}});
        let selected = record_context(&host, &Arc::new(facts), &fleet);
        assert_eq!(selected.groups, groups);
        let plugin = trust_context(&host, &fleet);
        let trusts = |f: &str| plugin.matches(&buckle_core::Filter::new(f).unwrap());
        assert_eq!(trusts(r#"plugin.labels.zone == "home""#), trusted_zone);
        assert_eq!(trusts(r#"plugin.tags contains "tag:edge""#), trusted_tag);
        assert!(!trusts(r#"plugin.labels.role == "worker""#));
    }

    /// Whom a selector of plugins sees: one known by its name whatever its
    /// drivers, one with a cluster's token by that token alone.
    #[rstest]
    #[case::token_without_a_host_driver(None, false, r#"plugin.host == "p1""#, true)]
    #[case::token_with_a_host_driver(None, true, r#"plugin.host == "p1""#, true)]
    #[case::reserved_label_without_a_host_driver(
        None,
        false,
        r#"plugin.labels.zone == "home""#,
        true
    )]
    #[case::workload_is_not_its_name(Some("ci"), false, r#"plugin.host == "p1""#, false)]
    #[case::workload_by_its_token(
        Some("ci"),
        false,
        r#"plugin.issuer == "ci" && plugin.subject == "p1""#,
        true
    )]
    #[tokio::test]
    async fn a_plugin_is_known_by_how_it_proved_itself(
        #[case] issuer: Option<&str>,
        #[case] host_driver: bool,
        #[case] selector: &str,
        #[case] trusted: bool,
    ) {
        let fleet = FleetConfig::parse(ZONED).unwrap();
        let mut plugin = HostRecord::fixture("p1", &[], &[("zone", "home")], None).await;
        let driver = |name: &str| buckle_api::OfferedDriver {
            name: name.into(),
            version: String::new(),
            traits: Vec::new(),
        };
        let mut drivers = vec![driver("notes")];
        if host_driver {
            drivers.push(driver("host"));
        }
        plugin.drivers = Some(drivers);
        plugin.issuer = issuer.map(str::to_owned);
        plugin.subject = issuer.map(|_| "p1".to_owned());
        let filter = buckle_core::Filter::new(selector).unwrap();
        assert_eq!(trust_context(&plugin, &fleet).matches(&filter), trusted);
    }

    #[tokio::test]
    async fn a_conflicting_report_of_a_reserved_label_is_noticed() {
        let fleet = FleetConfig::parse(ZONED).unwrap();
        let agrees = HostRecord::fixture("a", &[("zone", "home")], &[("zone", "home")], None).await;
        assert!(label_conflicts(&agrees, &fleet).is_empty());
        let differs = HostRecord::fixture(
            "b",
            &[("zone", "home"), ("role", "x")],
            &[("zone", "public")],
            None,
        )
        .await;
        assert_eq!(
            label_conflicts(&differs, &fleet),
            labels(&[("zone", "home")])
        );
        assert_eq!(
            missing_reserved(&agrees.labels, &fleet),
            Vec::<String>::new()
        );
        assert_eq!(missing_reserved(&BTreeMap::new(), &fleet), vec!["zone"]);
    }

    #[test]
    fn no_phases_means_one_phase_for_everyone() {
        let fleet = FleetConfig::parse("version: 3\n").unwrap();
        let phases = effective_phases(&fleet.rollout);
        assert_eq!(phases.len(), 1);
        let ctx = host_context("h", &BTreeMap::new(), &serde_json::Value::Null, &fleet);
        assert_eq!(phase_for(&ctx, &phases), Some(0));
    }
}
