//! Rollouts to the targets of plugins: which plugin serves one, what happens
//! when nobody does, and when its driver changes.

use crate::common::ONE_PHASE;
use buckle_api::{HostRolloutState, RolloutDetail, RolloutState, UnitDetail};
use buckle_integration::plugin::{self, Notes};
use buckle_integration::server::ServerSettings;
use buckle_integration::{Fleet, WAIT, World, eventually, rollout_host};
use std::sync::Arc;

/// The target `pad` of `driver`, which the plugin `subject` serves, and its
/// units of that driver.
fn fleet(subject: &str, driver: &str, units: &[(&str, &str)]) -> Fleet {
    let base = Fleet::with_phases("", ONE_PHASE);
    let yaml = base.yaml().replacen(
        "fleet:\n",
        &format!(
            "fleet:\n{}  targets:\n    pad: {{ driver: {driver}, served_by: 'plugin.issuer == \"ci\" && plugin.subject == \"{subject}\"' }}\n",
            plugin::issuer()
        ),
        1,
    );
    units
        .iter()
        .fold(base.buckle_yaml(yaml), |fleet, (id, text)| {
            fleet.repo_file(
                &format!("{driver}/{id}/unit.yaml"),
                format!("spec:\n  text: {text}\n"),
            )
        })
}

async fn world(fleet: &Fleet, settings: ServerSettings) -> World {
    let world = World::start_with(Fleet::with_phases("", ONE_PHASE), settings).await;
    let first = world.publish(fleet).await;
    assert_eq!(first.validation_errors, [""; 0]);
    world
}

/// A plugin that reads its target before it says that it takes work, as the
/// Go SDK does.
fn looking() -> Arc<Notes> {
    Arc::new(Notes {
        looks_at_target: true,
        ..Default::default()
    })
}

fn text(system: &Notes, id: &str) -> Option<String> {
    system.texts.lock().unwrap().get(id).cloned()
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

async fn stable(world: &World) -> Option<String> {
    let fleet: serde_json::Value = world.api().get("/api/v1/fleet").await;
    fleet["stable_revision"].as_str().map(str::to_owned)
}

/// A commit that gives the target to another plugin, along with a change of
/// its unit, is carried out by that plugin. The one before loses it once the
/// commit is stable.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_hands_a_target_to_the_plugin_that_it_names() {
    let world = world(
        &fleet("notes-1", "notes", &[("hello", "one")]),
        Default::default(),
    )
    .await;
    let before = looking();
    let _before = world.plugin("notes-1", before.clone());
    finished(&world, &world.source_revision()).await;

    let after = looking();
    let _after = world.plugin("notes-2", after.clone());
    let moved = fleet("notes-2", "notes", &[("hello", "two")]);
    let revision = world.publish(&moved).await.id;
    finished(&world, &revision).await;
    assert_eq!(text(&after, "notes/hello").as_deref(), Some("two"));
    assert_eq!(stable(&world).await.as_deref(), Some(revision.as_str()));

    before.refusals.lock().unwrap().clear();
    before.look.notify_one();
    eventually("the plugin before is refused", WAIT, async || {
        let refused = before.refusals.lock().unwrap().clone();
        let said = refused
            .iter()
            .any(|r| r.contains("does not select notes-1"));
        said.then_some(()).ok_or(format!("{refused:?}"))
    })
    .await;
    world.shutdown().await;
}

/// Once its units are gone, a target takes another driver, and units of that
/// one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_target_takes_another_driver_once_its_units_are_gone() {
    let world = world(
        &fleet("notes-1", "notes", &[("hello", "one")]),
        Default::default(),
    )
    .await;
    let system = Arc::new(Notes {
        also_drives: vec!["paper".into()],
        ..Default::default()
    });
    let _plugin = world.plugin("notes-1", system.clone());
    finished(&world, &world.source_revision()).await;
    let emptied = world.publish(&fleet("notes-1", "notes", &[])).await.id;
    finished(&world, &emptied).await;
    assert_eq!(text(&system, "notes/hello"), None);

    let paper = fleet("notes-1", "paper", &[("sheet", "two")]);
    let revision = world.publish(&paper).await;
    assert_eq!(revision.validation_errors, [""; 0]);
    finished(&world, &revision.id).await;
    assert_eq!(text(&system, "paper/sheet").as_deref(), Some("two"));
    let unit: UnitDetail = world.api().get("/api/v1/units/paper/sheet").await;
    assert_eq!(unit.drifted, 0, "{unit:?}");
    let reports = system.reports.lock().unwrap().len();
    assert_eq!(reports, 0, "what came of each run was acknowledged");
    world.shutdown().await;
}

/// What is said of a run under another driver than the target's counts for
/// nothing, and is acknowledged all the same, or it would come back for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_report_of_another_driver_is_dropped_once() {
    let world = world(
        &fleet("notes-1", "notes", &[("hello", "one")]),
        Default::default(),
    )
    .await;
    let system = Arc::new(Notes {
        breaks: Some(plugin::Breaks::NamesAnotherDriver),
        ..Default::default()
    });
    let _plugin = world.plugin("notes-1", system.clone());
    eventually("it applies", WAIT, async || {
        let found = text(&system, "notes/hello");
        found.is_some().then_some(()).ok_or(format!("{found:?}"))
    })
    .await;
    eventually("its report is acknowledged", WAIT, async || {
        let left = system.reports.lock().unwrap().len();
        (left == 0).then_some(()).ok_or(format!("{left} left"))
    })
    .await;
    let id = world.rollout_for(&world.source_revision()).await.summary.id;
    let detail: RolloutDetail = world.api().get(&format!("/api/v1/rollouts/{id}")).await;
    let row = rollout_host(&detail, "pad").expect("a row");
    assert_ne!(row.state, HostRolloutState::Healthy, "{row:?}");
    world.shutdown().await;
}
