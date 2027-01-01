//! What the database and the pages are held to at the size v3 is made for.

use super::*;
use crate::rollout::model::{HostPhase, PhaseRuntime};
use crate::store::rollouts::tests::{host_row, rollout};
use crate::store::{HealthEventRecord, PlacementRecord, PlanDoc, RunRecord};
use buckle_api::{RolloutState, TargetKind};
use std::time::{Duration, Instant};

const PLACEMENTS: usize = 5_000;
const ROLLOUTS: usize = 1_000;
/// How many placements each rollout changes.
const CHANGED: usize = 5;

/// What the database may grow to. Were every rollout to write a row for
/// every placement, it would be thousands of times more.
const MOST_BYTES: u64 = 40 << 20;
const MOST_TIME: Duration = Duration::from_millis(50);

fn unit(i: usize) -> String {
    format!("app-{i:04}")
}

/// A cluster with [`PLACEMENTS`] workloads and the history of [`ROLLOUTS`].
async fn fill(store: &Store) {
    let plan = serde_json::to_string(&crate::store::drift::tests::drift_plan(false)).unwrap();
    let plan = plan.replace("\"app\"", "\"UNIT\"");
    store
        .call(|db| {
            db.hosts().create_cluster(&crate::store::NewCluster {
                id: "home".into(),
                cluster: serde_json::from_value(serde_json::json!({"kind": "nomad"})).unwrap(),
                agent_labels: Default::default(),
                labels: Default::default(),
                notes: String::new(),
                status: HostStatus::Active,
                at: chrono::Utc::now(),
            })?;
            Ok(())
        })
        .await
        .unwrap();
    let phase: PhaseRuntime = serde_json::from_value(serde_json::json!({
        "name": "all", "state": "done", "parallel": 1, "approval": "auto",
        "bake_seconds": 0, "max_failures": 0, "unchanged": PLACEMENTS - CHANGED,
    }))
    .unwrap();
    store
        .transaction(move |db| {
            let start = chrono::Utc::now() - chrono::Duration::days(60);
            for n in 0..ROLLOUTS {
                let id = uuid::Uuid::from_u128(n as u128 + 1).to_string();
                let at = start + chrono::Duration::hours(n as i64);
                let mut record = rollout(&id, &format!("r{n}"), RolloutState::Completed);
                record.started_at = at;
                record.finished_at = Some(at);
                record.runtime.phases = vec![phase.clone()];
                db.rollouts().save(&record)?;
                for i in 0..CHANGED {
                    let unit = unit((n * CHANGED + i) % PLACEMENTS);
                    let doc = PlanDoc::new(plan.replace("UNIT", &unit).as_bytes()).unwrap();
                    let mut row = host_row(&id, "home", &record.revision);
                    row.workload.clone_from(&unit);
                    row.state = HostPhase::Healthy;
                    row.plan_digest = Some(doc.id().to_owned());
                    row.plan = Some(doc.clone());
                    row.runtime.kind = TargetKind::Workload;
                    row.runtime.phase_index = Some(0);
                    row.runtime.plan_changes = Some(1);
                    (row.created_at, row.updated_at) = (at, at);
                    db.rollouts().save_host(&row)?;
                    db.runs().add(&RunRecord {
                        id: RunRecord::new_id(),
                        host: "home".into(),
                        rollout: Some(id.clone()),
                        revision: record.revision.clone(),
                        plan_digest: doc.id().to_owned(),
                        started_at: at,
                        finished_at: at,
                        outcome: "succeeded".into(),
                        changes: 1,
                        removals: 0,
                        error: None,
                        trace_id: None,
                        outcome_json: Some("x".repeat(600)),
                        action: None,
                        local: None,
                    })?;
                    db.placements().put(&PlacementRecord {
                        target: "home".into(),
                        unit: format!("nomad/{unit}"),
                        inputs: "0123456789abcdef".repeat(4),
                        revision: record.revision.clone(),
                        rollout: Some(id.clone()),
                        at: Some(at),
                    })?;
                }
            }
            let readings: Vec<HealthEventRecord> = (0..PLACEMENTS)
                .map(|i| HealthEventRecord {
                    module: unit(i),
                    check: "http".into(),
                    kind: "http".into(),
                    required: true,
                    scope: "drift".into(),
                    status: if i % 1_000 == 0 { "fail" } else { "pass" }.into(),
                    reason: None,
                    rollout: None,
                    revision: String::new(),
                    at: chrono::Utc::now(),
                    until: None,
                })
                .collect();
            db.health().record("home", true, &readings)?;
            Ok(())
        })
        .await
        .unwrap();
}

/// CI fails where the database grows past its size, or a page's read past
/// its time.
#[actix_web::test]
async fn thousands_of_placements_and_rollouts_stay_small_and_quick() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("buckle.db");
    let store = Store::open(&path).await.unwrap();
    fill(&store).await;
    store.sweep(chrono::Utc::now()).await.unwrap();
    let bytes = std::fs::metadata(&path).unwrap().len();
    assert!(bytes < MOST_BYTES, "the database takes {} MiB", bytes >> 20);

    let e = env_on(store, WebConfig::default(), |_| {}).await;
    let app = test::init_service(app(e.state.clone())).await;
    let ask = async |uri: &str| {
        let req = test::TestRequest::get().uri(uri).to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status().is_success(), "{uri}: {}", resp.status());
        test::read_body(resp).await
    };
    let first: buckle_api::PlacementList =
        serde_json::from_slice(&ask("/api/v1/placements").await).unwrap();
    let deep = first.next.unwrap();
    let changes: buckle_api::Changes =
        serde_json::from_slice(&ask("/api/v1/changes").await).unwrap();
    let last = uuid::Uuid::from_u128(ROLLOUTS as u128);
    let mut slow = Vec::new();
    for uri in [
        "/api/v1/placements".to_owned(),
        format!("/api/v1/placements?after={deep}"),
        "/api/v1/placements?target=home&q=app-4&state=ok".into(),
        "/api/v1/units".into(),
        format!("/api/v1/changes?since={}", changes.next),
        "/api/v1/overview".into(),
        "/api/v1/targets".into(),
        "/api/v1/targets/home".into(),
        "/api/v1/targets/home?unit=app-4000".into(),
        "/api/v1/rollouts".into(),
        format!("/api/v1/rollouts/{last}"),
    ] {
        // The best of a few: what else the machine does is not the page's.
        let mut best = Duration::MAX;
        let mut size = 0;
        for _ in 0..5 {
            // What was worked out before something changed is no answer.
            let touched = e.store.call(|db| db.hosts().set_drifted("home", false));
            touched.await.unwrap();
            let asked = Instant::now();
            size = ask(&uri).await.len();
            best = best.min(asked.elapsed());
        }
        eprintln!("{best:>10.1?} {:>7} KiB {uri}", size >> 10);
        if best > MOST_TIME {
            slow.push(format!("{uri} took {best:?}"));
        }
    }
    eprintln!("{} KiB", bytes >> 10);
    assert!(slow.is_empty(), "{slow:#?}");
}
