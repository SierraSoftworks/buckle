//! Who a plugin with a driver of its own is given anything, and what of its
//! secrets shows in what it says.

use crate::common::ONE_PHASE;
use buckle_api::{HostRolloutState, RolloutDetail, RolloutState};
use buckle_integration::plugin::Notes;
use buckle_integration::server::ServerSettings;
use buckle_integration::{Fleet, WAIT, World, eventually, rollout_host};
use std::sync::Arc;

const PIN: &str = "hunter2-of-the-pad";

/// The target `pad` of the driver `notes`, served by whom `served_by` takes,
/// with the secrets `secrets` and the units `units`.
fn fleet(served_by: &str, secrets: &str, units: &[(&str, &str)]) -> Fleet {
    let base = Fleet::with_phases("", ONE_PHASE);
    let yaml = base.yaml().replacen(
        "fleet:\n",
        &format!(
            "secrets:\n{secrets}fleet:\n{}  targets:\n    pad: {{ driver: notes, served_by: '{served_by}' }}\n",
            buckle_integration::plugin::issuer()
        ),
        1,
    );
    let fleet = base.buckle_yaml(yaml);
    units.iter().fold(fleet, |fleet, (id, unit)| {
        fleet.repo_file(&format!("notes/{id}/unit.yaml"), unit.to_string())
    })
}

/// A unit of `notes` that holds `text`.
fn note(extra: &str, text: &str) -> String {
    format!("{extra}spec:\n  text: {text}\n")
}

const BY_TOKEN: &str = r#"plugin.host == "notes-tok""#;
const BY_IDENTITY: &str = r#"plugin.issuer == "ci" && plugin.subject == "notes-1""#;

async fn world(settings: ServerSettings, fleet: &Fleet) -> World {
    let world = World::start_with(Fleet::with_phases("", ONE_PHASE), settings).await;
    world.write_secret("pin", PIN);
    let first = world.publish(fleet).await;
    assert_eq!(first.validation_errors, [""; 0]);
    world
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

/// Waits until the plugin `name` serves `pad`.
async fn serving(world: &World, name: &str) {
    eventually(&format!("{name} serves pad"), WAIT, async || {
        let all: Vec<buckle_api::Plugin> = world.api().get("/api/v1/plugins").await;
        let it = all.iter().find(|p| p.name == name);
        let serves = it.is_some_and(|p| p.status.message == "Serves pad");
        serves.then_some(()).ok_or(format!("{it:?}"))
    })
    .await;
}

async fn failed(world: &World, revision: &str) -> String {
    let id = world.rollout_for(revision).await.summary.id;
    let failed = world
        .wait_rollout_host(&id, "pad", HostRolloutState::Failed)
        .await;
    format!("{:?}", rollout_host(&failed, "pad").expect("a row"))
}

/// One that enrolled with a token brings no `host` driver, and is still
/// known by its name to `served_by` and to a secret's `allow`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plugin_that_enrolled_with_a_token_serves_by_its_name() {
    let secrets = format!("  pin: {{ file: pin, allow: '{BY_TOKEN}' }}\n");
    let fleet = fleet(
        BY_TOKEN,
        &secrets,
        &[("hello", &note("", "'pin {{ secrets.pin }}'"))],
    );
    let world = world(ServerSettings::default(), &fleet).await;
    let system = Arc::new(Notes::default());
    let plugin = world.enrolling_plugin("notes-tok", None, system.clone());
    finished(&world, &world.source_revision()).await;
    assert_eq!(text(&system, "notes/hello"), Some(format!("pin {PIN}")));

    // Paused, it is given nothing, though the revision is in force.
    world
        .api()
        .post_ok("/api/v1/hosts/notes-tok/pause", serde_json::json!({}))
        .await;
    let refused = plugin.rendered("pad", "notes/hello", "").await;
    let refused = refused.expect_err("a paused plugin is refused");
    assert_eq!(refused.code(), tonic::Code::PermissionDenied, "{refused:?}");
    world.shutdown().await;
}

