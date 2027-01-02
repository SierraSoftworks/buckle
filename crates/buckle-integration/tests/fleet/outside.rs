//! A driver that Buckle does not have, served by a plugin that speaks nothing
//! but the protocol.

use crate::common::ONE_PHASE;
use buckle_api::{
    HostRolloutState, Page, RevisionStatus, RevisionSummary, RolloutDetail, RolloutState,
    RolloutSummary, UnitDetail,
};
use buckle_integration::plugin::{self, Notes};
use buckle_integration::{Fleet, WAIT, World, eventually, rollout_host};
use buckle_proto::v3;
use std::sync::Arc;

/// The target `pad`, which the plugin `notes-1` serves, and its units.
fn fleet(extra: &str, units: &[(&str, &str)]) -> Fleet {
    let base = Fleet::with_phases("", ONE_PHASE);
    let yaml = base
        .yaml()
        .replacen(
            "fleet:\n",
            &format!(
                "secrets:\n  pin: {{ file: pin }}\n  state_key: {{ file: state_key }}\nfleet:\n  state: {{ key: state_key }}\n{}  targets:\n    pad: {{ driver: notes, served_by: 'plugin.issuer == \"ci\" && plugin.subject == \"notes-1\"', spec: {{ pen: \"{{{{ secrets.pin }}}}\" }} }}\n",
                plugin::issuer()
            ),
            1,
        );
    units
        .iter()
        .fold(base.buckle_yaml(yaml), |fleet, (id, text)| {
            let unit = format!("{extra}spec:\n  text: {text}\n");
            fleet.repo_file(&format!("notes/{id}/unit.yaml"), unit)
        })
}

async fn world(fleet: Fleet) -> World {
    let world = World::start(Fleet::with_phases("", ONE_PHASE)).await;
    world.write_secret("pin", "hunter2-of-the-pad");
    world.write_secret("state_key", "a key of more than sixteen characters");
    let first = world.publish(&fleet).await;
    assert_eq!(first.validation_errors, [""; 0]);
    world
}

fn text(system: &Notes, id: &str) -> Option<String> {
    system.texts.lock().unwrap().get(id).cloned()
}

async fn holds(system: &Notes, id: &str, wanted: Option<&str>) {
    eventually(&format!("{id} is {wanted:?}"), WAIT, async || {
        let found = text(system, id);
        (found.as_deref() == wanted)
            .then_some(())
            .ok_or(format!("{found:?}"))
    })
    .await;
}

