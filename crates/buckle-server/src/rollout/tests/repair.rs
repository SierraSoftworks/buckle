//! Repairs: what drifted is put back when someone asks, or where its unit
//! says that nobody need be asked.

use super::unchanged::{self, CHANGED, ON_CANARY, complete, placements, revision, rows_of};
use super::*;
use buckle_api::RepairScope;
use rstest::rstest;

fn scope(target: Option<&str>, units: &[&str]) -> RepairScope {
    RepairScope {
        target: target.map(str::to_owned),
        units: units.iter().map(|u| (*u).to_owned()).collect(),
    }
}

async fn repair(h: &Harness, scope: RepairScope) -> Result<String, CommandError> {
    let note = String::new();
    h.command(Command::Repair { scope, note }).await
}

/// Everything on `r1`, as the hosts say themselves too.
async fn on_r1() -> Harness {
    let h = unchanged::on_r1().await;
    for host in ["pi-1", "n1"] {
        let set = h
            .store
            .call(|db| db.hosts().set_applied_revision(host, "r1"));
        set.await.unwrap();
    }
    h
}

/// The rows of a rollout, each with the units it is for where that is not
/// all of them.
fn rows_with_units(rows: &[RolloutHostRecord]) -> Vec<(String, Option<Vec<String>>)> {
    rows_of(rows)
        .into_iter()
        .map(|key| {
            let row = rows.iter().find(|r| r.host == key);
            (key, row.and_then(|r| r.runtime.units.clone()))
        })
        .collect()
}

#[rstest]
#[case::one_unit(scope(Some("pi-1"), &["web"]), &[("pi-1", Some("web"))])]
#[case::one_unit_by_its_path(scope(Some("pi-1"), &["host/web"]), &[("pi-1", Some("web"))])]
#[case::one_unit_twice(scope(Some("pi-1"), &["web", "host/web"]), &[("pi-1", Some("web"))])]
#[case::one_host(scope(Some("pi-1"), &[]), &[("pi-1", None)])]
#[case::one_workload(scope(Some(CLUSTER), &["app"]), &[("home-nomad/app", None)])]
#[case::one_workload_by_its_path(scope(Some(CLUSTER), &["nomad/app"]), &[("home-nomad/app", None)])]
#[case::one_cluster(
    scope(Some(CLUSTER), &[]),
    &[("home-nomad/app", None), ("home-nomad/postgres", None)]
)]
#[case::a_unit_on_every_target(scope(None, &["host/web"]), &[("n1", Some("web")), ("pi-1", Some("web"))])]
#[case::units_of_two_drivers(
    scope(None, &["host/web", "nomad/app"]),
    &[("home-nomad/app", None), ("n1", Some("web")), ("pi-1", Some("web"))]
)]
#[case::everything(
    scope(None, &[]),
    &[("home-nomad/app", None), ("home-nomad/postgres", None), ("n1", None), ("pi-1", None)]
)]
#[tokio::test(start_paused = true)]
async fn a_repair_plans_what_it_was_asked_for(
    #[case] scope: RepairScope,
    #[case] rows: &[(&str, Option<&str>)],
) {
    let h = on_r1().await;
    let before = placements(&h, "pi-1").await;
    let id = repair(&h, scope).await.unwrap();
    h.idle(300).await;
    assert!(h.applies().is_empty(), "nobody approved it yet");

    let (record, found) = complete(&h, &id).await;
    let wanted: Vec<(String, Option<Vec<String>>)> = rows
        .iter()
        .map(|(row, unit)| ((*row).to_owned(), unit.map(|u| vec![u.to_owned()])))
        .collect();
    assert_eq!(rows_with_units(&found), wanted);
    assert!(found.iter().all(|r| r.state == HostPhase::Healthy));
    assert_eq!(h.applies().len(), rows.len());
    assert!(!record.runtime.stragglers_open);
    assert_eq!(placements(&h, "pi-1").await, before);

    // The next commit plans what it changes, as if nothing had happened.
    revision(&h, "r2", &[("host/web/unit.yaml", CHANGED)]).await;
    let id = h.start("r2").await;
    let (_, found) = complete(&h, &id).await;
    assert_eq!(rows_of(&found), ["n1", "pi-1"]);
}