/// One that waits for approval is given nothing either, whatever it serves.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plugin_that_waits_for_approval_is_given_nothing() {
    let settings = ServerSettings {
        registration: "approve",
        ..Default::default()
    };
    let fleet = fleet(
        BY_TOKEN,
        "  pin: { file: pin }\n",
        &[("hello", &note("", "'pin {{ secrets.pin }}'"))],
    );
    let world = world(settings, &fleet).await;
    let system = Arc::new(Notes::default());
    let plugin = world.enrolling_plugin("notes-tok", None, system.clone());
    let revision = world.source_revision();
    let asked = async || plugin.rendered("pad", "notes/hello", &revision).await;
    let refused = eventually("the plugin is enrolled", WAIT, async || {
        match asked().await {
            Err(status) if status.code() == tonic::Code::Unauthenticated => {
                Err(format!("{status:?}"))
            }
            other => Ok(other),
        }
    })
    .await;
    let refused = refused.expect_err("a pending plugin is refused");
    assert_eq!(refused.code(), tonic::Code::PermissionDenied, "{refused:?}");
    assert!(!format!("{refused:?}").contains(PIN));

    world
        .api()
        .post_ok("/api/v1/hosts/notes-tok/approve", serde_json::json!({}))
        .await;
    let given = asked().await.expect("an active plugin is given its unit");
    assert!(given.spec.contains(PIN), "{given:?}");
    world.shutdown().await;
}

/// A value that the secret had before the server restarted is still masked
/// where the plugin shows what it replaces.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_secret_that_was_replaced_before_a_restart_stays_masked() {
    let secrets = "  pin: { file: pin }\n";
    let first = fleet(
        BY_IDENTITY,
        secrets,
        &[("hello", &note("", "'pin {{ secrets.pin }}'"))],
    );
    let mut world = world(ServerSettings::default(), &first).await;
    let system = Arc::new(Notes::default());
    let _plugin = world.plugin("notes-1", system.clone());
    finished(&world, &world.source_revision()).await;

    world.stop_server().await;
    world.write_secret("pin", "a-newer-pin-of-the-pad");
    world.start_server().await;
    serving(&world, "notes-1").await;
    let next = fleet(
        BY_IDENTITY,
        secrets,
        &[("hello", &note("", "'last {{ secrets.pin }}'"))],
    );
    let revision = world.publish(&next).await.id;
    let done = finished(&world, &revision).await;
    assert_eq!(
        text(&system, "notes/hello").as_deref(),
        Some("last a-newer-pin-of-the-pad")
    );
    let plans = format!("/api/v1/rollouts/{}/plans", done.summary.id);
    let plans: serde_json::Value = world.api().get(&plans).await;
    let shown = plans.to_string();
    assert!(shown.contains("last ") && shown.contains("pin "), "{shown}");
    assert!(!shown.contains(PIN), "the earlier value is shown: {shown}");
    let seen = std::fs::read(world.paths.data.join("secrets/seen")).expect("they are kept");
    let seen = String::from_utf8_lossy(&seen);
    assert!(
        !seen.contains(PIN) && !seen.contains("newer-pin"),
        "kept in plain text"
    );
    world.shutdown().await;
}

/// A unit that no longer uses a secret still replaces a text that has it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_secret_that_a_unit_stops_using_stays_masked() {
    const SHORT: &str = "7q0z";
    let secrets = "  pin: { file: pin }\n  door: { file: door }\n";
    let with = |text: &str| fleet(BY_IDENTITY, secrets, &[("hello", &note("", text))]);
    let first = with("'pin {{ secrets.pin }} {{ secrets.door }}'");
    let world = world(ServerSettings::default(), &first).await;
    world.write_secret("door", SHORT);
    let system = Arc::new(Notes::default());
    let _plugin = world.plugin("notes-1", system.clone());
    finished(&world, &world.source_revision()).await;

    let revision = world.publish(&with("no more")).await.id;
    let done = finished(&world, &revision).await;
    let plans = format!("/api/v1/rollouts/{}/plans", done.summary.id);
    let plans: serde_json::Value = world.api().get(&plans).await;
    let shown = plans.to_string();
    assert!(shown.contains("no more"), "{shown}");
    for secret in [PIN, SHORT] {
        assert!(!shown.contains(secret), "{secret} is shown: {shown}");
    }
    // While it is being changed, the plugin can ask for what the unit was.
    let before = system.before.lock().unwrap().last().cloned();
    assert_eq!(before, Some(Some(format!("pin {PIN} {SHORT}"))));
    world.shutdown().await;
}

/// What can't be shown says why: the secret that the server could not read,
/// and the server's own reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_is_withheld_says_why() {
    let secrets = "  pin: { file: pin }\n  ink: { env: BUCKLE_TEST_NO_SUCH_INK }\n";
    let unit = note("", "'ink {{ secrets.ink }}'");
    let fleet = fleet(BY_IDENTITY, secrets, &[("hello", &unit)]);
    let world = world(ServerSettings::default(), &fleet).await;
    let _plugin = world.plugin("notes-1", Arc::new(Notes::default()));
    let row = failed(&world, &world.source_revision()).await;
    assert!(row.contains("'ink'"), "{row}");
    assert!(row.contains("No secret provider"), "{row}");
    world.shutdown().await;
}

