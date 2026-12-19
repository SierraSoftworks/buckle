//! Rollouts as the API answers them: their pages, and what they change.
//!
//! What a rollout changes is the union of its targets' plans, which takes
//! reading every one. It is worked out once for a given set of plans: kept in
//! memory for the rollouts asked about last ([`Recent`]), and as a tally on
//! the rollout's row once it has ended.

use super::{ApiError, AppState};
use crate::rollout::view::{self, PlanViews};
use crate::store::{Db, PlanDoc, Progress, RolloutHostRecord, RolloutRecord, Store};
use buckle_api::{ChangeCounts, FleetPlan, PlanView, RolloutDetail, RolloutRuns, RolloutSummary};
use buckle_core::engine::Revision;
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// How much of a rollout an answer carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bodies {
    /// Everything, down to the diffs.
    Full,
    /// What changes and where, without the text of it.
    Outline,
}

/// What takes reading a rollout's plans, kept for the rollouts asked about
/// last.
#[derive(Default)]
pub struct Recent {
    unions: Kept<FleetPlan>,
    runs: Kept<RolloutRuns>,
}

/// One value per rollout, each with the key of what it was worked out from.
struct Kept<T>(Mutex<VecDeque<(String, String, Arc<T>)>>);

impl<T> Default for Kept<T> {
    fn default() -> Self {
        Self(Default::default())
    }
}

/// How many rollouts' values are kept.
const RECENT: usize = 4;

impl<T> Kept<T> {
    /// The value kept for `rollout` under `key`, or what `make` answers.
    fn get_or(
        &self,
        rollout: &str,
        key: String,
        make: impl FnOnce() -> buckle_core::Result<T>,
    ) -> buckle_core::Result<Arc<T>> {
        let lock = || self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((_, _, value)) = lock().iter().find(|(r, k, _)| r == rollout && *k == key) {
            return Ok(value.clone());
        }
        let value = Arc::new(make()?);
        let mut kept = lock();
        kept.retain(|(r, _, _)| r != rollout);
        kept.push_front((rollout.to_owned(), key, value.clone()));
        kept.truncate(RECENT);
        Ok(value)
    }
}

/// A target's labels as templates see them.
fn labels(
    db: &Db<'_>,
    id: &str,
    reference: Option<&Revision>,
) -> buckle_core::Result<std::collections::BTreeMap<String, String>> {
    let host = db.hosts().get(id)?;
    Ok(host
        .map(|h| match reference {
            Some(rev) => crate::fleet::effective_labels(&h, &rev.fleet),
            None => h.effective_labels(),
        })
        .unwrap_or_default())
}

/// The union of the plans of `hosts` for `revision`, with each host's facts
/// and labels for fact placeholders. Plans of another revision (the
/// stragglers stage plans the stable one) count as unplanned.
///
/// It is worked out when the plans change, with the facts as they are then:
/// a host reports new ones every few minutes, which says nothing about what
/// was planned from the earlier ones.
fn union(
    db: &Db<'_>,
    recent: &Recent,
    record: &RolloutRecord,
    hosts: &[RolloutHostRecord],
    plans: impl FnOnce() -> buckle_core::Result<Arc<PlanViews>>,
    reference: Option<&Revision>,
) -> buckle_core::Result<Arc<FleetPlan>> {
    let mut key = record.revision.clone();
    for h in hosts {
        let _ = write!(key, "\n{}", view::row_key(h));
        for doc in plans_of(h) {
            let _ = write!(key, " {}", doc.id());
        }
    }
    let ids: BTreeSet<&str> = hosts.iter().map(|h| h.host.as_str()).collect();
    let mut contexts = HashMap::new();
    for id in ids {
        let facts = db.hosts().latest_facts(id)?.map(|(facts, _)| facts);
        let labels = labels(db, id, reference)?;
        let _ = write!(key, "\n{id} {} {labels:?}", facts.is_some());
        contexts.insert(id, (facts.unwrap_or_default(), labels));
    }
    recent.unions.get_or(&record.id, key, || {
        let plans = plans()?;
        let input: Vec<buckle_api::FleetHost> = hosts
            .iter()
            .map(|h| {
                buckle_api::FleetHost {
                host: view::row_key(h),
                plan: view::rollout_plan(h, &plans)
                    .filter(|p| p.revision.is_empty() || p.revision == record.revision)
                    .map(Cow::into_owned),
                context: contexts
                    .get(h.host.as_str())
                    .map(|(facts, labels)| {
                        serde_json::json!({"id": h.host, "labels": labels, "facts": facts.as_ref()})
                    })
                    .unwrap_or_default(),
            }
            })
            .collect();
        Ok(FleetPlan::build(&input))
    })
}

/// The plan documents a row names: its current one, and those it applied in
/// earlier attempts and steps.
fn plans_of(h: &RolloutHostRecord) -> impl Iterator<Item = &PlanDoc> {
    let earlier = h.runtime.earlier.iter().filter_map(|a| a.plan.as_ref());
    h.plan.iter().chain(earlier)
}

