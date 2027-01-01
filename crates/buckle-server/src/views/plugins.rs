//! `GET /plugins`: the processes that offer drivers.

use crate::grpc::IdlePlugins;
use crate::source::cache::RevisionCache;
use crate::store::{HostRecord, Store};
use crate::workload;
use buckle_api::attention::OFFLINE_ATTENTION;
use buckle_api::{Connection, HostStatus, Plugin, State, Status};
use buckle_core::error::Result;
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, BTreeSet};

/// Every plugin that is connected or was, by name: the hosts' agents, those
/// that prove themselves with a token, and those that no target takes.
pub async fn list(
    store: &Store,
    revisions: &RevisionCache,
    idle: &IdlePlugins,
    now: DateTime<Utc>,
) -> Result<Vec<Plugin>> {
    let revision = super::reference_revision(store, revisions).await;
    let (hosts, serving, clusters) = store
        .read(|db| {
            let mut serving: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            let leased = db.hosts().clusters()?.into_iter();
            for row in leased.chain(db.hosts().stacks()?) {
                // A stack is a unit; its target is the one that it runs on.
                let target = row.stack.map_or(row.id, |stack| stack.runner);
                if let Some(plugin) = row.steward {
                    serving.entry(plugin).or_default().insert(target);
                }
            }
            Ok((db.hosts().list()?, serving, db.hosts().clusters()?))
        })
        .await?;
    let known = hosts
        .into_iter()
        .filter(|h| h.status != HostStatus::Pending);
    let known = known.map(|h| {
        let serves = serving.get(&h.id).into_iter().flatten().cloned();
        let serves: Vec<_> = serves.collect();
        let status = standing(&h, &serves, now);
        plugin(h, serves, status)
    });
    let specs = workload::specs(&clusters);
    let idle = idle.all().into_iter().map(|p| {
        // What would take it, had it the driver.
        let any = HostRecord {
            drivers: None,
            ..p.clone()
        };
        let fleet = workload::fleet_of(revision.as_deref());
        let wanted = fleet.map(|fleet| workload::served(&any, fleet, &specs));
        let why = match wanted.as_deref() {
            None | Some([]) => "Idle: no target’s `served_by` selects it".to_owned(),
            Some(all) => format!("Idle: it lacks the driver of {}", all.join(", ")),
        };
        plugin(p, Vec::new(), Status::new(State::Waiting, why))
    });
    let mut all: Vec<_> = known.chain(idle).collect();
    all.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(all)
}

fn standing(host: &HostRecord, serves: &[String], now: DateTime<Utc>) -> Status {
    let targets = match serves.len() {
        ..=3 => serves.join(", "),
        n => format!("{n} targets"),
    };
    if host.status == HostStatus::Paused {
        return Status::new(State::Off, "Paused");
    }
    match host.connection {
        Connection::Online if host.has_machine() && serves.is_empty() => {
            Status::new(State::Ok, "Connected")
        }
        Connection::Online if serves.is_empty() => {
            Status::new(State::Waiting, "Connected, and serves nothing now")
        }
        Connection::Online => Status::new(State::Ok, format!("Serves {targets}")),
        Connection::Outdated => Status::new(
            State::NeedsYou,
            "Upgrade this agent: it gets no work until then",
        ),
        Connection::Offline => {
            let away = |at: DateTime<Utc>| (now - at).num_seconds() > OFFLINE_ATTENTION;
            // Nobody waits for one that serves nothing.
            let matters = host.has_machine() || !serves.is_empty();
            let state = match host.last_seen.is_none_or(away) && matters {
                true => State::NeedsYou,
                false => State::Waiting,
            };
            Status::new(state, "Offline")
        }
    }
}

fn plugin(host: HostRecord, serves: Vec<String>, status: Status) -> Plugin {
    let selector = match host.workload() {
        Some((issuer, subject)) => {
            format!("plugin.issuer == {issuer:?} && plugin.subject == {subject:?}")
        }
        None => format!("plugin.host == {:?}", host.id),
    };
    Plugin {
        machine: host.has_machine(),
        name: host.id,
        version: host.agent_version,
        status,
        issuer: host.issuer,
        subject: host.subject,
        drivers: host.drivers.unwrap_or_default(),
        serves,
        selector,
        last_seen: host.last_seen,
    }
}
