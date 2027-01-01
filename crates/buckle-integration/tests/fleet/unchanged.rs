//! A rollout leaves alone what its commit did not change: a host whose units
//! are given nothing new has no run at all, and on one that has a run, what
//! was edited by hand in another unit stays, reported as drift.

use crate::common::{self, APP_CONF, ONE_PHASE};
use buckle_integration::{Fleet, WAIT, World, eventually, rollout_host};
use std::time::Duration;

const LOGS_CONF: &str = "/etc/logs.conf";
const HAND_EDIT: &str = "edited by hand\n";

/// `app` at revision `n` on the hosts labelled `role: app`, `logs` on all.
fn fleet(n: u32) -> Fleet {
    Fleet::with_phases("", ONE_PHASE)
        .module(
            "app",
            "when: 'target.labels.role == \"app\"'\nspec:\n  tasks:\n    - file.copy: { src: app.conf, dest: /etc/app/app.conf, mode: \"0644\" }\n",
        )
        .file("app", "app.conf", common::app_conf(n))
        .module(
            "logs",
            "spec:\n  tasks:\n    - file.copy: { src: logs.conf, dest: /etc/logs.conf, mode: \"0644\" }\n",
        )
        .file("logs", "logs.conf", "logs\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rollout_touches_only_what_its_commit_changed() {
    let mut world = World::start(fleet(1)).await;
    let v1 = world.source_revision();
    let drift = Duration::from_secs(1);
    let app = world.spawn(common::host("app-1").label("role", "app").drift(drift));
    let other = world.spawn(common::host("other-1").drift(drift));
    world.converge(&v1, &["app-1", "other-1"]).await;
    app.write_file(LOGS_CONF, HAND_EDIT);
    world.wait_host("app-1", "drifted", |h| h.drifted).await;

    let v2 = world.publish(&fleet(2)).await.id;
    eventually("the changed unit on the changed host", WAIT, async || {
        (app.file(APP_CONF) == Some(common::app_conf(2)))
            .then_some(())
            .ok_or(format!("{:?}", app.file(APP_CONF)))
    })
    .await;
    let on = |revision: &str| {
        let revision = Some(revision.to_owned());
        move |h: &buckle_api::HostSummary| h.applied_revision == revision
    };
    for host in ["app-1", "other-1"] {
        world.wait_host(host, "on the new revision", on(&v2)).await;
    }
    assert_eq!(
        app.file(LOGS_CONF).as_deref(),
        Some(HAND_EDIT),
        "left alone"
    );
    assert_eq!(app.applied_revision().as_deref(), Some(v2.as_str()));
    assert_eq!(other.applied_revision().as_deref(), Some(v1.as_str()));
    let detail = world.rollout_for(&v2).await;
    assert!(rollout_host(&detail, "app-1").is_some());
    assert!(rollout_host(&detail, "other-1").is_none());

    // The drift outlives the run, and the checks after it.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    world
        .wait_host("app-1", "still drifted", |h| h.drifted)
        .await;
    world.shutdown().await;
}