/// Every target's run in the rollout `id`, trimmed to what it changes and
/// with its earlier attempts folded in.
pub async fn runs(state: &AppState, id: &str) -> Result<Arc<RolloutRuns>, ApiError> {
    let (id, recent) = (id.to_owned(), state.recent.clone());
    let runs = state
        .store
        .read(move |db| {
            let hosts = db.rollouts().hosts(&id)?;
            // The runs as far as they are, and the plans they follow.
            let mut key = db.runs().progress_of_rollout(&id)?;
            for h in &hosts {
                let _ = write!(key, "\n{} {}", view::row_key(h), h.updated_at);
                for doc in plans_of(h) {
                    let _ = write!(key, " {}", doc.id());
                }
            }
            recent.runs.get_or(&id, key, || runs_of(db, &id, &hosts))
        })
        .await?;
    Ok(runs)
}

fn runs_of(
    db: &Db<'_>,
    rollout: &str,
    hosts: &[RolloutHostRecord],
) -> buckle_core::Result<RolloutRuns> {
    let ids = db.runs().ids_for_rollout(rollout)?;
    let mut targets = Vec::new();
    for h in hosts {
        // The current plan's run, once it has one, then those of the plans
        // before it, newest first.
        let mut runs = Vec::new();
        for (attempt, digest) in std::iter::once((None, h.plan_digest.as_deref())).chain(
            h.runtime
                .earlier
                .iter()
                .rev()
                .map(|a| (Some(a.attempt), Some(a.digest.as_str()))),
        ) {
            let run = match digest.and_then(|d| ids.of_plan(&h.host, d)) {
                Some(run) => db.runs().get(&h.host, &run)?,
                None => None,
            };
            let run = match run {
                Some(run) => {
                    let events = db.runs().events(&run.id)?;
                    Some((run, events))
                }
                None => None,
            };
            runs.push((attempt, run));
        }
        targets.extend(crate::views::target_run(db, h, runs)?);
    }
    Ok(RolloutRuns { targets })
}

/// What a rollout changes: `None` until a host has planned.
fn tally(plan: &FleetPlan) -> Option<ChangeCounts> {
    (!plan.hosts.is_empty()).then(|| plan.changes())
}

/// The rollout `id`, as its page shows it.
pub async fn detail(state: &AppState, id: &str, bodies: Bodies) -> Result<RolloutDetail, ApiError> {
    let key = id.to_owned();
    let (record, hosts) = state
        .store
        .read(move |db| {
            let Some(r) = db.rollouts().get(&key)? else {
                return Ok(None);
            };
            Ok(Some((r, db.rollouts().hosts(&key)?)))
        })
        .await?
        .ok_or_else(|| ApiError::not_found(format!("No rollout '{id}'.")))?;
    let mut revisions = HashMap::new();
    for id in hosts.iter().map(|h| revision_of(&record, h)) {
        if !revisions.contains_key(id)
            && let Ok(rev) = state.revisions.load(id).await
        {
            revisions.insert(id.to_owned(), rev);
        }
    }
    // The limits are the revision's: one that no longer loads shows none.
    let own = state.revisions.load(&record.revision).await.ok();
    let reference = crate::views::reference_revision(&state.store, &state.revisions).await;
    let recent = state.recent.clone();
    let mut detail = state
        .store
        .read(move |db| {
            let approvals = db.approvals().for_rollout(&record.id)?;
            let audit = db.audit().for_subject(&record.id, 200)?;
            let mut detail = view::detail(&record, &hosts, &approvals, &audit);
            let run_ids = db.runs().ids_for_rollout(&record.id)?;
            for h in detail.phases.iter_mut().flat_map(|p| p.hosts.iter_mut()) {
                if h.run_id.is_none() {
                    h.run_id =
                        run_ids.get(&h.host, h.workload.as_deref(), h.plan_digest.as_deref());
                }
                for a in &mut h.earlier {
                    a.run_id = run_ids.of_plan(&h.host, &a.digest);
                }
            }
            // The audit trail comes newest first; the timeline reads oldest
            // first, so live entries append.
            detail.events.reverse();
            let plans = Arc::new(PlanViews::of(db, &hosts)?);
            let fleet = union(
                db,
                &recent,
                &record,
                &hosts,
                || Ok(plans.clone()),
                reference.as_deref(),
            )?;
            detail.summary.changes = tally(&fleet);
            match bodies {
                Bodies::Full => {
                    detail.fleet = Some(Arc::unwrap_or_clone(fleet));
                    view::fill_plans(&mut detail, &hosts, &plans);
                }
                Bodies::Outline => {
                    detail.fleet = Some(fleet.outline());
                    view::fill_outlines(&mut detail, &hosts, &plans);
                }
            }
            fill_health_checks(db, &record, &hosts, &plans, &revisions, &mut detail)?;
            if let Some(revision) = &own {
                detail.limits = crate::rollout::limits::view(revision, &hosts);
            }
            Ok(detail)
        })
        .await?;
    detail.summary = state.link_rollout(detail.summary);
    Ok(detail)
}

