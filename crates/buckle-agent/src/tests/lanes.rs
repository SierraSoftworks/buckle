//! Cluster lanes: a leased cluster is watched (health on change, drift every
//! interval, reachability) beside the host's own work, and released cleanly.

use super::fake_server::ServerSession;
use super::*;
use crate::tests::{apply, apply_result, health_report, plan_result, welcome};
use buckle_proto::v1 as pb;
use pb::agent_message::Msg as AMsg;
use pb::server_message::Msg as SMsg;
use std::time::Duration;

const NOMAD: &str = "home-nomad";
const KUBE: &str = "home-k8s";
const NOMAD_FLEET: &str = "version: 3\nfleet:\n  targets:\n    home-nomad: { driver: nomad }\n";
const KUBE_FLEET: &str = "version: 3\nfleet:\n  targets:\n    home-k8s: { driver: kubernetes }\n";
const PASTE_JOB: &str = r#"{"ID": "paste", "Type": "service", "TaskGroups": [{"Name": "api", "Count": 1, "Tasks": [{"Name": "paste"}]}]}"#;
const GRAFANA: &str = r#"apiVersion: apps/v1
kind: Deployment
metadata: { name: grafana }
spec:
  selector: { matchLabels: { app: grafana } }
  template:
    metadata: { labels: { app: grafana } }
    spec:
      containers:
        - { name: grafana, image: "grafana:{{ vars.version }}" }
"#;

fn cluster(kind: &str) -> pb::ClusterTarget {
    pb::ClusterTarget {
        kind: kind.into(),
        identity: "buckle_jwt".into(),
        fingerprint_key: vec![7; 32],
        ..Default::default()
    }
}

fn targeted_assign(target: &str, kind: &str, revision: &str, digest: &str) -> SMsg {
    SMsg::Assign(pb::Assign {
        revision: revision.into(),
        tree_digest: digest.into(),
        target: target.into(),
        cluster: Some(cluster(kind)),
        ..Default::default()
    })
}

fn lease(target: &str, kind: &str, applied: &str, health: u64, drift: u64) -> SMsg {
    SMsg::Lease(pb::Lease {
        units: Vec::new(),
        target: target.into(),
        cluster: Some(cluster(kind)),
        applied_revision: applied.into(),
        watch: Some(pb::Watch {
            health: Some(prost_types::Duration {
                seconds: health as i64,
                nanos: 0,
            }),
            drift: Some(prost_types::Duration {
                seconds: drift as i64,
                nanos: 0,
            }),
        }),
        drift_in: None,
    })
}

fn release(target: &str) -> SMsg {
    SMsg::Release(pb::Release {
        target: target.into(),
        reason: "another host stewards the cluster".into(),
    })
}

fn target_status(msg: &AMsg) -> Option<pb::TargetStatus> {
    match msg {
        AMsg::TargetStatus(s) => Some(s.clone()),
        _ => None,
    }
}

fn drift(msg: &AMsg) -> Option<pb::Drift> {
    match msg {
        AMsg::Drift(d) => Some(d.clone()),
        _ => None,
    }
}

fn is_heartbeat(msg: &AMsg) -> bool {
    matches!(msg, AMsg::Heartbeat(_))
}

/// Plans and applies `revision` to `target` over `session`, as a rollout
/// would, and returns the bundle digest.
async fn apply_cluster(
    h: &Harness,
    session: &mut ServerSession,
    target: &str,
    kind: &str,
    revision: &str,
    files: &[(&str, &str)],
) -> String {
    let digest = h.fleet.add_revision(revision, bundle_files(files));
    session
        .send(targeted_assign(target, kind, revision, &digest))
        .await;
    session
        .send(SMsg::Plan(pb::RequestPlan {
            target: target.into(),
            workload: String::new(),
            revision: revision.into(),
            units: Vec::new(),
        }))
        .await;
    let planned = session.expect(plan_result).await;
    assert_eq!(
        (planned.target.as_str(), planned.error.as_str()),
        (target, "")
    );
    session
        .send(targeted_assign(target, kind, revision, &digest))
        .await;
    session
        .send(SMsg::Apply(pb::Apply {
            target: target.into(),
            approval_digest: planned.approval_digest.clone(),
            ..apply(revision, &planned.digest)
        }))
        .await;
    let result = session.expect(apply_result).await;
    assert!(result.succeeded, "{result:?}");
    digest
}

