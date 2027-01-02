//! The fleet's agents: the version they should run, and which are not on
//! it yet.

use std::collections::BTreeMap;

use buckle_api::{Connection, HostStatus, HostSummary, UpgradeState};

/// The version agents should be running: the server's own when it says, or
/// otherwise the most common version among connected agents (ties go to the
/// lexically greatest, which is the newer of two otherwise equal releases).
pub fn expected_version<'a>(
    hosts: &'a [HostSummary],
    server_version: Option<&'a str>,
) -> Option<&'a str> {
    if let Some(v) = server_version {
        return Some(v);
    }
    let mut tally: BTreeMap<&str, usize> = BTreeMap::new();
    for v in hosts
        .iter()
        .filter(|h| h.connection == Connection::Online)
        .filter_map(|h| h.agent_version.as_deref())
    {
        *tally.entry(v).or_default() += 1;
    }
    tally
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(b.0)))
        .map(|(v, _)| v)
}

/// Whether `a` and `b` name the same release (`v2.3.0` is `2.3.0`), as the
/// server compares them.
pub fn same_version(a: &str, b: &str) -> bool {
    a.trim().trim_start_matches('v') == b.trim().trim_start_matches('v')
}

/// The agents behind `target`, split by whether "Upgrade all" can reach them.
#[derive(Debug, Default, PartialEq)]
pub struct Behind<'a> {
    /// Connected and not already upgrading to `target`: asked to upgrade.
    pub upgradable: Vec<&'a HostSummary>,
    /// Offline: skipped until they reconnect.
    pub offline: Vec<&'a HostSummary>,
}

/// The fleet's agents not running `target`. Registrations awaiting approval
/// are not part of the fleet yet and are left out, as are agents already
/// upgrading to `target` (a failed upgrade counts as behind, so it is retried).
pub fn agents_behind<'a>(hosts: &'a [HostSummary], target: &str) -> Behind<'a> {
    let mut out = Behind::default();
    for h in hosts {
        let current = h
            .agent_version
            .as_deref()
            .is_some_and(|v| same_version(v, target));
        let upgrading = h.upgrade.as_ref().is_some_and(|u| {
            u.state == UpgradeState::Requested && same_version(&u.version, target)
        });
        if h.status == HostStatus::Pending || h.no_machine || current || upgrading {
            continue;
        }
        match h.connection {
            Connection::Online | Connection::Outdated => out.upgradable.push(h),
            Connection::Offline => out.offline.push(h),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use buckle_api::HealthSummary;
    use chrono::Utc;

    fn host(id: &str) -> HostSummary {
        HostSummary {
            standing: Default::default(),
            id: id.into(),
            kind: Default::default(),
            no_machine: false,
            cluster: None,
            status: HostStatus::Active,
            connection: Connection::Online,
            agent_labels: BTreeMap::new(),
            labels: BTreeMap::new(),
            effective_labels: BTreeMap::new(),
            reserved_labels: Vec::new(),
            verified_tags: None,
            groups: vec![],
            platform: None,
            arch: None,
            agent_version: Some("2.0.0".into()),
            applied_revision: None,
            health: HealthSummary::Healthy,
            health_at: None,
            drifted: false,
            drift_at: None,
            first_seen: Utc::now(),
            last_seen: Some(Utc::now()),
            notes: String::new(),
            upgrade: None,
            cluster_status: None,
            failing: Vec::new(),
            failed: Vec::new(),
        }
    }

    #[test]
    fn the_expected_version_is_the_servers_or_the_fleets_majority() {
        let mut old = host("b");
        old.agent_version = Some("1.9.0".into());
        let hosts = vec![host("a"), host("c"), old];
        assert_eq!(expected_version(&hosts, Some("2.1.0")), Some("2.1.0"));
        assert_eq!(expected_version(&hosts, None), Some("2.0.0"));
    }

    #[test]
    fn agents_behind_the_target_are_upgraded_when_reachable() {
        use Connection::{Offline, Online};
        use HostStatus::{Active, Paused, Pending};
        // `Some(online)` when the host is behind, `None` when it is left out.
        for (case, connection, status, running, upgrade, want) in [
            ("behind", Online, Active, "1.9.0", None, Some(true)),
            ("paused", Online, Paused, "1.9.0", None, Some(true)),
            (
                "failed upgrade",
                Online,
                Active,
                "1.9.0",
                Some(UpgradeState::Failed),
                Some(true),
            ),
            ("offline", Offline, Active, "1.9.0", None, Some(false)),
            ("current", Online, Active, "v2.1.0", None, None),
            (
                "upgrading",
                Online,
                Active,
                "1.9.0",
                Some(UpgradeState::Requested),
                None,
            ),
            ("pending", Online, Pending, "1.9.0", None, None),
        ] {
            let mut h = host(case);
            h.connection = connection;
            h.status = status;
            h.agent_version = Some(running.into());
            h.upgrade = upgrade.map(|state| buckle_api::AgentUpgrade {
                version: "2.1.0".into(),
                state,
                requested_at: Utc::now(),
                requested_by: "ben".into(),
                error: None,
            });
            let hosts = [h];
            let behind = agents_behind(&hosts, "2.1.0");
            assert_eq!(
                behind.upgradable.len(),
                usize::from(want == Some(true)),
                "{case}"
            );
            assert_eq!(
                behind.offline.len(),
                usize::from(want == Some(false)),
                "{case}"
            );
        }
    }
}
