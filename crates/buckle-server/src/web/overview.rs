//! `GET /overview`: everything the Overview shows, in one answer.
//!
//! The answer is worked out once for each state of the store and served
//! ready-made until the store next changes, however many ask; an unchanged
//! one is not sent again (`ETag`).

use super::rollouts::{self, Bodies};
use super::{ApiError, AppState};
use crate::store::kv::keys;
use crate::store::{Db, PlacementQuery};
use actix_web::http::header;
use actix_web::web::Bytes;
use actix_web::{HttpRequest, HttpResponse};
use buckle_api::attention::OFFLINE_ATTENTION;
use buckle_api::{AgentUpgrade, Connection, Fleet, Overview, State, StateCount};
use chrono::{DateTime, Duration, Utc};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// How many of the newest revisions it shows.
const REVISIONS: u32 = 5;

/// The answer as last worked out.
#[derive(Default)]
pub struct Snapshot(tokio::sync::Mutex<Option<Ready>>);

struct Ready {
    /// What the server knew then: the store's version, and the agent
    /// upgrades in progress, which it keeps in memory.
    at: (u64, BTreeMap<String, AgentUpgrade>),
    /// When a host will have been offline for long enough to ask for
    /// someone, which changes the answer by itself.
    until: Option<DateTime<Utc>>,
    body: Bytes,
    etag: String,
}

/// Answers `req` with the overview as it stands now.
pub async fn respond(state: &AppState, req: &HttpRequest) -> Result<HttpResponse, ApiError> {
    let (body, etag) = {
        // Those who ask while it is worked out wait for that answer.
        let mut ready = state.overview.0.lock().await;
        let at = (state.store.version(), state.upgrades.all());
        match &*ready {
            Some(r) if r.at == at && r.until.is_none_or(|until| Utc::now() <= until) => {
                (r.body.clone(), r.etag.clone())
            }
            _ => {
                let now = Utc::now();
                let overview = build(state).await?;
                let until = lapses(&overview, now);
                let body = serde_json::to_vec(&overview).map_err(|e| {
                    buckle_core::error::wrap_system(
                        e,
                        "The overview could not be serialised.",
                        &["Report this issue with the server logs."],
                    )
                })?;
                let etag = format!("\"{}\"", hex::encode(&Sha256::digest(&body)[..16]));
                let body = Bytes::from(body);
                *ready = Some(Ready {
                    at,
                    until,
                    body: body.clone(),
                    etag: etag.clone(),
                });
                (body, etag)
            }
        }
    };
    let known = req
        .headers()
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .any(|t| t.trim().trim_start_matches("W/") == etag)
        });
    let mut response = match known {
        true => HttpResponse::NotModified(),
        false => HttpResponse::Ok(),
    };
    response
        .insert_header((header::ETAG, etag))
        // The browser asks every time, and is told when nothing changed.
        .insert_header((header::CACHE_CONTROL, "private, no-cache"));
    if known {
        return Ok(response.finish());
    }
    Ok(response.content_type("application/json").body(body))
}

/// The first moment at which a host now offline asks for someone.
fn lapses(overview: &Overview, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let hosts = overview.fleet.hosts.iter();
    hosts
        .filter(|h| h.connection == Connection::Offline)
        .filter_map(|h| Some(h.last_seen? + Duration::seconds(OFFLINE_ATTENTION)))
        .filter(|at| *at > now)
        .min()
}

/// The units on any target, by state.
pub(super) fn unit_counts(db: &Db<'_>) -> buckle_core::Result<Vec<StateCount>> {
    let first = PlacementQuery {
        limit: 1,
        ..Default::default()
    };
    Ok(db.placements().units(&first)?.counts)
}

/// The targets of every driver, by state: those of `fleet`, and where
/// Terraform units go, which are no record of their own.
pub(super) async fn target_counts(
    state: &AppState,
    fleet: &Fleet,
) -> Result<Vec<StateCount>, ApiError> {
    let reference = crate::views::reference_revision_synced(&state.store, &state.revisions).await;
    let runners = state
        .store
        .read(move |db| Ok(crate::views::stacks::list(db, reference.as_deref())?.runners))
        .await?;
    let standing = fleet.hosts.iter().chain(&fleet.clusters);
    let states: Vec<State> = standing
        .map(|t| t.standing.state)
        .chain(runners.iter().map(|r| r.standing.state))
        .collect();
    let count = |state| StateCount {
        state,
        count: states.iter().filter(|s| **s == state).count() as u32,
    };
    let counts = State::ALL.into_iter().map(count);
    Ok(counts.filter(|c| c.count > 0).collect())
}

async fn build(state: &AppState) -> Result<Overview, ApiError> {
    let fleet = super::routes::fleet_of(state).await?;
    let active = fleet.active_rollout.clone();
    let targets = target_counts(state, &fleet).await?;
    let (latest, paused, units) = state
        .store
        .read(move |db| {
            let newest = db.rollouts().list(1, 0)?.into_iter().next();
            Ok((newest.map(|r| r.id), db.paused().list()?, unit_counts(db)?))
        })
        .await?;
    let rollout = match active.or(latest) {
        Some(id) => Some(rollouts::detail(state, &id, Bodies::Outline).await?),
        None => None,
    };
    // Beside the newest revisions, the ones the page points at.
    let named = rollout.as_ref().map(|r| r.summary.revision.clone());
    let (revisions, records, total) = state
        .store
        .read(move |db| {
            let mut revisions = db.revisions().list(REVISIONS, 0)?;
            let stable = db.kv().get(keys::STABLE_REVISION)?;
            for id in named.iter().chain(&stable) {
                if !revisions.iter().any(|r| r.id == *id)
                    && let Some(r) = db.revisions().get(id)?
                {
                    revisions.push(r);
                }
            }
            revisions.sort_by_key(|r| std::cmp::Reverse(r.created_at));
            let mut out = Vec::new();
            let mut records = Vec::new();
            for r in &revisions {
                let rollout = db.rollouts().latest_for_revision(&r.id)?;
                let is_stable = stable.as_deref() == Some(r.id.as_str());
                let id = rollout.as_ref().map(|r| r.id.clone());
                out.push(crate::source::summary(r, is_stable, id));
                records.extend(rollout);
            }
            Ok((out, records, db.revisions().count()?))
        })
        .await?;
    Ok(Overview {
        fleet,
        targets,
        units,
        rollout,
        revisions,
        rollouts: rollouts::summaries(state, records).await?,
        revisions_total: total,
        paused,
    })
}