fn paste_files() -> Vec<(&'static str, &'static str)> {
    vec![
        ("buckle.yaml", NOMAD_FLEET),
        (
            "nomad/paste/unit.yaml",
            "spec:\n  resources: [paste.nomad.hcl]\n",
        ),
        ("nomad/paste/paste.nomad.hcl", PASTE_JOB),
    ]
}

fn grafana_files() -> Vec<(&'static str, &'static str)> {
    vec![
        ("buckle.yaml", KUBE_FLEET),
        (
            "kubernetes/grafana/unit.yaml",
            "vars: { version: \"11.3.1\" }\nspec:\n  namespace: monitoring\n  resources:\n    - grafana.yaml.j2\n",
        ),
        ("kubernetes/grafana/grafana.yaml.j2", GRAFANA),
    ]
}

/// The first health report after `since` came from the watch waking on a
/// change, not from the health timer.
fn woke_early(since: tokio::time::Instant, timer: Duration) {
    let elapsed = since.elapsed();
    assert!(
        elapsed < timer,
        "the watch did not wake on the change: read after {elapsed:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_leased_nomad_cluster_reports_health_when_its_jobs_change_and_stops_when_released() {
    let nomad = buckle_nomad::testing::FakeNomad::new();
    let mut h = Harness::start(Setup {
        cluster: Some(nomad.clone()),
        ..Default::default()
    })
    .await;
    let mut session = h.sessions.accept().await;
    session.send(welcome(None, None)).await;
    apply_cluster(&h, &mut session, NOMAD, "nomad", "rev1", &paste_files()).await;

    // The lease starts the watch: the cluster answers, and its applied
    // revision's health is read once, as a drift-scope report.
    session.send(lease(NOMAD, "nomad", "rev1", 60, 600)).await;
    let seen = session.collect_until(|m| health_report(m).is_some()).await;
    let status = seen
        .iter()
        .find_map(|(_, m)| target_status(m))
        .expect("reachability is reported with the lease");
    assert_eq!((status.target.as_str(), status.reachable), (NOMAD, true));
    let report = seen.iter().find_map(|(_, m)| health_report(m)).unwrap();
    assert_eq!(report.target, NOMAD);
    assert_eq!(report.scope, pb::HealthScope::Drift as i32);
    assert_eq!(report.revision, "rev1");
    assert!(report.request_id.is_empty(), "unsolicited: {report:?}");
    assert!(
        !report.results.is_empty() && report.results.iter().all(|r| r.passed),
        "{report:?}"
    );

    // A write to the cluster ends the long poll: health is read again
    // once it settles, well before the health timer.
    let since = tokio::time::Instant::now();
    nomad.deployment_outcome("failed");
    let report = session.expect(health_report).await;
    assert_eq!(report.target, NOMAD);
    woke_early(since, Duration::from_secs(60));

    // Released: the lane closes and the cluster is no longer read.
    session.send(release(NOMAD)).await;
    nomad.deployment_outcome("successful");
    let quiet = session.collect_until(is_heartbeat).await;
    let quiet = session
        .collect_until(is_heartbeat)
        .await
        .into_iter()
        .chain(quiet);
    assert!(
        quiet
            .clone()
            .all(|(_, m)| health_report(&m).is_none() && target_status(&m).is_none()),
        "{:?}",
        quiet.map(|(_, m)| m).collect::<Vec<_>>()
    );
    h.stop().await.expect("clean exit");
}

/// A cluster that answers says what it runs on, and why it cannot take work
/// yet; the server hears of each change.
#[tokio::test(start_paused = true)]
async fn a_cluster_says_what_it_runs_on_and_when_it_is_ready() {
    let nomad = buckle_nomad::testing::FakeNomad::new();
    nomad.node("1", "pi-1", "down", true, false);
    let mut h = Harness::start(Setup {
        cluster: Some(nomad.clone()),
        ..Default::default()
    })
    .await;
    let mut session = h.sessions.accept().await;
    session.send(welcome(None, None)).await;
    session.send(lease(NOMAD, "nomad", "", 60, 600)).await;
    let status = session.expect(target_status).await;
    assert!(status.reachable && status.waiting, "{status:?}");
    assert!(!status.error.is_empty());

    // Its machine is back, and the node from before is still listed.
    nomad.node("2", "pi-1", "ready", true, false);
    let status = session.expect(target_status).await;
    assert!(status.reachable && !status.waiting, "{status:?}");
    let machines = status.machines.unwrap_or_default().machines;
    let machines: Vec<_> = machines.iter().map(|m| (&*m.name, m.available)).collect();
    assert_eq!(machines, [("pi-1", true)]);
    h.stop().await.expect("clean exit");
}

#[tokio::test(start_paused = true)]
async fn a_lease_without_an_applied_revision_probes_the_cluster() {
    let nomad = buckle_nomad::testing::FakeNomad::new();
    let mut h = Harness::start(Setup {
        cluster: Some(nomad.clone()),
        ..Default::default()
    })
    .await;
    let mut session = h.sessions.accept().await;
    session.send(welcome(None, None)).await;
    session.send(lease(NOMAD, "nomad", "", 60, 600)).await;
    let status = session.expect(target_status).await;
    assert_eq!((status.target.as_str(), status.reachable), (NOMAD, true));
    assert!(
        nomad
            .requests()
            .iter()
            .any(|(m, p)| m == "GET" && p == "/v1/status/leader"),
        "{:?}",
        nomad.requests()
    );
    // Nothing applied: no health to report before the heartbeat.
    let until_beat = session.collect_until(is_heartbeat).await;
    assert!(until_beat.iter().all(|(_, m)| health_report(m).is_none()));
    h.stop().await.expect("clean exit");
}

#[tokio::test(start_paused = true)]
async fn a_leased_kubernetes_cluster_wakes_on_its_watch_stream() {
    let kube = buckle_kube::testing::FakeKube::new();
    let mut h = Harness::start(Setup {
        kube: Some(kube.clone()),
        ..Default::default()
    })
    .await;
    let mut session = h.sessions.accept().await;
    session.send(welcome(None, None)).await;
    apply_cluster(
        &h,
        &mut session,
        KUBE,
        "kubernetes",
        "rev1",
        &grafana_files(),
    )
    .await;

    session
        .send(lease(KUBE, "kubernetes", "rev1", 60, 600))
        .await;
    let seen = session.collect_until(|m| health_report(m).is_some()).await;
    assert!(
        seen.iter()
            .find_map(|(_, m)| target_status(m))
            .is_some_and(|s| s.reachable),
        "{seen:?}"
    );
    let report = seen.iter().find_map(|(_, m)| health_report(m)).unwrap();
    assert_eq!(
        (report.target.as_str(), report.revision.as_str()),
        (KUBE, "rev1")
    );

    // An out-of-band edit arrives on the watch stream: health is read
    // again once it settles, well before the health timer.
    let since = tokio::time::Instant::now();
    kube.edit(
        "apps/v1",
        "Deployment",
        "monitoring",
        "grafana",
        "kubectl",
        serde_json::json!({"spec": {"replicas": 2}}),
    );
    let report = session.expect(health_report).await;
    assert_eq!(report.target, KUBE);
    woke_early(since, Duration::from_secs(60));
    h.stop().await.expect("clean exit");
}

#[tokio::test(start_paused = true)]
async fn drift_is_planned_every_interval_and_reported_only_as_a_report() {
    let kube = buckle_kube::testing::FakeKube::new();
    let mut h = Harness::start(Setup {
        kube: Some(kube.clone()),
        ..Default::default()
    })
    .await;
    let mut session = h.sessions.accept().await;
    session.send(welcome(None, None)).await;
    apply_cluster(
        &h,
        &mut session,
        KUBE,
        "kubernetes",
        "rev1",
        &grafana_files(),
    )
    .await;

    session
        .send(lease(KUBE, "kubernetes", "rev1", 600, 5))
        .await;
    let first = session.expect(drift).await;
    assert_eq!(
        (first.target.as_str(), first.revision.as_str()),
        (KUBE, "rev1")
    );
    assert_eq!((first.changes, first.plan_digest.as_str()), (0, ""));

    // Someone changes the image under us: the next pass reports it, and
    // corrects nothing.
    kube.edit(
        "apps/v1",
        "Deployment",
        "monitoring",
        "grafana",
        "kubectl",
        serde_json::json!({"spec": {"template": {"spec": {"containers": [{"name": "grafana", "image": "grafana:0.0.1"}]}}}}),
    );
    let seen = session
        .collect_until(|m| drift(m).is_some_and(|d| d.changes > 0))
        .await;
    let drifted = seen
        .iter()
        .filter_map(|(_, m)| drift(m))
        .find(|d| d.changes > 0)
        .unwrap();
    assert!(drifted.repaired_units.is_empty());
    assert!(!drifted.plan_digest.is_empty() && !drifted.plan_json.is_empty());
    let image = kube
        .object("apps/v1", "Deployment", "monitoring", "grafana")
        .unwrap()["spec"]["template"]["spec"]["containers"][0]["image"]
        .clone();
    assert_eq!(
        image, "grafana:0.0.1",
        "report-only: the cluster was not touched"
    );
    h.stop().await.expect("clean exit");
}

#[tokio::test(start_paused = true)]
async fn a_cluster_is_looked_at_as_often_as_a_unit_asks() {
    let mut h = Harness::start(Setup {
        kube: Some(buckle_kube::testing::FakeKube::new()),
        ..Default::default()
    })
    .await;
    let mut session = h.sessions.accept().await;
    session.send(welcome(None, None)).await;
    let mut files = grafana_files();
    let unit = format!("drift: {{ every: 2m }}\n{}", files[1].1);
    files[1].1 = &unit;
    apply_cluster(&h, &mut session, KUBE, "kubernetes", "rev1", &files).await;

    session
        .send(lease(KUBE, "kubernetes", "rev1", 600, 600))
        .await;
    session.expect(drift).await;
    let last = tokio::time::Instant::now();
    session.expect(drift).await;
    assert_eq!(last.elapsed().as_secs(), 120);
    h.stop().await.expect("clean exit");
}

#[rstest::rstest]
#[case::whole_cluster(None)]
#[case::one_placement(Some("grafana"))]
#[tokio::test(start_paused = true)]
async fn a_drift_check_the_server_asks_for_runs_on_the_lane_at_once(
    #[case] workload: Option<&str>,
) {
    let kube = buckle_kube::testing::FakeKube::new();
    let mut h = Harness::start(Setup {
        kube: Some(kube.clone()),
        ..Default::default()
    })
    .await;
    let mut session = h.sessions.accept().await;
    session.send(welcome(None, None)).await;
    apply_cluster(
        &h,
        &mut session,
        KUBE,
        "kubernetes",
        "rev1",
        &grafana_files(),
    )
    .await;
    session
        .send(lease(KUBE, "kubernetes", "rev1", 600, 3600))
        .await;
    kube.edit(
        "apps/v1",
        "Deployment",
        "monitoring",
        "grafana",
        "kubectl",
        serde_json::json!({"spec": {"template": {"spec": {"containers": [{"name": "grafana", "image": "grafana:0.0.1"}]}}}}),
    );

    let asked = tokio::time::Instant::now();
    session
        .send(SMsg::CheckDrift(pb::CheckDrift {
            target: KUBE.into(),
            workload: workload.unwrap_or_default().into(),
        }))
        .await;
    let reported = session.expect(drift).await;
    assert!(
        asked.elapsed() < Duration::from_secs(60),
        "ran {:?} after it was asked for, not on the timer",
        asked.elapsed()
    );
    assert_eq!(reported.target, KUBE);
    assert_eq!(reported.workload, workload.unwrap_or_default());
    assert!(
        reported.changes > 0 && reported.repaired_units.is_empty(),
        "{reported:?}"
    );
    h.stop().await.expect("clean exit");
}

fn targeted_health(
    target: &str,
    request_id: &str,
    scope: pb::HealthScope,
    until: Option<chrono::DateTime<chrono::Utc>>,
) -> SMsg {
    placement_health(target, "", request_id, scope, until)
}

fn placement_health(
    target: &str,
    workload: &str,
    request_id: &str,
    scope: pb::HealthScope,
    until: Option<chrono::DateTime<chrono::Utc>>,
) -> SMsg {
    SMsg::Health(pb::RunHealth {
        target: target.into(),
        workload: workload.into(),
        revision: "rev1".into(),
        request_id: request_id.into(),
        scope: scope as i32,
        modules: vec![],
        until: until.map(crate::transport::convert::timestamp),
        traceparent: String::new(),
    })
}

/// A cluster's bake the server moved past ends at once, so the next phase's
/// gate is answered on the lane without waiting out the old window.
#[tokio::test(start_paused = true)]
async fn a_cluster_bake_ends_when_the_server_moves_past_it() {
    let nomad = buckle_nomad::testing::FakeNomad::new();
    let mut h = Harness::start(Setup {
        cluster: Some(nomad.clone()),
        ..Default::default()
    })
    .await;
    let mut session = h.sessions.accept().await;
    session.send(welcome(None, None)).await;
    apply_cluster(&h, &mut session, NOMAD, "nomad", "rev1", &paste_files()).await;

    let until = chrono::Utc::now() + chrono::Duration::minutes(15);
    session
        .send(targeted_health(
            NOMAD,
            "bake-1",
            pb::HealthScope::Bake,
            Some(until),
        ))
        .await;
    assert_eq!(session.expect(health_report).await.request_id, "bake-1");
    let since = tokio::time::Instant::now();
    session
        .send(targeted_health(
            NOMAD,
            "gate-1",
            pb::HealthScope::Rollout,
            None,
        ))
        .await;
    let gate = session
        .expect(|m| health_report(m).filter(|r| r.request_id == "gate-1"))
        .await;
    assert_eq!(gate.target, NOMAD);
    assert!(
        since.elapsed() < Duration::from_secs(120),
        "answered only after {:?}",
        since.elapsed()
    );
    h.stop().await.expect("clean exit");
}

const WEB_JOB: &str = r#"{"ID": "web", "Type": "service", "TaskGroups": [{"Name": "web", "Count": 1, "Tasks": [{"Name": "web"}]}]}"#;

fn two_workloads() -> Vec<(&'static str, &'static str)> {
    let mut files = paste_files();
    files.extend([
        (
            "nomad/web/unit.yaml",
            "spec:\n  resources: [web.nomad.hcl]\n",
        ),
        ("nomad/web/web.nomad.hcl", WEB_JOB),
    ]);
    files
}

/// Plans `workload`'s placement of `revision` and sends its Apply, as a
/// rollout would; returns once the plan is back and the Apply is sent.
async fn start_placement(session: &mut ServerSession, digest: &str, workload: &str) {
    session
        .send(targeted_assign(NOMAD, "nomad", "rev1", digest))
        .await;
    session
        .send(SMsg::Plan(pb::RequestPlan {
            target: NOMAD.into(),
            workload: workload.into(),
            revision: "rev1".into(),
            units: Vec::new(),
        }))
        .await;
    let planned = session
        .expect(|m| plan_result(m).filter(|p| p.workload == workload))
        .await;
    assert_eq!(planned.error, "", "{workload}");
    session
        .send(targeted_assign(NOMAD, "nomad", "rev1", digest))
        .await;
    session
        .send(SMsg::Apply(pb::Apply {
            target: NOMAD.into(),
            workload: workload.into(),
            approval_digest: planned.approval_digest.clone(),
            ..apply("rev1", &planned.digest)
        }))
        .await;
}

/// A cluster's placements apply side by side: one waiting on its
/// deployment does not hold a sibling's plan or apply.
#[tokio::test(start_paused = true)]
async fn placements_apply_side_by_side() {
    let nomad = buckle_nomad::testing::FakeNomad::new();
    let mut h = Harness::start(Setup {
        cluster: Some(nomad.clone()),
        ..Default::default()
    })
    .await;
    let mut session = h.sessions.accept().await;
    session.send(welcome(None, None)).await;
    let digest = h.fleet.add_revision("rev1", bundle_files(&two_workloads()));
    nomad.hold("default", "paste");

    start_placement(&mut session, &digest, "paste").await;
    start_placement(&mut session, &digest, "web").await;
    let first = tokio::time::timeout(Duration::from_secs(120), session.expect(apply_result))
        .await
        .expect("web's apply waited behind paste's deployment");
    assert_eq!(first.workload, "web", "{first:?}");
    assert!(first.succeeded, "{first:?}");

    nomad.release("default", "paste");
    let second = session.expect(apply_result).await;
    assert_eq!(second.workload, "paste", "{second:?}");
    assert!(second.succeeded, "{second:?}");
    h.stop().await.expect("clean exit");
}

/// One placement's bake samples beside the cluster's lane: a sibling
/// placement's baseline or plan is answered at once, not after the bake's
/// window, and the bake keeps sampling (regression: a canary bake held the
/// whole cluster, leaving its other workloads "baseline" and "plan pending").
#[rstest::rstest]
#[case::baseline(SMsg::Health(pb::RunHealth {
    target: NOMAD.into(),
    workload: "web".into(),
    revision: "rev1".into(),
    request_id: "baseline-web".into(),
    scope: pb::HealthScope::Baseline as i32,
    ..Default::default()
}))]
#[case::plan(SMsg::Plan(pb::RequestPlan {
    target: NOMAD.into(),
    workload: "web".into(),
    revision: "rev1".into(),
    units: Vec::new(),
}))]
#[tokio::test(start_paused = true)]
async fn a_placement_bake_does_not_hold_its_siblings(#[case] sibling: SMsg) {
    let nomad = buckle_nomad::testing::FakeNomad::new();
    let mut h = Harness::start(Setup {
        cluster: Some(nomad.clone()),
        ..Default::default()
    })
    .await;
    let mut session = h.sessions.accept().await;
    session.send(welcome(None, None)).await;
    let digest = apply_cluster(&h, &mut session, NOMAD, "nomad", "rev1", &paste_files()).await;

    let until = chrono::Utc::now() + chrono::Duration::minutes(15);
    session
        .send(placement_health(
            NOMAD,
            "paste",
            "bake-paste",
            pb::HealthScope::Bake,
            Some(until),
        ))
        .await;
    assert_eq!(session.expect(health_report).await.request_id, "bake-paste");

    let since = tokio::time::Instant::now();
    session
        .send(targeted_assign(NOMAD, "nomad", "rev1", &digest))
        .await;
    session.send(sibling).await;
    let answered = |m: &AMsg| match m {
        AMsg::Health(r) if r.workload == "web" => Some(()),
        AMsg::Plan(p) if p.workload == "web" => Some(()),
        _ => None,
    };
    session.expect(answered).await;
    assert!(
        since.elapsed() < Duration::from_secs(60),
        "the sibling was answered only after {:?}",
        since.elapsed()
    );
    let sampled = session
        .expect(|m| health_report(m).filter(|r| r.request_id == "bake-paste"))
        .await;
    assert_eq!(sampled.workload, "paste");
    h.stop().await.expect("clean exit");
}