async fn finished(world: &World, revision: &str) -> RolloutDetail {
    let id = world.rollout_for(revision).await.summary.id;
    let done = |d: &RolloutDetail| {
        let mut rows = d.phases.iter().flat_map(|p| &p.hosts);
        d.summary.state == RolloutState::Completed
            && rows.all(|r| r.state == HostRolloutState::Healthy)
    };
    world.wait_rollout(&id, "it succeeds", done).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plugin_carries_out_what_the_repository_says() {
    let extra = "";
    let world = world(fleet(
        extra,
        &[("hello", "'pin {{ secrets.pin }}'"), ("other", "one")],
    ))
    .await;
    let system = Arc::new(Notes {
        unit_schema:
            r#"{ "properties": { "text": { "type": "string" } }, "additionalProperties": false }"#
                .into(),
        ..Default::default()
    });
    let _plugin = world.plugin("notes-1", system.clone());
    let base = world.source_revision();
    let first = finished(&world, &base).await;
    assert_eq!(
        text(&system, "notes/hello").as_deref(),
        Some("pin hunter2-of-the-pad")
    );
    assert_eq!(text(&system, "notes/other").as_deref(), Some("one"));
    let row = rollout_host(&first, "pad").expect("a row");
    assert_eq!(row.plan_changes, Some(1));

    let next = [("hello", "'new {{ secrets.pin }}'"), ("other", "one")];
    *system.fails.lock().unwrap() = Some("no ink for hunter2-of-the-pad".into());
    let revision = world.publish(&fleet(extra, &next)).await.id;
    let id = world.rollout_for(&revision).await.summary.id;
    let failed = world
        .wait_rollout_host(&id, "pad", HostRolloutState::Failed)
        .await;
    let row = rollout_host(&failed, "pad").expect("a row");
    assert_eq!(
        row.workload.as_deref(),
        Some("hello"),
        "the other did not change"
    );
    assert!(format!("{row:?}").contains("no ink for"), "{row:?}");
    *system.fails.lock().unwrap() = None;
    world
        .api()
        .post_ok(
            &format!("/api/v1/rollouts/{id}/retry"),
            serde_json::json!({}),
        )
        .await;
    holds(&system, "notes/hello", Some("new hunter2-of-the-pad")).await;
    finished(&world, &revision).await;

    let revision = world.publish(&fleet(extra, &next[..1])).await.id;
    finished(&world, &revision).await;
    holds(&system, "notes/other", None).await;
    assert!(text(&system, "notes/hello").is_some());

    // One that is to stay: Buckle forgets it without asking the plugin.
    let keep = world.publish(&fleet("removal: keep\n", &next)).await.id;
    finished(&world, &keep).await;
    let revision = world
        .publish(&fleet("removal: keep\n", &next[..1]))
        .await
        .id;
    finished(&world, &revision).await;
    assert_eq!(text(&system, "notes/other").as_deref(), Some("one"));
    let units: serde_json::Value = world.api().get("/api/v1/placements").await;
    assert!(!units.to_string().contains("notes/other"), "{units}");

    // What it is given no more is still in what it finds there.
    world.write_secret("pin", "a-newer-pin-of-the-pad");
    let last = [("hello", "'last {{ secrets.pin }}'")];
    let revision = world.publish(&fleet(extra, &last)).await.id;
    let done = finished(&world, &revision).await;
    holds(&system, "notes/hello", Some("last a-newer-pin-of-the-pad")).await;
    let digest = rollout_host(&done, "pad").and_then(|row| row.plan_digest.clone());
    let plans = format!("/api/v1/rollouts/{}/plans", done.summary.id);
    let plans: serde_json::Value = world.api().get(&plans).await;
    let shown = plans.to_string();
    assert!(digest.is_some_and(|d| shown.contains(&d)), "{shown}");
    assert!(
        shown.contains("last ") && !shown.contains("of-the-pad"),
        "{shown}"
    );

    let bad = fleet(extra, &next).repo_file("notes/hello/unit.yaml", "spec: { txet: one }\n");
    let refused = world.publish(&bad).await;
    assert_eq!(refused.status, RevisionStatus::Rejected);
    assert!(refused.validation_errors[0].contains("txet"), "{refused:?}");
    let said = world.journal();
    assert!(
        said.contains("no ink for") && !said.contains("hunter2"),
        "a secret was shown"
    );
    world.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drift_is_found_and_put_back_when_asked() {
    let world = world(fleet("", &[("hello", "one")])).await;
    let system = Arc::new(Notes::default());
    let _plugin = world.plugin("notes-1", system.clone());
    finished(&world, &world.source_revision()).await;
    system
        .texts
        .lock()
        .unwrap()
        .insert("notes/hello".into(), "two".into());
    world
        .api()
        .post_ok("/api/v1/targets/pad/drift", serde_json::json!({}))
        .await;
    eventually("the drift shows", WAIT, async || {
        let unit: UnitDetail = world.api().get("/api/v1/units/notes/hello").await;
        (unit.drifted == 1).then_some(()).ok_or(format!("{unit:?}"))
    })
    .await;
    assert_eq!(
        text(&system, "notes/hello").as_deref(),
        Some("two"),
        "only reported"
    );
    let repair = serde_json::json!({ "units": ["notes/hello"], "target": "pad" });
    let started = world.api().post_ok("/api/v1/repairs", repair).await;
    let started: RolloutSummary = serde_json::from_str(&started).expect("a rollout");
    let asks = |d: &RolloutDetail| rollout_host(d, "pad").is_some_and(|r| r.needs_approval);
    let asked = world.wait_rollout(&started.id, "it asks", asks).await;
    world.approve(&started.id, &asked.phases[0].name).await;
    holds(&system, "notes/hello", Some("one")).await;
    world.shutdown().await;
}

/// It ends in the middle of an apply, so nobody knows what it did.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_apply_that_was_cut_keeps_the_lock_of_a_unit_with_one() {
    let world = world(fleet("", &[("hello", "one")])).await;
    let system = Arc::new(Notes {
        traits: v3::Traits {
            lock: true,
            state: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let _plugin = world.plugin("notes-1", system.clone());
    finished(&world, &world.source_revision()).await;
    *system.dies.lock().unwrap() = true;
    let revision = world.publish(&fleet("", &[("hello", "two")])).await.id;
    let id = world.rollout_for(&revision).await.summary.id;
    let failed = world
        .wait_rollout_host(&id, "pad", HostRolloutState::Failed)
        .await;
    let row = rollout_host(&failed, "pad").expect("a row");
    assert!(format!("{row:?}").contains("lock"), "{row:?}");

    let unit: UnitDetail = world.api().get("/api/v1/units/notes/hello").await;
    assert!(unit.locks[0].lock.unsure, "{unit:?}");
    assert!(unit.standing.message.contains("unlock"), "{unit:?}");
    let unlock = serde_json::json!({ "target": "pad", "reason": "looked", "confirm": "hello" });
    world
        .api()
        .post_ok("/api/v1/units/notes/hello/unlock", unlock)
        .await;
    world
        .api()
        .post_ok(
            &format!("/api/v1/rollouts/{id}/retry"),
            serde_json::json!({}),
        )
        .await;
    finished(&world, &revision).await;
    holds(&system, "notes/hello", Some("two")).await;
    let states = system.states.lock().unwrap().clone();
    assert_eq!(states, ["one"], "what the first apply kept");
    let unit: UnitDetail = world.api().get("/api/v1/units/notes/hello").await;
    assert!(unit.locks.is_empty(), "{unit:?}");
    world.shutdown().await;
}

/// One that comes back under its name does not start from what its state said
/// before it was removed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_state_of_a_unit_goes_with_it() {
    let units = [("hello", "one"), ("other", "one")];
    let world = world(fleet("", &units)).await;
    let system = Arc::new(Notes {
        traits: v3::Traits {
            state: true,
            ..Default::default()
        },
        unit_schema: r#"{ "properties": { "text": {} }, "additionalProperties": false }"#.into(),
        ..Default::default()
    });
    let plugin = world.plugin("notes-1", system.clone());
    finished(&world, &world.source_revision()).await;
    let gone = world.publish(&fleet("", &units[..1])).await.id;
    finished(&world, &gone).await;
    system.states.lock().unwrap().clear();
    let back = [("hello", "one"), ("other", "two")];
    let back = world.publish(&fleet("", &back)).await.id;
    finished(&world, &back).await;
    holds(&system, "notes/other", Some("two")).await;
    assert_eq!(system.states.lock().unwrap().len(), 0);

    let inked = fleet("", &[]).repo_file("notes/hello/unit.yaml", "spec: { ink: red }\n");
    let refused = world.publish(&inked).await;
    assert_eq!(refused.status, RevisionStatus::Rejected);
    drop(plugin);
    let _newer = world.plugin("notes-1", Arc::new(Notes::default()));
    eventually("the newer plugin takes the commit", WAIT, async || {
        let all: Page<RevisionSummary> = world.api().get("/api/v1/revisions").await;
        let newest = &all.items[0];
        let taken = newest.status == RevisionStatus::Valid;
        taken.then_some(()).ok_or(format!("{newest:?}"))
    })
    .await;

    let moved = fleet("", &[]);
    let yaml = moved.yaml().replace("driver: notes", "driver: paper");
    let refused = world.publish(&moved.buckle_yaml(yaml)).await;
    assert_eq!(refused.status, RevisionStatus::Rejected);
    let why = &refused.validation_errors[0];
    assert!(why.contains("pad") && why.contains("notes"), "{why}");
    world.shutdown().await;
}

/// A rollout goes by what its own commit says of a target.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_target_is_what_the_commit_says() {
    let labelled = |tier: &str| {
        let extra = "when: 'target.labels.tier == \"b\"'\nbake: 2s\ndrift: { every: 90s }\n";
        let fleet = fleet(extra, &[("hello", "one")])
            .repo_file("notes/other/unit.yaml", "spec: { text: one }\n");
        let labels = format!("driver: notes, labels: {{ tier: {tier} }}");
        let yaml = fleet.yaml().replace("driver: notes", &labels);
        fleet.buckle_yaml(yaml)
    };
    let world = world(labelled("a")).await;
    let system = Arc::new(Notes::default());
    let _plugin = world.plugin("notes-1", system.clone());
    finished(&world, &world.source_revision()).await;
    assert_eq!(text(&system, "notes/hello"), None);
    let revision = world.publish(&labelled("b")).await.id;
    finished(&world, &revision).await;
    assert_eq!(text(&system, "notes/hello").as_deref(), Some("one"));
    assert_eq!(*system.drift_every.lock().unwrap(), Some(90));
    world.shutdown().await;
}
