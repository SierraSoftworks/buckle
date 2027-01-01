//! Which hosts the machines of a cluster are.
//!
//! A cluster's driver lists the machines that it runs on, by the names that
//! the cluster has for them. They are matched to the hosts by name. This
//! orders work and grants nothing: what a host may do to its node goes by the
//! target's `hosts` selector alone.

use crate::store::HostRecord;
use buckle_api::{Machine, TargetKind};
use std::collections::HashMap;
use std::sync::Arc;

/// `machines` with the host among `hosts` (with its facts) that each of them
/// is, where exactly one fits and no other machine is that one too.
pub fn link(machines: &[Machine], hosts: &[(HostRecord, Arc<serde_json::Value>)]) -> Vec<Machine> {
    // By the first label of every name that a host has.
    let mut known: HashMap<String, Vec<(&str, String)>> = HashMap::new();
    for (host, facts) in hosts {
        if host.kind != TargetKind::Host || !host.has_machine() {
            continue;
        }
        let reported = facts["net"]["hostname"].as_str();
        for name in [Some(host.id.as_str()), reported].into_iter().flatten() {
            let name = normal(name);
            let all = known.entry(first(&name).to_owned()).or_default();
            all.push((&host.id, name));
        }
    }
    let fits = |machine: &Machine| -> Vec<String> {
        let name = normal(&machine.name);
        let all = known.get(first(&name)).into_iter().flatten();
        let mut fits: Vec<String> = all
            .filter(|(_, other)| same(&name, other))
            .map(|(host, _)| (*host).to_owned())
            .collect();
        fits.sort();
        fits.dedup();
        fits
    };
    let fitting: Vec<Vec<String>> = machines.iter().map(fits).collect();
    let mut claims: HashMap<&String, usize> = HashMap::new();
    for host in fitting.iter().flatten() {
        *claims.entry(host).or_default() += 1;
    }
    let linked = machines.iter().zip(&fitting).map(|(machine, fits)| {
        let sole = match fits.as_slice() {
            [host] if claims.get(host) == Some(&1) => Some(host.clone()),
            _ => None,
        };
        Machine {
            unclear: match sole {
                Some(_) => Vec::new(),
                None => fits.clone(),
            },
            host: sole,
            ..machine.clone()
        }
    });
    linked.collect()
}

fn normal(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

fn first(name: &str) -> &str {
    name.split('.').next().unwrap_or(name)
}

/// Whether two names with the same first label may be one machine's: they are
/// equal, or one of them is short.
fn same(a: &str, b: &str) -> bool {
    a == b || !a.contains('.') || !b.contains('.')
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    fn host(id: &str, hostname: &str) -> (HostRecord, Arc<serde_json::Value>) {
        let host = HostRecord {
            issuer: None,
            subject: None,
            ..HostRecord::unknown(id, ("", ""), None, chrono::Utc::now())
        };
        let facts = serde_json::json!({"net": {"hostname": hostname}});
        (host, Arc::new(facts))
    }

    #[rstest]
    #[case::by_its_id(&["pi-1"], &[Some("pi-1")])]
    #[case::by_its_full_name(&["PI-1.tail.ts.net."], &[Some("pi-1")])]
    #[case::by_its_hostname(&["storage"], &[Some("nas")])]
    #[case::no_agent_there(&["lab-1", "pi-1"], &[None, Some("pi-1")])]
    #[case::of_another_domain(&["web.b.example"], &[None])]
    #[case::two_hosts_fit(&["web"], &[None])]
    #[case::two_machines_fit(&["nas", "storage"], &[None, None])]
    fn a_machine_is_the_one_host_that_its_name_fits(
        #[case] machines: &[&str],
        #[case] expected: &[Option<&str>],
    ) {
        let hosts = [
            host("pi-1", "pi-1"),
            host("nas", "storage"),
            host("web-1", "web.a.example"),
            host("web-2", "web.c.example"),
        ];
        let machines = machines.iter().map(|name| Machine {
            name: (*name).into(),
            ..Default::default()
        });
        let linked = link(&machines.collect::<Vec<_>>(), &hosts);
        let got: Vec<_> = linked.iter().map(|m| m.host.as_deref()).collect();
        assert_eq!(got, expected);
    }

    #[test]
    fn a_machine_that_is_not_linked_says_what_it_may_be() {
        let hosts = [
            host("web-1", "web.a.example"),
            host("web-2", "web.c.example"),
        ];
        let machine = Machine {
            name: "web".into(),
            ..Default::default()
        };
        assert_eq!(link(&[machine], &hosts)[0].unclear, ["web-1", "web-2"]);
    }
}