/// A steward acts on a node as soon as it is asked, with nothing applied
/// and no lane open, and names the request in its answer. A failure is an
/// answer too: the host waiting for it is not left to time out.
#[tokio::test(start_paused = true)]
async fn a_steward_answers_node_operations() {
    let nomad = buckle_nomad::testing::FakeNomad::new();
    nomad.node("n-1", "web-1", "ready", false, false);
    nomad.node("n-2", "twin", "ready", true, false);
    nomad.node("n-3", "twin", "ready", true, false);
    let mut h = Harness::start(Setup {
        cluster: Some(nomad.clone()),
        ..Default::default()
    })
    .await;
    let mut session = h.sessions.accept().await;
    session.send(welcome(None, None)).await;
    let ask = |op_id: &str, node: &str| {
        SMsg::NodeOperation(pb::RunNodeOperation {
            op_id: op_id.into(),
            target: NOMAD.into(),
            cluster: Some(cluster("nomad")),
            op: pb::NodeOp::Undrain as i32,
            node: node.into(),
            ..Default::default()
        })
    };
    let done = |m: &AMsg| match m {
        AMsg::NodeOperation(d) => Some(d.clone()),
        _ => None,
    };

    session.send(ask("op-1", "web-1")).await;
    let undrained = session.expect(done).await;
    session.send(ask("op-2", "twin")).await;
    let ambiguous = session.expect(done).await;

    assert_eq!(undrained.op_id, "op-1");
    let result = undrained.result.expect("it went through");
    assert!(result.changed && result.eligible, "{result:?}");
    assert_eq!(
        nomad.node_state("n-1").unwrap()["SchedulingEligibility"],
        "eligible"
    );
    assert_eq!(ambiguous.op_id, "op-2");
    assert!(ambiguous.result.is_none() && !ambiguous.error.is_empty());
}

/// Two lanes given a revision at once share one copy of it: neither unpacks
/// it again under the other.
#[tokio::test]
async fn lanes_given_the_same_revision_fetch_it_once() {
    let mut h = Harness::start(Setup::default()).await;
    let bundle = bundle_files(&[("buckle.yaml", NOMAD_FLEET)]);
    let digest = h.fleet.add_revision("r1", bundle);
    let mut session = h.sessions.accept().await;
    session.send(welcome(None, None)).await;
    session.send(assign("r1", &digest)).await;
    session
        .send(targeted_assign(NOMAD, "nomad", "r1", &digest))
        .await;
    for target in ["", NOMAD] {
        let plan = pb::RequestPlan {
            target: target.into(),
            revision: "r1".into(),
            ..Default::default()
        };
        session.send(SMsg::Plan(plan)).await;
    }
    for _ in 0..2 {
        session.expect(plan_result).await;
    }
    assert_eq!(h.fleet.fetches(), 1);
}
