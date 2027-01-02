//! Trust decisions: who may serve a target (`served_by`), hold a token
//! (an identity's `allow`) or a secret (its `allow`), or join a pool.
//!
//! They are made over [`PluginIdentity`], which holds only what the server
//! itself verified, so nothing an agent reports can talk it into one. A
//! selector that reads anything else is an error, since it would be null.

use std::sync::LazyLock;

use super::validate::ValidationReport;
use crate::model::FleetConfig;
use crate::selectors::{
    Labels, PluginIdentity, SelectorUse, admits_anyone, admits_workload, literals, references,
    selector_problems,
};

static NOT_A_JOB: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)\bplugin\.(issuer|subject)\s*==\s*null\b")
        .expect("static regex compiles")
});

/// The agent of an enrolled host, as `fleet`'s trust selectors see it:
/// `tags` are its verified tags (`None` when the server did not authenticate
/// it over the tailnet) and `server_labels` the labels set on the server, of
/// which the reserved ones are kept.
pub fn agent_identity(
    fleet: &FleetConfig,
    id: &str,
    tags: Option<&[String]>,
    server_labels: &Labels,
) -> PluginIdentity {
    let reserved = fleet.reserved_labels();
    PluginIdentity {
        host: Some(id.to_owned()),
        tags: tags.map(<[String]>::to_vec),
        labels: server_labels
            .iter()
            .filter(|(k, _)| reserved.iter().any(|r| r.eq_ignore_ascii_case(k)))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        ..Default::default()
    }
}

/// Validates what `fleet` declares about trust: reserved labels, issuers,
/// identities, and who may serve each target or hold each secret.
pub(super) fn validate_trust(report: &mut ValidationReport, fleet: &FleetConfig) {
    let reserved = fleet.reserved_labels();
    for (i, key) in reserved.iter().enumerate() {
        let location = format!("buckle.yaml fleet.labels.reserved[{i}]");
        if key.trim().is_empty() || key.contains(['.', ' ']) {
            report.error(
                None,
                &location,
                format!("'{key}' is not a label key a selector can read; use letters, digits, '_' or '-'"),
            );
        } else if reserved[..i].iter().any(|k| k.eq_ignore_ascii_case(key)) {
            report.error(None, &location, format!("reserves '{key}' twice"));
        }
    }
    let selector = |report: &mut ValidationReport, location: String, raw: &str| {
        for problem in selector_problems(raw, SelectorUse::Trust { reserved }) {
            report.error(None, &location, problem);
        }
    };
    for (name, decl) in &fleet.fleet.issuers {
        if let Some(problem) = decl.problem() {
            report.error(None, format!("buckle.yaml fleet.issuers.{name}"), problem);
        }
    }
    for (name, decl) in &fleet.fleet.identities {
        let location = format!("buckle.yaml fleet.identities.{name}");
        let audience = decl.audience(name);
        if audience.trim().is_empty() {
            report.error(None, &location, "has an empty `audience`");
        }
        if fleet.fleet.clusters.contains_key(audience) {
            report.error(
                None,
                &location,
                format!(
                    "uses the audience '{audience}', which is the cluster target of that name: a token for it could be presented to the cluster, so choose another audience"
                ),
            );
        }
        selector(report, format!("{location}.allow"), decl.allow.raw());
    }
    for (name, decl) in &fleet.secrets {
        if let Some(allow) = &decl.allow {
            selector(
                report,
                format!("buckle.yaml secrets.{name}.allow"),
                allow.raw(),
            );
        }
    }
    let clusters = fleet.fleet.clusters.iter();
    let runners = fleet.fleet.runners.iter();
    let served = clusters
        .map(|(name, c)| (name, &c.served_by))
        .chain(runners.map(|(name, r)| (name, &r.served_by)));
    for (name, served_by) in served {
        match served_by {
            Some(filter) => {
                let location = format!("buckle.yaml fleet.targets.{name}.served_by");
                // `plugin.issuer == null` only keeps jobs out.
                let reads = references(&NOT_A_JOB.replace_all(filter.raw(), "true"));
                let reads = |key: &str| reads.iter().any(|k| k == key);
                let issuers = &fleet.fleet.issuers;
                if reads("plugin.issuer") || reads("plugin.subject") {
                    if issuers.keys().any(|issuer| admits_anyone(filter, issuer))
                        || !literals(filter.raw()).iter().any(|subject| {
                            issuers
                                .keys()
                                .any(|issuer| admits_workload(filter, issuer, subject))
                        }) && !filter.raw().to_ascii_lowercase().contains(" matches ")
                    {
                        report.error(
                            None,
                            &location,
                            format!(
                                "has to name both an entry of `fleet.issuers` ({}) and one of its jobs or service accounts, as in `plugin.issuer == \"nomad\" && plugin.subject == \"default/buckle\"`; otherwise it lets in nobody, or whatever else runs there",
                                if issuers.is_empty() {
                                    "it has none".to_owned()
                                } else {
                                    issuers.keys().cloned().collect::<Vec<_>>().join(", ")
                                }
                            ),
                        );
                    } else if !["plugin.host", "plugin.tags", "plugin.labels"]
                        .iter()
                        .any(|key| reads(key))
                        && let Some(issuer) = literals(filter.raw())
                            .into_iter()
                            .find(|issuer| issues_for(fleet, issuer, name))
                    {
                        report.warning(
                            None,
                            &location,
                            format!(
                                "takes only plugins that `fleet.issuers.{issuer}` vouches for. If that is '{name}' itself, a bad rollout there can take away what would repair it: let in an agent outside of it too, as in `… || plugin.host == \"boundary\"`"
                            ),
                        );
                    }
                }
                selector(report, location, filter.raw());
            }
            None => report.error(
                None,
                format!("buckle.yaml fleet.targets.{name}"),
                "has no `served_by`, so no plugin may plan or apply there; write which may, as in `served_by: 'plugin.host == \"boundary\"'`",
            ),
        }
    }
    for (name, decl) in &fleet.fleet.clusters {
        let mut open: Option<&str> = None;
        for (i, pool) in decl.pools.iter().enumerate() {
            let location = format!("buckle.yaml fleet.targets.{name}.spec.pools[{i}]");
            if pool.name.trim().is_empty() {
                report.error(None, &location, "names no pool");
            }
            if let Some(earlier) = open {
                report.warning(
                    None,
                    &location,
                    format!(
                        "is never reached: '{earlier}' above it has no `when`, so it takes every node"
                    ),
                );
            }
            match &pool.when {
                Some(when) => selector(report, format!("{location}.when"), when.raw()),
                None => open = open.or(Some(&pool.name)),
            }
        }
    }
}

