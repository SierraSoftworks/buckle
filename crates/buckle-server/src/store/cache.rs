//! What the store keeps parsed in memory: documents too large to parse on
//! every read that rarely (facts) or never (plans) change. Each entry is
//! keyed by what identifies its version, so a stale one is never served.

use buckle_api::PlanView;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

/// How much plan text the cached views may come from.
const PLAN_BYTES: usize = 64 * 1024 * 1024;

#[derive(Default)]
pub struct Caches {
    /// Each target's facts, with when they were collected (as stored).
    facts: Mutex<HashMap<String, (String, Arc<Value>)>>,
    plans: Mutex<PlanViews>,
}

#[derive(Default)]
struct PlanViews {
    views: HashMap<String, CachedPlan>,
    bytes: usize,
    clock: u64,
}

struct CachedPlan {
    view: Arc<PlanView>,
    bytes: usize,
    used: u64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Caches {
    /// The facts of `target` collected at `at`.
    pub(super) fn facts(&self, target: &str, at: &str) -> Option<Arc<Value>> {
        lock(&self.facts)
            .get(target)
            .filter(|(known, _)| known == at)
            .map(|(_, facts)| facts.clone())
    }

    pub(super) fn keep_facts(&self, target: &str, at: String, facts: Arc<Value>) {
        lock(&self.facts).insert(target.to_owned(), (at, facts));
    }

    pub(super) fn forget_facts(&self, target: &str) {
        lock(&self.facts).remove(target);
    }

    pub(super) fn plan(&self, id: &str) -> Option<Arc<PlanView>> {
        let mut plans = lock(&self.plans);
        plans.clock += 1;
        let now = plans.clock;
        let hit = plans.views.get_mut(id)?;
        hit.used = now;
        Some(hit.view.clone())
    }

    /// Keeps `view`, made from `bytes` of text, dropping the least recently
    /// used ones to stay within [`PLAN_BYTES`].
    pub(super) fn keep_plan(&self, id: &str, bytes: usize, view: Arc<PlanView>) {
        let mut plans = lock(&self.plans);
        plans.clock += 1;
        let used = plans.clock;
        let entry = CachedPlan { view, bytes, used };
        plans.bytes += bytes;
        if let Some(old) = plans.views.insert(id.to_owned(), entry) {
            plans.bytes -= old.bytes;
        }
        while plans.bytes > PLAN_BYTES && plans.views.len() > 1 {
            let Some(oldest) = plans
                .views
                .iter()
                .min_by_key(|(_, p)| p.used)
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            if let Some(old) = plans.views.remove(&oldest) {
                plans.bytes -= old.bytes;
            }
        }
    }
}
