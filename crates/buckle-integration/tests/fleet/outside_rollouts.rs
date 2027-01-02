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

const GONE: &str = "notes-1 is offline since";

/// What is said of the target `name`.
async fn target(world: &World, name: &str) -> String {
    let path = format!("/api/v1/targets/{name}");
    let target: serde_json::Value = world.api().get(&path).await;
    let said = target["standing"]["message"].as_str();
    said.unwrap_or_default().to_owned()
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
    let was = after.before.lock().unwrap().last().cloned().flatten();
    assert_eq!(
        was.as_deref(),
        Some("one"),
        "what the plugin before applied"
    );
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

/// A rollout to a target that no plugin serves does nothing, so it does not
/// end as if it did, and its commit does not become the stable one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_target_that_nobody_serves_holds_its_rollout() {
    let settings = ServerSettings {
        disconnect_timeout: std::time::Duration::from_secs(3),
        ..Default::default()
    };
    let units = [("hello", "one"), ("other", "one")];
    let world = world(&fleet("notes-1", "notes", &units), settings).await;
    let system = Arc::new(Notes::default());
    let _plugin = world.plugin("notes-1", system.clone());
    let first = world.source_revision();
    finished(&world, &first).await;

    let nobody = [("hello", "two"), ("other", "two")];
    let revision = world.publish(&fleet("notes-9", "notes", &nobody)).await.id;
    let id = world.rollout_for(&revision).await.summary.id;
    tokio::time::sleep(std::time::Duration::from_secs(12)).await;
    let detail: RolloutDetail = world.api().get(&format!("/api/v1/rollouts/{id}")).await;
    assert_eq!(detail.summary.state, RolloutState::Paused, "{detail:?}");
    let why = detail.summary.waits_for.clone().unwrap_or_default();
    assert!(why.contains("pad"), "{why}");
    let standing = target(&world, "pad").await;
    assert!(standing.contains("No connected plugin has"), "{standing}");
    assert_eq!(stable(&world).await.as_deref(), Some(first.as_str()));
    assert_eq!(text(&system, "notes/hello").as_deref(), Some("one"));

    // Once one serves it, the rollout goes on by itself.
    let _served = world.plugin("notes-9", system.clone());
    finished(&world, &revision).await;
    assert_eq!(text(&system, "notes/hello").as_deref(), Some("two"));
    world.shutdown().await;
}

/// The same for a commit that comes while the server restarted and its plugin
/// is not back yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_while_its_plugin_is_away_after_a_restart_holds_its_rollout() {
    let settings = ServerSettings {
        disconnect_timeout: std::time::Duration::from_secs(3),
        ..Default::default()
    };
    let mut world = world(&fleet("notes-1", "notes", &[("hello", "one")]), settings).await;
    let system = Arc::new(Notes::default());
    let plugin = world.plugin("notes-1", system.clone());
    let first = world.source_revision();
    finished(&world, &first).await;

    drop(plugin);
    world.restart_server().await;
    let revision = world
        .publish(&fleet("notes-1", "notes", &[("hello", "two")]))
        .await
        .id;
    let id = world.rollout_for(&revision).await.summary.id;
    tokio::time::sleep(std::time::Duration::from_secs(12)).await;
    let detail: RolloutDetail = world.api().get(&format!("/api/v1/rollouts/{id}")).await;
    assert_eq!(detail.summary.state, RolloutState::Paused, "{detail:?}");
    assert_eq!(stable(&world).await.as_deref(), Some(first.as_str()));
    // However long it has been away.
    let why = detail.summary.waits_for.clone().unwrap_or_default();
    assert!(why.contains(GONE), "{why}");
    let standing = target(&world, "pad").await;
    assert!(standing.contains(GONE), "{standing}");

    let _back = world.plugin("notes-1", system.clone());
    finished(&world, &revision).await;
    assert_eq!(text(&system, "notes/hello").as_deref(), Some("two"));
    world.shutdown().await;
}

/// A target that nobody serves does not hold what else the rollout brings,
/// though that was approved only after the target's time was up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_approval_is_not_held_by_a_target_that_nobody_serves() {
    let settings = ServerSettings {
        disconnect_timeout: std::time::Duration::from_secs(3),
        ..Default::default()
    };
    let both = fleet("notes-1", "notes", &[("hello", "one")]);
    let yaml = both.yaml().replacen(
        "  targets:\n",
        "  targets:\n    attic: { driver: notes, served_by: 'plugin.host == \"gone\"' }\n",
        1,
    );
    let yaml = yaml.replacen("approval: auto", "approval: required", 1);
    let world = world(&both.buckle_yaml(yaml), settings).await;
    let system = Arc::new(Notes::default());
    let _plugin = world.plugin("notes-1", system.clone());
    let revision = world.source_revision();
    let id = world.rollout_for(&revision).await.summary.id;
    let waits = |d: &RolloutDetail| d.summary.state == RolloutState::AwaitingApproval;
    world
        .wait_rollout(&id, "it waits for approval", waits)
        .await;
    tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    world.approve(&id, "fleet").await;

    let over = |d: &RolloutDetail| d.summary.state == RolloutState::Completed;
    let done = world.wait_rollout(&id, "it ends", over).await;
    let attic = rollout_host(&done, "attic").expect("a row");
    assert_ne!(attic.state, HostRolloutState::Healthy, "{attic:?}");
    assert_eq!(text(&system, "notes/hello").as_deref(), Some("one"));
    assert_eq!(stable(&world).await.as_deref(), Some(revision.as_str()));
    world.shutdown().await;
}

