//! How Terraform stacks stand, from what the server knows: their rows, its
//! records of their states and locks, and the rollout in progress.

use crate::rollout::view;
use crate::stacks::{Published, Recorded, recorded};
use crate::store::{Db, HostRecord};
use crate::targets::{runner_hosts, runner_lacks, stack_name, without_runner};
use buckle_api::Stands as _;
use buckle_api::{
    Connection, HostRolloutState, RunnerHost, StackDetail, StackList, StackLock, StackOutputView,
    StackRollout, StackRunner, StackState, StackStateRef, StackSummary, State, StateCount,
};
use buckle_core::engine::Revision;
use buckle_core::model::{Driver, Need, UnitId};
use buckle_core::stacks::{OutputRef, StackOutput};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

type Targets = Vec<(HostRecord, Arc<serde_json::Value>)>;

/// The hosts, with the facts each last reported.
fn hosts(db: &Db<'_>) -> buckle_core::Result<Targets> {
    let mut out = Vec::new();
    for host in db.hosts().list()? {
        let facts = db.hosts().facts_or_null(&host.id)?;
        out.push((host, facts));
    }
    Ok(out)
}

/// How each stack stands, by target id: the fleet's row of a stack knows
/// neither its lock nor its rollout.
pub fn standings(
    db: &Db<'_>,
    revision: Option<&Revision>,
) -> buckle_core::Result<BTreeMap<String, buckle_api::Status>> {
    let stacks = list(db, revision)?.stacks.into_iter();
    Ok(stacks
        .map(|s| (buckle_core::stacks::target(&s.name), s.standing))
        .collect())
}

/// Every stack, and the runners `revision` (the reference one) declares.
pub fn list(db: &Db<'_>, revision: Option<&Revision>) -> buckle_core::Result<StackList> {
    let rows = db.hosts().stacks()?;
    let runners = revision.map(|r| &r.fleet.fleet.runners);
    if rows.is_empty() && runners.is_none_or(|r| r.is_empty()) {
        return Ok(StackList::default());
    }
    let hosts = hosts(db)?;
    let mut records = recorded(db)?;
    let mut rollouts = rollouts(db)?;
    let mut stacks = Vec::new();
    for row in rows {
        let name = stack_name(&row).to_owned();
        let record = records.remove(&name).unwrap_or_default();
        let rollout = rollouts.remove(&row.id);
        stacks.push(summary(db, row, record, rollout, revision, &hosts)?);
    }
    let runners = revision
        .into_iter()
        .flat_map(|r| r.fleet.fleet.runners.iter().map(move |(n, d)| (r, n, d)))
        .map(|(revision, name, declared)| {
            let on_it = || stacks.iter().filter(|s| s.info.runner == *name);
            let counts = State::ALL.into_iter().map(|state| StateCount {
                state,
                count: on_it().filter(|s| s.standing.state == state).count() as u32,
            });
            StackRunner {
                standing: Default::default(),
                counts: counts.filter(|c| c.count > 0).collect(),
                name: name.clone(),
                description: declared.description.clone(),
                selector: declared
                    .served_by
                    .as_ref()
                    .map_or_else(String::new, |f| f.raw().to_owned()),
                parallel: declared.parallel,
                applying: on_it()
                    .filter(|s| {
                        let entry = s.rollout.as_ref().map(|r| r.entry.state);
                        entry == Some(HostRolloutState::Applying)
                    })
                    .map(|s| s.name.clone())
                    .collect(),
                hosts: runner_hosts(declared.served_by.as_ref(), &revision.fleet, &hosts)
                    .map(|(host, facts)| RunnerHost {
                        id: host.id.clone(),
                        opentofu: facts
                            .pointer("/opentofu/version")
                            .and_then(|v| v.as_str())
                            .map(str::to_owned),
                        problem: lacks(host, facts),
                    })
                    .collect(),
            }
            .stand()
        })
        .collect();
    Ok(StackList { stacks, runners })
}

/// What keeps `host` from running a stack, as far as its row says.
fn lacks(host: &HostRecord, facts: &Arc<serde_json::Value>) -> Option<String> {
    runner_lacks(host, facts, host.connection == Connection::Online)
}

/// The newest live rollout each stack is part of, by target id.
fn rollouts(db: &Db<'_>) -> buckle_core::Result<BTreeMap<String, StackRollout>> {
    let mut out = BTreeMap::new();
    for record in db.rollouts().live()? {
        if !record.is_active() && !record.runtime.stragglers_open {
            continue;
        }
        let rows: Vec<_> = db
            .rollouts()
            .hosts(&record.id)?
            .into_iter()
            .filter(|h| h.runtime.stack.is_some())
            .collect();
        if rows.is_empty() {
            continue;
        }
        let approvals = db.approvals().for_rollout(&record.id)?;
        for row in &rows {
            let entry = view::host(&record, row, &approvals);
            if !record.is_active() && row.state.finished() {
                continue;
            }
            out.insert(
                row.host.clone(),
                StackRollout {
                    id: record.id.clone(),
                    name: buckle_api::rollout_name(&record.id),
                    revision: record.revision.clone(),
                    phase: row.phase.clone(),
                    entry,
                },
            );
        }
    }
    Ok(out)
}

/// `lock` as the API has it; `online` is whether its holder is connected.
pub(super) fn shown_lock(lock: crate::stacks::Lock, online: bool) -> StackLock {
    StackLock {
        online,
        host: lock.holder.host,
        operation: lock.operation,
        since: lock.since,
        finished: lock.finished,
        unsure: lock.unsure,
    }
}