/// The revision a row is moving to: the rollout's, or the stable one in the
/// stragglers stage.
fn revision_of<'a>(record: &'a RolloutRecord, h: &'a RolloutHostRecord) -> &'a str {
    match h.runtime.revision.is_empty() {
        true => &record.revision,
        false => &h.runtime.revision,
    }
}

/// Fills each phase's health gate: the required checks of the modules its
/// hosts apply, each host judged against the revision it is moving to.
fn fill_health_checks(
    db: &Db<'_>,
    record: &RolloutRecord,
    hosts: &[RolloutHostRecord],
    plans: &PlanViews,
    revisions: &HashMap<String, Arc<Revision>>,
    detail: &mut RolloutDetail,
) -> buckle_core::Result<()> {
    let plans: HashMap<&str, Option<Cow<'_, PlanView>>> = hosts
        .iter()
        .map(|h| (h.host.as_str(), view::rollout_plan(h, plans)))
        .collect();
    // Hosts without a plan are judged by their labels and facts.
    let mut contexts = HashMap::new();
    for (&id, _) in plans.iter().filter(|(_, p)| p.is_none()) {
        if let Some(h) = db.hosts().get(id)? {
            contexts.insert(id, (h, db.hosts().facts_or_null(id)?));
        }
    }
    for phase in &mut detail.phases {
        let mut checks: Vec<String> = Vec::new();
        for entry in &phase.hosts {
            let Some(row) = hosts.iter().find(|h| h.host == entry.host) else {
                continue;
            };
            let Some(revision) = revisions.get(revision_of(record, row)) else {
                continue;
            };
            let selected = crate::views::selected_modules(
                revision,
                plans.get(row.host.as_str()).and_then(|p| p.as_deref()),
                contexts.get(row.host.as_str()).map(|(h, f)| (h, f)),
            );
            for check in
                crate::views::required_checks(revision, selected.iter().map(String::as_str))
            {
                if !checks.contains(&check) {
                    checks.push(check);
                }
            }
        }
        phase.health_checks = checks;
    }
    Ok(())
}

/// The summaries of `records`, each with how far it is and what it changes.
pub async fn summaries(
    state: &AppState,
    records: Vec<RolloutRecord>,
) -> Result<Vec<RolloutSummary>, ApiError> {
    let known = state
        .store
        .read(move |db| {
            records
                .into_iter()
                .map(|r| {
                    let progress: Progress = db.rollouts().progress(&r.id)?;
                    let changes = db.rollouts().changes(&r.id)?;
                    Ok((r, progress, changes))
                })
                .collect::<buckle_core::Result<Vec<_>>>()
        })
        .await?;
    let mut out = Vec::new();
    for (record, progress, changes) in known {
        let mut summary = view::summary(&record, progress);
        summary.changes = match changes {
            Some(changes) => changes,
            None => tally_of(state, record).await?,
        };
        out.push(state.link_rollout(summary));
    }
    Ok(out)
}

/// What `record` changes, from its plans; kept on its row once it has ended.
async fn tally_of(
    state: &AppState,
    record: RolloutRecord,
) -> Result<Option<ChangeCounts>, ApiError> {
    let reference = crate::views::reference_revision(&state.store, &state.revisions).await;
    let (id, ended) = (record.id.clone(), record.is_terminal());
    let recent = state.recent.clone();
    let changes = state
        .store
        .read(move |db| {
            let hosts = db.rollouts().hosts(&record.id)?;
            let plans = || PlanViews::of(db, &hosts).map(Arc::new);
            let plan = union(db, &recent, &record, &hosts, plans, reference.as_deref())?;
            Ok(tally(&plan))
        })
        .await?;
    if ended {
        state
            .store
            .call(move |db| db.rollouts().set_changes(&id, changes))
            .await?;
    }
    Ok(changes)
}

/// Works out what the rollouts that ended before their rows kept it
/// changed, newest first, so that no listing has to.
pub async fn tally_ended(state: actix_web::web::Data<AppState>, cancel: CancellationToken) {
    let ids = untallied(&state.store).await;
    if ids.is_empty() {
        return;
    }
    tracing::info!(
        rollouts = ids.len(),
        "working out what earlier rollouts changed, once"
    );
    for id in ids {
        if cancel.is_cancelled() {
            return;
        }
        let key = id.clone();
        let record = state.store.read(move |db| db.rollouts().get(&key)).await;
        let done = match record {
            Ok(Some(record)) => tally_of(&state, record).await.map(|_| ()),
            Ok(None) => Ok(()),
            Err(e) => Err(e.into()),
        };
        if let Err(e) = done {
            tracing::warn!(buckle.rollout = %id, error = ?e, "what a rollout changed could not be worked out");
        }
    }
}

async fn untallied(store: &Store) -> Vec<String> {
    store
        .read(|db| db.rollouts().untallied())
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, "the rollouts without a tally could not be listed");
            Vec::new()
        })
}
