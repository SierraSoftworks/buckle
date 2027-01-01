//! A cluster whose agent runs on a host: its units are applied by that agent,
//! whether or not the commit gives the host itself something to do.

use crate::common::{self, ONE_PHASE};
use buckle_api::RolloutDetail;
use buckle_integration::{Fleet, WAIT, World, eventually, nomad, rollout_host};
use buckle_nomad::testing::FakeNomad;
use std::net::SocketAddr;

/// The cluster `home`, served by `pi-1`, and `app` at revision 1 on the host.
fn fleet(nomad: SocketAddr) -> Fleet {
    let base = Fleet::with_phases("", ONE_PHASE);
    let targets = format!(
        "fleet:\n  targets:\n    home:\n      driver: nomad\n      served_by: 'plugin.host == \"pi-1\"'\n      spec: {{ api: \"http://{nomad}\", identity: local }}\n"
    );
    let yaml = base.yaml().replacen("fleet:\n", &targets, 1);
    common::app_module(base.buckle_yaml(yaml), 1)
}

/// [`fleet`] with the job `web` at `n`.
fn with_job(nomad: SocketAddr, n: u32) -> Fleet {
    fleet(nomad)
        .repo_file(
            "nomad/web/unit.yaml",
            "spec:\n  resources:\n    - web.nomad.hcl\n",
        )
        .repo_file(
            "nomad/web/web.nomad.hcl",
            format!(
                r#"{{ "ID": "web", "Name": "web", "Type": "service", "Meta": {{ "n": "{n}" }}, "TaskGroups": [{{ "Name": "web", "Count": 1 }}] }}"#
            ),
        )
}

/// It starts once the cluster has a machine to run it on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_that_changes_only_a_cluster_unit_is_applied() {
    let cluster = FakeNomad::new();
    let addr = nomad::serve(cluster.clone()).await;
    let mut world = World::start(fleet(addr)).await;
    let base = world.source_revision();
    world.spawn(common::host("pi-1"));
    world.converge(&base, &["pi-1"]).await;
    let runs = |n: &'static str| {
        let cluster = cluster.clone();
        async move || {
            let job = cluster.job("default", "web");
            let found = job.as_ref().map(|j| j["Meta"]["n"].clone());
            (found == Some(n.into()))
                .then_some(())
                .ok_or(format!("{job:?}"))
        }
    };
    for (n, job) in [(1, "1"), (2, "2")] {
        let revision = world.publish(&with_job(addr, n)).await.id;
        if n == 1 {
            let id = world.rollout_for(&revision).await.summary.id;
            let waits = |d: &RolloutDetail| {
                let row = rollout_host(d, "home");
                row.is_some_and(|r| r.standing.message.contains("No Nomad node can take work"))
            };
            world.wait_rollout(&id, "the job waits", waits).await;
            assert!(cluster.job("default", "web").is_none());
            cluster.node("1", "another-name", "ready", true, false);
        }
        eventually("the job of the commit", WAIT, runs(job)).await;
        let detail = world.rollout_for(&revision).await;
        assert!(rollout_host(&detail, "pi-1").is_none(), "left alone");
    }
    world.shutdown().await;
}