/// A phase that asks for an approval is not left behind without one: what is in
/// it would be applied later, and nobody had seen its plan.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_target_that_nobody_serves_does_not_get_around_an_approval() {
    let settings = ServerSettings {
        disconnect_timeout: std::time::Duration::from_secs(3),
        ..Default::default()
    };
    let both = fleet("notes-1", "notes", &[("hello", "one")]);
    let yaml = both.yaml().replacen(
        "  targets:\n",
        "  targets:\n    attic: { driver: notes, served_by: 'plugin.issuer == \"ci\" && plugin.subject == \"notes-2\"' }\n",
        1,
    );
    let yaml = yaml.replacen(
        ONE_PHASE,
        "    - { name: first, select: 'target.id == \"pad\"', approval: auto, bake: 1s }\n    - { name: last, select: 'true', approval: required, bake: 1s }\n",
        1,
    );
    let world = world(&both.buckle_yaml(yaml), settings).await;
    let _plugin = world.plugin("notes-1", Arc::new(Notes::default()));
    let id = world.rollout_for(&world.source_revision()).await.summary.id;
    let stopped = |d: &RolloutDetail| d.summary.state == RolloutState::Paused;
    world.wait_rollout(&id, "it stops", stopped).await;

    let system = Arc::new(Notes::default());
    let _late = world.plugin("notes-2", system.clone());
    let asks = |d: &RolloutDetail| {
        d.summary.state == RolloutState::AwaitingApproval
            && rollout_host(d, "attic").is_some_and(|r| r.plan_digest.is_some())
    };
    world
        .wait_rollout(&id, "it asks for the approval", asks)
        .await;
    assert_eq!(text(&system, "notes/hello"), None);
    world.approve(&id, "last").await;
    finished(&world, &world.source_revision()).await;
    assert_eq!(text(&system, "notes/hello").as_deref(), Some("one"));
    world.shutdown().await;
}

/// A target whose plugin is gone says so, and who and since when, as does a
/// rollout that waits for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_target_says_that_its_plugin_is_gone() {
    let world = world(
        &fleet("notes-1", "notes", &[("hello", "one")]),
        Default::default(),
    )
    .await;
    let system = Arc::new(Notes::default());
    let plugin = world.plugin("notes-1", system.clone());
    finished(&world, &world.source_revision()).await;
    drop(plugin);
    eventually(
        "the target says that its plugin is gone",
        WAIT,
        async || {
            let said = target(&world, "pad").await;
            said.contains(GONE).then_some(()).ok_or(said)
        },
    )
    .await;

    let next = fleet("notes-1", "notes", &[("hello", "two")]);
    let revision = world.publish(&next).await.id;
    let id = world.rollout_for(&revision).await.summary.id;
    let waits = |d: &RolloutDetail| {
        let why = d.summary.waits_for.as_deref().unwrap_or_default();
        why.contains(&format!("its plugin {GONE}"))
    };
    world
        .wait_rollout(&id, "it says who it waits for", waits)
        .await;
    world.shutdown().await;
}

/// The state of a removed unit is archived once the state store takes it,
/// even when the server restarts before then: one that comes back under its
/// name does not start from it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removed_units_state_is_archived_after_a_restart() {
    // Units whose states the server keeps, under a key of its secrets.
    let kept = |units: &[(&str, &str)]| {
        let fleet = fleet("notes-1", "notes", units);
        let yaml = fleet.yaml().replacen(
            "fleet:\n",
            "secrets:\n  state_key: { file: state_key }\nfleet:\n  state: { key: state_key }\n",
            1,
        );
        fleet.buckle_yaml(yaml)
    };
    let units = [("hello", "one"), ("other", "one")];
    let mut world = World::start(Fleet::with_phases("", ONE_PHASE)).await;
    world.write_secret("state_key", "a key of more than sixteen characters");
    world.publish(&kept(&units)).await;
    let system = Arc::new(Notes {
        traits: buckle_proto::v3::Traits {
            state: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let _plugin = world.plugin("notes-1", system.clone());
    finished(&world, &world.source_revision()).await;

    // Where the archive marker goes is taken, so the store refuses it.
    let stored = world.paths.data.join("stacks/state/_units/notes/other/pad");
    let generation = std::fs::read_dir(&stored)
        .expect("the unit's state is kept")
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .find_map(|name| Some(name.split_once('-')?.0.to_owned()))
        .expect("a state");
    let marker = stored.join(format!("{generation}-archived"));
    std::fs::create_dir_all(marker.join("in-the-way")).unwrap();
    let gone = world.publish(&kept(&units[..1])).await.id;
    finished(&world, &gone).await;
    eventually("the archive is tried", WAIT, async || {
        let tried = marker.with_extension("partial").exists();
        tried.then_some(()).ok_or_else(|| "not yet".to_owned())
    })
    .await;

    world.restart_server().await;
    std::fs::remove_dir_all(&marker).unwrap();
    eventually("the state is archived", WAIT, async || {
        let marked = marker.is_file();
        marked.then_some(()).ok_or_else(|| "not yet".to_owned())
    })
    .await;
    system.states.lock().unwrap().clear();
    let back = [("hello", "one"), ("other", "two")];
    let back = world.publish(&kept(&back)).await.id;
    finished(&world, &back).await;
    assert_eq!(text(&system, "notes/other").as_deref(), Some("two"));
    assert_eq!(
        *system.states.lock().unwrap(),
        [""; 0],
        "what it started from"
    );
    world.shutdown().await;
}