/// A unit to be kept whose last revision can't be read is not removed, and
/// the refusal is shown as the server said it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_to_remove_a_kept_unit_is_shown() {
    let secrets = "  pin: { file: pin }\n";
    let keep = note("removal: keep\n", "one");
    let units = |hello: &str| [("hello", note("", hello)), ("other", keep.clone())];
    let with = |units: &[(&str, String)]| {
        let units: Vec<(&str, &str)> = units.iter().map(|(id, u)| (*id, u.as_str())).collect();
        fleet(BY_IDENTITY, secrets, &units)
    };
    let mut world = world(ServerSettings::default(), &with(&units("one"))).await;
    let system = Arc::new(Notes::default());
    let _plugin = world.plugin("notes-1", system.clone());
    finished(&world, &world.source_revision()).await;
    let next = world.publish(&with(&units("two"))).await.id;
    finished(&world, &next).await;

    // The revision that `other` was applied with is gone from the server.
    let placements: serde_json::Value = world.api().get("/api/v1/placements").await;
    let placed = placements.to_string();
    let applied = [world.source_revision(), next.clone()]
        .into_iter()
        .chain(all_revisions(&placements))
        .find(|r| *r != next && placed.contains(r.as_str()));
    let applied = applied.unwrap_or_else(|| next.clone());
    world.stop_server().await;
    let revisions = world.paths.data.join("revisions");
    let _ = std::fs::remove_dir_all(revisions.join(&applied));
    let _ = std::fs::remove_file(revisions.join(format!("{applied}.tar.gz")));
    world.start_server().await;
    serving(&world, "notes-1").await;

    let gone = world.publish(&with(&units("two")[..1])).await.id;
    let row = failed(&world, &gone).await;
    assert!(row.contains("is not removed"), "{row}");
    assert!(!row.contains("withheld"), "{row}");
    assert_eq!(text(&system, "notes/other").as_deref(), Some("one"));
    world.shutdown().await;
}

/// Every string in `value` that looks like a revision id.
fn all_revisions(value: &serde_json::Value) -> Vec<String> {
    match value {
        serde_json::Value::String(s)
            if s.len() >= 40 && s.chars().all(|c| c.is_ascii_hexdigit()) =>
        {
            vec![s.clone()]
        }
        serde_json::Value::Array(all) => all.iter().flat_map(all_revisions).collect(),
        serde_json::Value::Object(all) => all.values().flat_map(all_revisions).collect(),
        _ => Vec::new(),
    }
}

/// While a commit gives the target to another plugin, the one before sees what
/// it applied itself, and none of the secrets that came with the commit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plugin_that_loses_its_target_is_not_given_the_next_ones_secrets() {
    let secrets = "  pin: { file: pin }\n";
    let to = |name: &str, text: &str| {
        let by = format!(r#"plugin.issuer == "ci" && plugin.subject == "{name}""#);
        let fleet = fleet(&by, secrets, &[("hello", &note("", text))]);
        let yaml = fleet.yaml().replacen("bake: 1s", "bake: 10m", 1);
        match name {
            "notes-2" => fleet.buckle_yaml(yaml),
            _ => fleet,
        }
    };
    let world = world(ServerSettings::default(), &to("notes-1", "one")).await;
    let before = world.plugin("notes-1", Arc::new(Notes::default()));
    finished(&world, &world.source_revision()).await;
    let own = before.rendered("pad", "notes/hello", "").await;
    assert!(own.expect("its own").spec.contains("one"));

    let system = Arc::new(Notes::default());
    let _after = world.plugin("notes-2", system.clone());
    world
        .publish(&to("notes-2", "'pin {{ secrets.pin }}'"))
        .await;
    eventually("the other one applied it", WAIT, async || {
        let found = text(&system, "notes/hello");
        found.is_some().then_some(()).ok_or(format!("{found:?}"))
    })
    .await;
    let refused = eventually(
        "the unit counts as the other's",
        WAIT,
        async || match before.rendered("pad", "notes/hello", "").await {
            Ok(given) if given.spec.contains(PIN) => panic!("given the secret: {given:?}"),
            Ok(given) => Err(format!("{given:?}")),
            Err(refused) => Ok(refused),
        },
    )
    .await;
    assert_eq!(refused.code(), tonic::Code::PermissionDenied, "{refused:?}");
    world.shutdown().await;
}
