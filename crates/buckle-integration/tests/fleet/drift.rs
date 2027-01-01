//! Scenario 8: drift (design §04 "Drift", §07 "With each drift check"). A
//! hand edit to a managed file shows up in the next drift pass as a plan
//! against the recorded state; where the unit's `drift.approval` allows
//! it the agent puts it back, otherwise the host is reported drifted. Each pass also runs the applied
//! modules' checks and reports them with the drift scope.

use crate::common::{self, APP_CONF, ONE_PHASE};
use buckle_agent::transport::Report;
use buckle_api::{FleetCounts, HealthResultDto, HostDetail};
use buckle_integration::{Fleet, WAIT, World, eventually};
use rstest::rstest;
use std::time::Duration;

const MOTD: &str = "/etc/motd";
const HAND_EDIT: &str = "edited by hand on the host\n";

/// `app`, and `motd` which approves no repair.
fn two_units() -> Fleet {
    common::checked_app_module(Fleet::with_phases("", ONE_PHASE), 1)
        .module(
            "motd",
            "spec:\n  tasks:\n    - file.copy: { src: motd, dest: /etc/motd }\n",
        )
        .file("motd", "motd", "welcome\n")
}

#[rstest]
#[case::reported(two_units(), &[])]
#[case::repaired_where_the_unit_approves(two_units().repaired_unasked("app"), &["app"])]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hand_edit_is_reported_as_drift_and_repaired_where_its_unit_approves(
    #[case] fleet: Fleet,
    #[case] repairs: &[&str],
) {
    let mut world = World::start(fleet).await;
    let v1 = world.source_revision();
    let host = world.spawn(common::host("drift-1").drift(Duration::from_secs(1)));
    world.converge(&v1, &["drift-1"]).await;

    for path in [MOTD, APP_CONF] {
        host.write_file(path, HAND_EDIT);
    }

    // The next pass re-plans the applied revision and finds the edits.
    let (plan, repaired) = eventually("a drift report of the edits", WAIT, async || {
        host.reports()
            .iter()
            .find_map(|r| match r {
                Report::Drift {
                    revision,
                    plan: Some(plan),
                    repaired,
                } if revision.0 == v1 && plan.changed_units().contains_key("app") => {
                    Some((plan.clone(), repaired.clone()))
                }
                _ => None,
            })
            .ok_or("no drift yet".to_owned())
    })
    .await;
    assert_eq!(repaired, repairs);
    let shown = serde_json::to_string(&plan).unwrap();
    assert!(
        shown.contains("edited by hand"),
        "the drift plan shows what the hand edit was: {shown}"
    );

    // What nobody approved stays as it is, and is what the server shows.
    let waiting = if repairs.is_empty() {
        vec!["app", "motd"]
    } else {
        vec!["motd"]
    };
    eventually("the units still drifted", WAIT, async || {
        let host: HostDetail = world
            .api()
            .try_get("/api/v1/hosts/drift-1")
            .await
            .ok_or("unavailable")?;
        let drifted: Vec<&str> = host.drift.iter().map(|i| i.module.as_str()).collect();
        (drifted == waiting)
            .then_some(())
            .ok_or(format!("{drifted:?}"))
    })
    .await;
    let counts: FleetCounts = world
        .api()
        .get::<buckle_api::Fleet>("/api/v1/fleet")
        .await
        .counts;
    assert_eq!(counts.drifted, 1);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(host.file(MOTD), Some(HAND_EDIT.to_owned()), "left alone");
    let app = match repairs {
        [] => HAND_EDIT.to_owned(),
        _ => common::app_conf(1),
    };
    assert_eq!(host.file(APP_CONF), Some(app));

    // The drift pass's health results are the host's between-rollout health.
    let health = eventually("drift-scope health results", WAIT, async || {
        let results: Vec<HealthResultDto> = world
            .api()
            .try_get("/api/v1/hosts/drift-1/health")
            .await
            .ok_or("unavailable")?;
        results
            .iter()
            .any(|r| r.scope == "drift")
            .then_some(results.clone())
            .ok_or(format!("{results:?}"))
    })
    .await;
    let drift: Vec<&HealthResultDto> = health.iter().filter(|r| r.scope == "drift").collect();
    assert!(
        drift
            .iter()
            .all(|r| r.module == "app" && r.check == "healthy" && r.status == "pass"),
        "{drift:?}"
    );
    world.shutdown().await;
}