#[rstest]
#[case::no_such_target(scope(Some("pi-9"), &[]), "pi-9")]
#[case::no_such_unit(scope(Some("pi-1"), &["dns"]), "dns")]
#[case::a_unit_of_another_driver(scope(Some("pi-1"), &["nomad/web"]), "nomad/web")]
#[case::a_name_without_a_target(scope(None, &["web"]), "path")]
#[case::a_path_nobody_has(scope(None, &["host/dns"]), "host/dns")]
#[case::an_offline_host(scope(Some("n1"), &["web"]), "offline")]
#[tokio::test(start_paused = true)]
async fn a_repair_that_could_do_nothing_is_refused(#[case] scope: RepairScope, #[case] why: &str) {
    let mut h = on_r1().await;
    h.disconnect("n1");
    h.idle(5).await;
    let refused = repair(&h, scope).await.unwrap_err();
    assert!(refused.to_string().contains(why), "{refused}");
}

/// A repair covers what it was asked for, whatever the last commit changed.
#[tokio::test(start_paused = true)]
async fn a_repair_after_a_small_rollout_plans_everything() {
    let h = on_r1().await;
    revision(&h, "r2", &[("host/web/unit.yaml", CHANGED)]).await;
    complete(&h, &h.start("r2").await).await;
    h.applied("pi-1", "r2").await;
    h.log.lock().unwrap().clear();
    let id = repair(&h, scope(Some("pi-1"), &[])).await.unwrap();
    complete(&h, &id).await;
    let plans = h.sent(|_, m| matches!(m, SMsg::Plan(_)));
    let asked: Vec<Vec<String>> = plans
        .into_iter()
        .map(|(_, _, m)| match m {
            SMsg::Plan(p) => p.units,
            _ => unreachable!(),
        })
        .collect();
    assert!(
        !asked.is_empty() && asked.iter().all(Vec::is_empty),
        "{asked:?}"
    );
}

/// A unit that a label took away since is on the host still, and reported as
/// drift.
#[tokio::test(start_paused = true)]
async fn a_unit_that_was_taken_away_can_be_repaired() {
    let h = on_r1().await;
    revision(&h, "r2", &[("host/web/unit.yaml", ON_CANARY)]).await;
    complete(&h, &h.start("r2").await).await;
    h.applied("pi-1", "r2").await;
    let other = [("tier".to_owned(), "other".to_owned())].into();
    h.store
        .call(move |db| db.hosts().set_labels("pi-1", &other).map(|_| ()))
        .await
        .unwrap();
    h.handle.host_changed("pi-1");
    let id = repair(&h, scope(Some("pi-1"), &["web"])).await.unwrap();
    let (_, rows) = complete(&h, &id).await;
    assert_eq!(
        rows_with_units(&rows),
        [("pi-1".into(), Some(vec!["web".into()]))]
    );
}

/// What is there is not drift where the host runs something else.
#[tokio::test(start_paused = true)]
async fn a_host_that_is_not_on_the_stable_revision_is_not_repaired() {
    let h = on_r1().await;
    let missed = |db: &crate::store::Db<'_>| db.hosts().set_applied_revision("pi-1", "r0");
    h.store.call(missed).await.unwrap();
    let refused = repair(&h, scope(Some("pi-1"), &["web"])).await.unwrap_err();
    assert!(refused.to_string().contains("stable"), "{refused}");
}

#[tokio::test(start_paused = true)]
async fn a_repair_has_nothing_to_roll_back_to() {
    let h = on_r1().await;
    let id = repair(&h, scope(Some("pi-1"), &[])).await.unwrap();
    let note = String::new();
    let refused = h
        .command(Command::Rollback {
            rollout: id.clone(),
            note,
        })
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("rolled back"), "{refused}");
}