/// Whether the tokens of `issuer` are given out by the cluster `target` to what
/// runs there, unless their names and addresses tell that they are not.
fn issues_for(fleet: &FleetConfig, issuer: &str, target: &str) -> bool {
    let Some(decl) = fleet.fleet.issuers.get(issuer) else {
        return false;
    };
    let Some(cluster) = fleet.fleet.clusters.get(target) else {
        return false;
    };
    // A plugin's system runs no jobs of its own to give tokens to.
    if matches!(cluster.kind, crate::model::ClusterKind::Outside(_)) {
        return false;
    }
    let host = |address: &Option<String>| {
        let (_, rest) = address.as_deref()?.split_once("://")?;
        let host = rest.split(['/', '?']).next().unwrap_or_default();
        // The steward's own machine, which says nothing of the cluster.
        let local = ["localhost", "127.", "[::1]"];
        let says = !host.is_empty() && !local.iter().any(|l| host.starts_with(l));
        says.then(|| host.to_ascii_lowercase())
    };
    let signs: Vec<_> = [&decl.jwks, &decl.issuer]
        .into_iter()
        .filter_map(host)
        .collect();
    match host(&cluster.api) {
        _ if issuer == target => true,
        Some(api) if !signs.is_empty() => signs.contains(&api),
        _ => !fleet.fleet.clusters.contains_key(issuer),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::PoolChoice;
    use rstest::rstest;

    const FLEET: &str = r#"
version: 3
fleet:
  labels:
    reserved: [zone]
"#;

    fn fleet(extra: &str) -> FleetConfig {
        FleetConfig::parse(&format!("{FLEET}{extra}")).unwrap()
    }

    const POOLS: &str = "pools: [{ name: boundary, when: 'plugin.tags contains \"tag:z2\"' }, { name: home, when: 'plugin.labels.zone == \"home\"' }, { name: workers, when: 'plugin.labels.role == \"worker\"' }]";

    fn labels(pairs: &[(&str, &str)]) -> Labels {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), serde_json::json!(v)))
            .collect()
    }

    /// A join is for the first pool whose `when` the host's agent
    /// matches; what its agent reports plays no part.
    #[rstest]
    #[case::none_declared("pools: []", Some(&["tag:z2".to_owned()][..]), &[], PoolChoice::Default)]
    #[case::first_match(POOLS, Some(&["tag:z2".to_owned()][..]), &[("zone", "home")], PoolChoice::Named("boundary"))]
    #[case::later_match(POOLS, None, &[("zone", "home")], PoolChoice::Named("home"))]
    #[case::reported_label_does_not_count(POOLS, None, &[("role", "worker")], PoolChoice::Refused)]
    #[case::bare_name_takes_every_node("pools: [home]", None, &[], PoolChoice::Named("home"))]
    fn a_pool_is_chosen_from_what_the_server_verified(
        #[case] pools: &str,
        #[case] tags: Option<&[String]>,
        #[case] server: &[(&str, &str)],
        #[case] expected: PoolChoice<'static>,
    ) {
        let fleet = fleet(&format!(
            "  targets:\n    nomad: {{ driver: nomad, spec: {{ {pools} }} }}\n"
        ));
        let agent = agent_identity(&fleet, "pi-1", tags, &labels(server));
        assert_eq!(fleet.fleet.clusters["nomad"].pool(&agent), expected);
    }

    const SERVED: &str = "driver: nomad, served_by: 'plugin.host == \"pi-1\"'";

    #[rstest]
    #[case::clean(
        "{ SERVED }\n  identities:\n    vault: { allow: 'plugin.labels.zone == \"home\"' }\nsecrets:\n  k: { env: K, allow: 'plugin.host == \"pi-1\"' }",
        0,
        0
    )]
    #[case::nobody_serves_it("{ driver: nomad }", 1, 0)]
    #[case::served_by_an_agents_label(
        "{ driver: nomad, served_by: 'plugin.labels.role == \"steward\"' }",
        1,
        0
    )]
    #[case::served_by_a_whole_issuer(
        "{ driver: nomad, served_by: 'plugin.issuer == \"nomad\"' }",
        1,
        0
    )]
    #[case::served_by_one_job(
        "{ driver: nomad, served_by: 'plugin.issuer == \"nomad\" && plugin.subject == \"default/buckle\"' }\n  issuers: { nomad: { jwks: 'http://nomad:4646/jwks' } }",
        0,
        1
    )]
    #[case::served_by_a_job_of_any_issuer(
        "{ driver: nomad, served_by: 'plugin.subject == \"default/buckle\"' }\n  issuers: { nomad: { jwks: 'http://nomad:4646/jwks' } }",
        1,
        0
    )]
    #[case::served_by_an_issuer_or_a_job(
        "{ driver: nomad, served_by: 'plugin.issuer == \"nomad\" || plugin.subject == \"default/buckle\"' }\n  issuers: { nomad: { jwks: 'http://nomad:4646/jwks' } }",
        1,
        0
    )]
    #[case::served_by_an_issuer_nobody_declares(
        "{ driver: nomad, served_by: 'plugin.issuer == \"k3s\" && plugin.subject == \"default/buckle\"' }\n  issuers: { nomad: { jwks: 'http://nomad:4646/jwks' } }",
        1,
        0
    )]
    #[case::served_by_whatever_has_a_slash(
        "{ driver: nomad, served_by: 'plugin.issuer == \"nomad\" && plugin.subject contains \"/\"' }\n  issuers: { nomad: { jwks: 'http://nomad:4646/jwks' } }",
        1,
        0
    )]
    #[case::served_by_any_match(
        "{ driver: nomad, served_by: 'plugin.issuer == \"nomad\" && plugin.subject matches \".*\"' }\n  issuers: { nomad: { jwks: 'http://nomad:4646/jwks' } }",
        1,
        0
    )]
    #[case::served_by_hosts_and_no_job(
        "{ driver: nomad, served_by: 'plugin.host != \"edge\" && plugin.issuer == null' }\n  issuers: { nomad: { jwks: 'http://nomad:4646/jwks' } }",
        0,
        0
    )]
    #[case::terraform_served_by_a_job(
        "{ driver: terraform, served_by: 'plugin.issuer == \"nomad\" && plugin.subject == \"default/buckle\"' }\n  issuers: { nomad: { jwks: 'http://nomad:4646/jwks' } }",
        0,
        0
    )]
    #[case::served_by_itself_by_address(
        "{ driver: nomad, served_by: 'plugin.issuer == \"home\" && plugin.subject == \"default/buckle\"', spec: { api: 'http://nomad:4646' } }\n  issuers: { home: { jwks: 'http://nomad:4646/jwks' } }",
        0,
        1
    )]
    #[case::served_by_who_knows(
        "{ driver: nomad, served_by: 'plugin.issuer == \"home\" && plugin.subject == \"default/buckle\"' }\n  issuers: { home: { jwks: 'http://nomad:4646/jwks' } }",
        0,
        1
    )]
    #[case::served_by_another_cluster(
        "{ driver: nomad, served_by: 'plugin.issuer == \"edge\" && plugin.subject == \"default/buckle\"', spec: { api: 'http://nomad:4646' } }\n  issuers: { edge: { jwks: 'http://edge:4646/jwks' } }",
        0,
        0
    )]
    #[case::a_plugins_target_served_by_a_job(
        "{ driver: sprinklers, served_by: 'plugin.issuer == \"nomad\" && plugin.subject == \"default/sprinklers\"' }\n  issuers: { nomad: { jwks: 'http://nomad.home:4646/.well-known/jwks.json' } }",
        0,
        0
    )]
    #[case::served_by_itself_and_a_host(
        "{ driver: nomad, served_by: '(plugin.issuer == \"nomad\" && plugin.subject == \"default/buckle\") || plugin.host == \"b\"' }\n  issuers: { nomad: { jwks: 'http://nomad:4646/jwks' } }",
        0,
        0
    )]
    #[case::audience_of_a_cluster(
        "{ SERVED }\n  identities:\n    vault: { audience: nomad, allow: 'plugin.host == \"pi-1\"' }",
        1,
        0
    )]
    #[case::secret_capped_by_a_fact(
        "{ SERVED }\nsecrets:\n  k: { env: K, allow: 'target.facts.os.family == \"debian\"' }",
        1,
        0
    )]
    #[case::pools_over_trusted_keys(
        "{ SERVED, spec: { pools: [{ name: public, when: 'plugin.tags contains \"tag:z2\"' }, home] } }",
        0,
        0
    )]
    #[case::pool_over_an_agent_label(
        "{ SERVED, spec: { pools: [{ name: public, when: 'plugin.labels.role == \"edge\"' }] } }",
        1,
        0
    )]
    #[case::pool_after_one_that_takes_every_node(
        "{ SERVED, spec: { pools: [home, { name: public, when: 'plugin.tags contains \"tag:z2\"' }] } }",
        0,
        1
    )]
    #[case::issuer_without_keys("{ SERVED }\n  issuers: { nomad: {} }", 1, 0)]
    #[case::issuer_keys_not_a_jwks("{ SERVED }\n  issuers: { nomad: { keys: { kid: a } } }", 1, 0)]
    fn trust_declarations_are_validated(
        #[case] nomad: &str,
        #[case] errors: usize,
        #[case] warnings: usize,
    ) {
        let mut report = ValidationReport::default();
        let nomad = nomad.replace("SERVED", SERVED);
        validate_trust(
            &mut report,
            &fleet(&format!("  targets:\n    nomad: {nomad}\n")),
        );
        assert_eq!(report.errors.len(), errors, "{report}");
        assert_eq!(report.warnings.len(), warnings, "{report}");
    }

    #[rstest]
    #[case::two_sources("secrets:\n  k: { env: K, file: /x }\n")]
    #[case::no_source("secrets:\n  k: { allow: 'plugin.host == \"a\"' }\n")]
    #[case::unknown_key("secrets:\n  k: { env: K, host: 'true' }\n")]
    fn a_secret_names_exactly_one_source(#[case] yaml: &str) {
        assert!(FleetConfig::parse(&format!("version: 3\n{yaml}")).is_err());
    }
}
