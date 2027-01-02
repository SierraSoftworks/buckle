//! One unit by itself: what the repository says of it, and who needs it.

use crate::store::{Db, PlacementQuery};
use buckle_api::{Connection, UnitDetail, UnitLock, UnitState};
use buckle_core::engine::Revision;
use buckle_core::model::{Driver, Need, UnitId, WorkloadRemoval};
use std::collections::BTreeSet;

/// The unit `id`, by the reference revision and where it is now; `None` when
/// neither knows it.
pub fn detail(
    db: &Db<'_>,
    revision: Option<&Revision>,
    id: &UnitId,
) -> buckle_core::Result<Option<UnitDetail>> {
    let query = PlacementQuery {
        unit: Some(id.to_string()),
        limit: 1,
        ..Default::default()
    };
    let placed: Option<UnitState> = db.placements().units(&query)?.items.pop();
    let declared = revision.and_then(|revision| of(revision, id));
    if placed.is_none() && declared.is_none() {
        return Ok(None);
    }
    let mut detail = declared.unwrap_or_default();
    detail.unit = id.to_string();
    detail.drifted = db.placements().drifted(&detail.unit)?;
    detail.rollout = db.placements().told_by(&detail.unit)?;
    if let Some(placed) = placed {
        detail.standing = placed.standing;
        detail.targets = placed.targets;
        detail.counts = placed.counts;
    }
    if let Driver::Outside(_) = id.driver {
        for (target, lock) in crate::stacks::of_unit(db, &detail.unit)? {
            let holder = db.hosts().get(&lock.holder.host)?;
            let online = holder.is_some_and(|h| h.connection == Connection::Online);
            let lock = super::stacks::shown_lock(lock, online);
            detail.locks.push(UnitLock { target, lock });
        }
    }
    Ok(Some(detail))
}

fn of(revision: &Revision, id: &UnitId) -> Option<UnitDetail> {
    let lower = |policy: &dyn std::fmt::Debug| format!("{policy:?}").to_lowercase();
    let mut detail = match id.driver {
        Driver::Host => {
            let unit = revision.module(&id.id)?;
            UnitDetail {
                description: unit.config.description.clone(),
                needs: texts(&unit.needs()),
                manages: once(unit.config.tasks.iter().map(|t| t.kind.clone())),
                actions: crate::actions::of_host_unit(unit),
                ..Default::default()
            }
        }
        Driver::Nomad | Driver::Kubernetes | Driver::Outside(_) => {
            let unit = revision.workload(&id.id)?;
            if Some(unit.config.kind) != id.driver.cluster() {
                return None;
            }
            let resources = unit.config.resources.iter();
            UnitDetail {
                description: unit.config.description.clone(),
                needs: texts(&unit.needs()),
                manages: once(resources.map(|r| r.kind.as_str().to_owned())),
                removal: Some(match (id.driver, unit.config.removal) {
                    (Driver::Outside(_), WorkloadRemoval::Stop) => "remove".to_owned(),
                    (_, removal) => lower(&removal),
                }),
                actions: crate::actions::of_workload(unit),
                ..Default::default()
            }
        }
        Driver::Terraform => {
            let unit = revision.stack(&id.id)?;
            UnitDetail {
                description: unit.config.description.clone(),
                needs: texts(&unit.needs(revision)),
                removal: Some(lower(&unit.config.removal)),
                ..Default::default()
            }
        }
    };
    detail.declared = true;
    let needs_it = |needs: &[Need]| {
        needs.iter().any(|need| match need {
            Need::Unit(unit) | Need::Placement { unit, .. } => unit == id,
            _ => false,
        })
    };
    let hosts = revision.modules.iter();
    let hosts = hosts.map(|m| (Driver::Host, &m.config.name, m.needs()));
    let workloads = revision.workloads.iter();
    let workloads = workloads.map(|w| (w.config.kind.into(), &w.config.name, w.needs()));
    let stacks = revision.stacks.iter();
    let stacks = stacks.map(|s| (Driver::Terraform, &s.config.name, s.needs(revision)));
    let needed_by: BTreeSet<String> = hosts
        .chain(workloads)
        .chain(stacks)
        .filter(|(_, _, needs)| needs_it(needs))
        .map(|(driver, name, _)| format!("{driver}/{name}"))
        .collect();
    detail.needed_by = needed_by.into_iter().collect();
    let fleet = &revision.fleet.fleet;
    let clusters = fleet.clusters.iter().map(|(name, c)| (name, &c.needs));
    let runners = fleet.runners.iter().map(|(name, r)| (name, &r.needs));
    detail.needed_by_targets = clusters
        .chain(runners)
        .filter(|(_, needs)| needs_it(needs))
        .map(|(name, _)| name.clone())
        .collect();
    Some(detail)
}

fn texts(needs: &[Need]) -> Vec<String> {
    needs.iter().map(Need::to_string).collect()
}

/// `kinds` in order, each the first time only.
fn once(kinds: impl Iterator<Item = String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    kinds.filter(|k| seen.insert(k.clone())).collect()
}
