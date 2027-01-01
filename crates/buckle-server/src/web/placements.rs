//! Lists of what is now, a page at a time, and what changed since a page was
//! last told. Both read the current state alone: no plan, no history.

use super::{ApiError, AppState};
use crate::store::{Changed, PlacementQuery, RolloutRecord};
use actix_web::{HttpResponse, web};
use buckle_api::{Changes, Gone, PlacementList, State, TargetKind, UnitList};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::sync::OnceLock;

/// What one page holds at most, and unless it asks for fewer.
const PAGE: u32 = 100;

/// More changes than this are a page to load again.
const MOST_CHANGES: u32 = 500;

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ListQuery {
    target: Option<String>,
    unit: Option<String>,
    driver: Option<String>,
    state: Option<State>,
    /// Part of a unit's path or a target's name.
    q: Option<String>,
    /// `unit`, or the most pressing first.
    sort: Option<String>,
    after: Option<String>,
    limit: Option<u32>,
}

impl ListQuery {
    fn read(self) -> Result<PlacementQuery, ApiError> {
        let by_unit = match self.sort.as_deref() {
            None | Some("" | "state") => false,
            Some("unit") => true,
            Some(other) => {
                return Err(ApiError::bad_request(format!(
                    "The list cannot be sorted by '{other}'; use 'state' or 'unit'."
                )));
            }
        };
        let after = self.after.filter(|a| !a.is_empty());
        let after = match after.as_deref().map(Cursor::read) {
            Some(None) => {
                return Err(ApiError::bad_request(
                    "'after' is not the 'next' of an earlier page.",
                ));
            }
            after => after.flatten(),
        };
        let given = |v: Option<String>| v.filter(|v| !v.trim().is_empty());
        Ok(PlacementQuery {
            target: given(self.target),
            unit: given(self.unit),
            driver: given(self.driver),
            text: given(self.q).map(|q| q.trim().to_owned()),
            state: self.state,
            by_unit,
            after,
            limit: self.limit.unwrap_or(PAGE).clamp(1, PAGE),
        })
    }
}

/// Where a page ended: the state, the unit and the target of its last row.
struct Cursor;

impl Cursor {
    fn write(state: State, unit: &str, target: &str) -> String {
        // The list goes by the row that a Terraform unit has of its own.
        let own = unit
            .strip_prefix("terraform/")
            .map(buckle_core::stacks::target);
        let target = own.as_deref().unwrap_or(target);
        format!("{}~{unit}~{target}", state as u8)
    }

    fn read(cursor: &str) -> Option<(State, String, String)> {
        let mut parts = cursor.splitn(3, '~');
        let rank: u8 = parts.next()?.parse().ok()?;
        let state = State::ALL.into_iter().find(|s| *s as u8 == rank)?;
        Some((state, parts.next()?.to_owned(), parts.next()?.to_owned()))
    }
}

/// `GET /placements`.
pub async fn placements(state: &AppState, query: ListQuery) -> Result<HttpResponse, ApiError> {
    let query = query.read()?;
    let limit = query.limit as usize;
    let page = state
        .store
        .read(move |db| db.placements().list(&query))
        .await?;
    let last = page.items.last().filter(|_| page.items.len() == limit);
    Ok(HttpResponse::Ok().json(PlacementList {
        next: last.map(|p| Cursor::write(p.standing.state, &p.unit, &p.target)),
        items: page.items,
        counts: page.counts,
    }))
}

/// `GET /units`.
pub async fn units(state: &AppState, query: ListQuery) -> Result<HttpResponse, ApiError> {
    let query = query.read()?;
    let limit = query.limit as usize;
    let (page, drivers) = state
        .store
        .read(move |db| Ok((db.placements().units(&query)?, db.placements().drivers()?)))
        .await?;
    let last = page.items.last().filter(|_| page.items.len() == limit);
    Ok(HttpResponse::Ok().json(UnitList {
        next: last.map(|u| Cursor::write(u.standing.state, &u.unit, "")),
        drivers,
        items: page.items,
        counts: page.counts,
    }))
}

#[derive(Deserialize)]
pub struct SinceQuery {
    #[serde(default)]
    since: String,
}

/// Tells this server's numbers from those of another start, which may have
/// begun from an older copy of the database.
fn epoch() -> &'static str {
    static EPOCH: OnceLock<String> = OnceLock::new();
    EPOCH.get_or_init(|| hex::encode(&uuid::Uuid::new_v4().as_bytes()[..4]))
}

/// `GET /changes`.
pub async fn changes(
    state: &AppState,
    query: web::Query<SinceQuery>,
) -> Result<HttpResponse, ApiError> {
    let since = query
        .since
        .split_once('.')
        .filter(|(of, _)| *of == epoch())
        .and_then(|(_, seq)| seq.parse::<i64>().ok());
    // The number comes first: what changes while this answers is told again.
    let (latest, changed) = state
        .store
        .read(move |db| {
            let latest = db.changes().latest()?;
            let changed = match since.filter(|since| *since <= latest) {
                Some(since) => Some(db.changes().since(since, MOST_CHANGES + 1)?),
                None => None,
            };
            Ok((latest, changed))
        })
        .await?;
    let mut answer = Changes {
        next: format!("{}.{latest}", epoch()),
        ..Default::default()
    };
    let Some(changed) = changed.filter(|c| c.len() <= MOST_CHANGES as usize) else {
        answer.reset = true;
        return Ok(HttpResponse::Ok().json(answer));
    };
    let mut targets = BTreeSet::new();
    let mut rollouts: Vec<RolloutRecord> = Vec::new();
    let (placements, found, mut gone) = state
        .store
        .read(move |db| {
            let (mut placements, mut gone) = (Vec::new(), Vec::new());
            for what in changed {
                match what {
                    Changed::Placement { target, unit } => {
                        match db.placements().state(&target, &unit)? {
                            Some(found) => placements.push(found),
                            None => gone.push(Gone::Placement { target, unit }),
                        }
                    }
                    Changed::Target(id) => {
                        targets.insert(id);
                    }
                    Changed::Rollout(id) => match db.rollouts().get(&id)? {
                        Some(found) => rollouts.push(found),
                        None => gone.push(Gone::Rollout { id }),
                    },
                }
            }
            Ok((placements, (targets, rollouts), gone))
        })
        .await?;
    let (targets, rollouts) = found;
    answer.placements = placements;
    if !targets.is_empty() {
        for kind in [None, Some(TargetKind::Stack)] {
            let found = super::routes::summaries_of(state, kind, Some(&targets)).await?;
            answer.targets.extend(found);
        }
        let known: BTreeSet<&str> = answer.targets.iter().map(|t| t.id.as_str()).collect();
        let missing = targets.iter().filter(|id| !known.contains(id.as_str()));
        gone.extend(missing.map(|id| Gone::Target { id: id.clone() }));
    }
    if !answer.targets.is_empty() || gone.iter().any(|g| matches!(g, Gone::Target { .. })) {
        let fleet = super::routes::fleet_of(state).await?;
        answer.target_counts = Some(super::overview::target_counts(state, &fleet).await?);
    }
    if !answer.placements.is_empty() || gone.iter().any(|g| matches!(g, Gone::Placement { .. })) {
        answer.unit_counts = Some(state.store.read(super::overview::unit_counts).await?);
    }
    answer.rollouts = super::rollouts::summaries(state, rollouts).await?;
    answer.gone = gone;
    Ok(HttpResponse::Ok().json(answer))
}