fn summary(
    db: &Db<'_>,
    row: HostRecord,
    record: Recorded,
    rollout: Option<StackRollout>,
    revision: Option<&Revision>,
    hosts: &Targets,
) -> buckle_core::Result<StackSummary> {
    let name = stack_name(&row).to_owned();
    let info = row.stack.clone().unwrap_or_default();
    let waiting = revision.and_then(|revision| {
        let selector = crate::fleet::stored_trust(&info.runner_hosts, &revision.fleet)?;
        without_runner(&info.runner, &selector, &revision.fleet, hosts, lacks)
    });
    let applied = db.placements().of(&row.id)?.pop();
    let online = |id: &str| {
        hosts
            .iter()
            .any(|(h, _)| h.id == id && h.connection == Connection::Online)
    };
    let path = UnitId::new(Driver::Terraform, &name).to_string();
    let listed = db.placements().state(&row.id, &path)?;
    let summary = StackSummary {
        standing: Default::default(),
        listed: listed.map(|p| p.standing),
        declared: revision.is_some_and(|r| r.stack(&name).is_some()),
        health: row.health,
        health_at: row.health_at,
        drift: match row.drifted {
            true => db.drift().for_host(&row.id)?,
            false => Vec::new(),
        },
        drift_at: row.drift_at,
        applied_at: applied.and_then(|a| a.at),
        applied_revision: row.applied_revision,
        state: record.latest.map(|v| StackStateRef {
            generation: v.generation,
            serial: v.serial,
        }),
        resources: record.history.resources.map(|r| r.len() as u32),
        lock: record.lock.map(|l| {
            let online = online(&l.holder.host);
            shown_lock(l, online)
        }),
        host: row.steward,
        waiting,
        rollout,
        notes: row.notes,
        info,
        name,
    };
    Ok(summary.stand())
}

/// Stack `name` with all there is to say about it; `None` when there is no
/// such stack.
pub fn detail(
    db: &Db<'_>,
    name: &str,
    revision: Option<&Revision>,
    published: Option<&Published>,
    store: Option<String>,
) -> buckle_core::Result<Option<StackDetail>> {
    let Some(row) = db
        .hosts()
        .target(&buckle_core::stacks::target(name))?
        .filter(|r| r.stack.is_some())
    else {
        return Ok(None);
    };
    let record = recorded(db)?.remove(name).unwrap_or_default();
    let rollout = rollouts(db)?.remove(&row.id);
    let history = record.history.clone();
    let summary = summary(db, row, record, rollout, revision, &hosts(db)?)?;
    let (readers, needed_by) = revision.map(|r| readers(r, name)).unwrap_or_default();
    let mut outputs: BTreeMap<String, StackOutputView> = readers
        .into_iter()
        .map(|(output, readers)| {
            let view = StackOutputView {
                name: output.clone(),
                readers,
                ..Default::default()
            };
            (output, view)
        })
        .collect();
    if let Some(known) = published.and_then(|p| p.stack(name)) {
        for (output, value) in known.outputs().stack(name).into_iter().flatten() {
            let view = outputs
                .entry(output.clone())
                .or_insert_with(|| StackOutputView {
                    name: output.clone(),
                    ..Default::default()
                });
            match value {
                StackOutput::Value(v) => view.value = Some(v.clone()),
                StackOutput::Sensitive => {
                    let secret = OutputRef::new(name, output).secret_name();
                    view.fingerprint = known.get(&secret).map(|s| s.fingerprint().to_string());
                }
            }
        }
    }
    let needs = revision.and_then(|r| Some(r.stack(name)?.needs(r)));
    Ok(Some(StackDetail {
        summary,
        outputs: outputs.into_values().collect(),
        needs: needs
            .unwrap_or_default()
            .iter()
            .map(Need::to_string)
            .collect(),
        needed_by,
        addresses: history.resources.unwrap_or_default(),
        states: history
            .runs
            .into_iter()
            .map(|r| StackState {
                state: StackStateRef {
                    generation: r.generation,
                    serial: r.serial,
                },
                at: r.at,
                operation: r.operation,
                host: r.host,
                revision: r.revision,
                resources: r.resources,
            })
            .collect(),
        store,
    }))
}

/// The paths of what in `revision` reads each output of stack `name`, and of
/// what needs the stack at all.
fn readers(revision: &Revision, name: &str) -> (BTreeMap<String, Vec<String>>, Vec<String>) {
    let stacks = revision.stacks.iter().map(|s| {
        (
            Driver::Terraform,
            &s.config.name,
            s.reads(),
            s.needs(revision),
        )
    });
    let modules = revision
        .modules
        .iter()
        .map(|m| (Driver::Host, &m.config.name, m.reads(), m.needs()));
    let workloads = revision
        .workloads
        .iter()
        .map(|w| (w.config.kind.into(), &w.config.name, w.reads(), w.needs()));
    let mut outputs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut needed_by = BTreeSet::new();
    for (driver, reader, reads, needs) in stacks.chain(modules).chain(workloads) {
        let reader = format!("{driver}/{reader}");
        for output in reads.into_iter().filter(|r| r.stack == name) {
            outputs
                .entry(output.output)
                .or_default()
                .push(reader.clone());
        }
        if needs.iter().any(|n| n.on(Driver::Terraform) == Some(name)) {
            needed_by.insert(reader);
        }
    }
    (outputs, needed_by.into_iter().collect())
}