/// A repair nobody has approved does not hold up a commit.
#[tokio::test(start_paused = true)]
async fn a_commit_takes_over_from_a_repair_that_waits() {
    let h = on_r1().await;
    let id = repair(&h, scope(Some("pi-1"), &["web"])).await.unwrap();
    h.idle(300).await;
    revision(&h, "r2", &[("host/web/unit.yaml", CHANGED)]).await;
    let next = h.start("r2").await;
    let (waited, _) = h.snapshot(&id).await;
    assert_eq!(waited.state, RolloutState::Aborted);
    assert_eq!(waited.runtime.superseded_by.as_deref(), Some(&*next));
    complete(&h, &next).await;
}

/// One that is applying finishes what it is doing, no more.
#[tokio::test(start_paused = true)]
async fn a_commit_takes_over_from_a_repair_part_way() {
    let h = on_r1().await;
    h.script("pi-1", |s| s.silent_baseline = true);
    let id = repair(&h, scope(None, &[])).await.unwrap();
    h.wait(&id, "a plan to approve", |_, rows| {
        host(rows, "pi-1").state == HostPhase::Planned
    })
    .await;
    h.idle(5).await;
    h.command(Command::Approve {
        target: None,
        rollout: id.clone(),
        phase: "canary".into(),
        digests: vec!["r1:web,app,logs".into()],
        note: String::new(),
    })
    .await
    .unwrap();
    h.wait(&id, "it to apply", |_, rows| {
        host(rows, "pi-1").state.in_flight()
    })
    .await;
    revision(&h, "r2", &[("host/web/unit.yaml", CHANGED)]).await;
    let next = h.start("r2").await;
    let (applying, _) = h.snapshot(&id).await;
    assert!(applying.is_active());
    h.script("pi-1", |s| s.silent_baseline = false);
    answer_baseline(&h, "pi-1");
    complete(&h, &next).await;
    let (ended, rows) = h.snapshot(&id).await;
    assert_eq!(ended.state, RolloutState::Aborted);
    assert_eq!(host(&rows, "pi-1").state, HostPhase::Healthy);
}

/// Each unit's own `drift.approval` says whether a cluster's drift is put
/// back unasked, and a unit that keeps drifting is not fought over.
#[rstest]
#[case::by_default("", false, false)]
#[case::always("drift: { approval: auto }\n", true, true)]
#[case::unless_it_deletes("drift: { approval: if_destructive }\n", false, true)]
#[case::it_deletes("drift: { approval: if_destructive }\n", true, false)]
#[tokio::test(start_paused = true)]
async fn a_cluster_unit_that_approves_it_is_repaired_unasked(
    #[case] policy: &str,
    #[case] deletes: bool,
    #[case] repaired: bool,
) {
    let h = on_r1().await;
    let app = TWO_WORKLOADS
        .iter()
        .find(|(path, _)| *path == "nomad/app/unit.yaml")
        .unwrap()
        .1;
    revision(
        &h,
        "r2",
        &[("nomad/app/unit.yaml", &format!("{policy}{app}"))],
    )
    .await;
    complete(&h, &h.start("r2").await).await;
    h.log.lock().unwrap().clear();

    let drift = || {
        let units = [("app".to_owned(), deletes), ("postgres".to_owned(), false)];
        h.handle.drifted(CLUSTER, None, units.into());
    };
    let applied = || -> Vec<String> {
        let applies = h.applies().into_iter();
        applies.map(|(_, _, a)| a.workload).collect()
    };
    drift();
    h.idle(600).await;
    let once: &[&str] = if repaired { &["app"] } else { &[] };
    assert_eq!(applied(), once);
    // It drifts again at once: left alone for a while.
    drift();
    h.idle(600).await;
    assert_eq!(applied(), once);
    h.idle(3600).await;
    drift();
    h.idle(600).await;
    assert_eq!(applied().len(), once.len() * 2);
}
