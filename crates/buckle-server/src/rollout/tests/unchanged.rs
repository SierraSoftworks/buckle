//! Rollouts leave alone what their commit did not change.

use super::*;
use buckle_api::State;
use rstest::rstest;
use std::collections::BTreeSet;

pub(super) const PHASES: &str = "  health: { bake: 30s }\n  phases:\n    - { name: canary, select: 'target.labels.tier == \"canary\"', approval: required }\n    - { name: all, select: 'true', parallel: 4 }\n";
pub(super) const UNITS: &[&str] = &["web", "app", "logs"];

/// A revision of [`UNITS`] on every host, `changed` being what differs from
/// the last one, and of `app` (needs `postgres`) and `postgres` on the
/// cluster.
pub(super) async fn revision(h: &Harness, id: &str, changed: &[(&str, &str)]) {
    let mut files: BTreeMap<String, String> = UNITS
        .iter()
        .map(|unit| {
            let task = format!(
                "spec:\n  tasks:\n    - file.copy: {{ dest: /etc/{unit}, content: \"{unit}\" }}\n"
            );
            (format!("host/{unit}/unit.yaml"), task)
        })
        .chain(
            TWO_WORKLOADS
                .iter()
                .map(|(path, content)| ((*path).to_owned(), (*content).to_owned())),
        )
        .collect();
    for (path, content) in changed {
        files.insert((*path).to_owned(), (*content).to_owned());
    }
    let files: Vec<(&str, &str)> = files
        .iter()
        .filter(|(_, content)| !content.is_empty())
        .map(|(path, content)| (path.as_str(), content.as_str()))
        .collect();
    h.revision_with(id, PHASES, NOMAD_CLUSTER, &files).await;
}

pub(super) async fn host_with_units(h: &mut Harness, name: &str, tier: &str) {
    h.enrol(name, tier).await;
    h.script(name, |s| {
        s.units = UNITS.iter().map(|u| (*u).to_owned()).collect();
    });
    h.connect(name, None);
}

/// `pi-1` in the canary phase, `n1` (which serves the cluster) and the
/// cluster in the other, all on `r1`.
pub(super) async fn on_r1() -> Harness {
    let mut h = Harness::new().await;
    revision(&h, "r1", &[]).await;
    host_with_units(&mut h, "pi-1", "canary").await;
    host_with_units(&mut h, "n1", "nomad").await;
    let id = h.start("r1").await;
    complete(&h, &id).await;
    h.log.lock().unwrap().clear();
    h
}

/// Approves what asks, until the rollout has completed.
pub(super) async fn complete(h: &Harness, id: &str) -> (RolloutRecord, Vec<RolloutHostRecord>) {
    for _ in 0..1000 {
        let (r, rows) = h.snapshot(id).await;
        if r.state == RolloutState::Completed {
            return (r, rows);
        }
        if r.runtime
            .phases
            .iter()
            .any(|p| p.state == buckle_api::PhaseState::AwaitingApproval)
        {
            let phase = &r.runtime.phases[r.runtime.current_phase];
            let digests = rows
                .iter()
                .filter(|row| row.phase == phase.name)
                .filter_map(|row| row.plan_digest.clone())
                .collect();
            let _ = h
                .command(Command::Approve {
                    target: None,
                    rollout: id.into(),
                    phase: phase.name.clone(),
                    digests,
                    note: String::new(),
                })
                .await;
        }
        h.idle(5).await;
    }
    let (r, rows) = h.snapshot(id).await;
    panic!("{id} did not complete: {:?} {rows:#?}", r.state);
}

/// The rows of a rollout, as `target` or `target/workload`.
pub(super) fn rows_of(rows: &[RolloutHostRecord]) -> Vec<String> {
    let mut out: Vec<String> = rows
        .iter()
        .map(|r| {
            buckle_api::placement_key(&r.host, Some(r.workload.as_str()).filter(|w| !w.is_empty()))
        })
        .collect();
    out.sort();
    out
}

pub(super) async fn placements(h: &Harness, target: &str) -> Vec<(String, String)> {
    let target = target.to_owned();
    h.store
        .call(move |db| db.placements().of(&target))
        .await
        .unwrap()
        .into_iter()
        .map(|p| (p.unit, p.revision))
        .collect()
}

pub(super) const CHANGED: &str =
    "spec:\n  tasks:\n    - file.copy: { dest: /etc/web, content: changed }\n";
pub(super) const ON_CANARY: &str = "when: 'target.labels.tier == \"canary\"'\nspec:\n  tasks:\n    - file.copy: { dest: /etc/web, content: web }\n";

/// Only what a commit gives something new is planned, applied and waited
/// for: the rest has no row and is counted.
#[rstest]
#[case::nothing(&[], &[], &[])]
#[case::a_host_unit(&[("host/web/unit.yaml", CHANGED)], &["n1", "pi-1"], &["web"])]
#[case::a_workload(
    &[("nomad/app/app.nomad.hcl", "job \"app\" { priority = 60 }\n")],
    &["home-nomad/app"],
    &[]
)]
#[case::a_unit_leaves_one_host(&[("host/web/unit.yaml", ON_CANARY)], &["n1", "pi-1"], &["web"])]
#[case::a_unit_is_removed(&[("host/logs/unit.yaml", "")], &["n1", "pi-1"], &["logs"])]
#[case::a_workload_is_removed(
    &[("nomad/app/unit.yaml", ""), ("nomad/app/app.nomad.hcl", "")],
    &["home-nomad/app"],
    &[]
)]
#[tokio::test(start_paused = true)]
async fn a_rollout_plans_what_its_commit_changed(
    #[case] changed: &[(&str, &str)],
    #[case] rows: &[&str],
    #[case] units: &[&str],
) {
    let h = on_r1().await;
    revision(&h, "r2", changed).await;
    if changed.iter().any(|(_, content)| *content == ON_CANARY) {
        h.script("n1", |s| s.units.retain(|unit| unit != "web"));
    }
    let id = h.start("r2").await;
    let (record, found) = complete(&h, &id).await;
    assert_eq!(rows_of(&found), rows);
    for row in found.iter().filter(|r| r.runtime.kind == TargetKind::Host) {
        let asked = row.runtime.units.clone().unwrap();
        assert_eq!(asked, units, "{}", row.host);
    }
    let total = 2 * UNITS.len() + 2;
    let counted: u32 = record.runtime.phases.iter().map(|p| p.unchanged).sum();
    assert!(counted as usize >= total - units.len() * 2 - 1, "{counted}");
    for (_, to, apply) in h.applies().iter().filter(|(.., a)| a.target.is_empty()) {
        for unit in UNITS {
            let asked = apply.units.iter().any(|u| u == unit);
            assert_eq!(asked, units.contains(unit), "{to}: {:?}", apply.units);
            let carried = apply.carried_units.iter().any(|u| u == unit);
            assert_eq!(carried, !units.contains(unit), "{to}: {unit}");
        }
    }
    // The next one has nothing to do.
    revision(&h, "r3", changed).await;
    let id = h.start("r3").await;
    let (_, found) = complete(&h, &id).await;
    assert_eq!(rows_of(&found), Vec::<String>::new());
    let stable = h.store.call(|db| db.kv().get("stable_revision")).await;
    assert_eq!(stable.unwrap().as_deref(), Some("r3"));
    for target in ["pi-1", "n1"] {
        let record = target_record(&h, target).await;
        assert_eq!(record.revision(), Some("r3"), "{target}");
    }
    assert_eq!(applied_revision(&h, CLUSTER).await.as_deref(), Some("r3"));
}

pub(super) async fn target_record(h: &Harness, id: &str) -> crate::store::HostRecord {
    let id = id.to_owned();
    let found = h.store.call(move |db| db.hosts().target(&id)).await;
    found.unwrap().unwrap()
}

/// What a removed unit or workload last applied goes with it.
#[tokio::test(start_paused = true)]
async fn what_was_removed_is_forgotten() {
    let h = on_r1().await;
    let gone = [
        ("host/logs/unit.yaml", ""),
        ("nomad/app/unit.yaml", ""),
        ("nomad/app/app.nomad.hcl", ""),
    ];
    revision(&h, "r2", &gone).await;
    let id = h.start("r2").await;
    complete(&h, &id).await;
    let at = |unit: &str, revision: &str| (unit.to_owned(), revision.to_owned());
    assert_eq!(
        placements(&h, "pi-1").await,
        [at("host/app", "r1"), at("host/web", "r1")]
    );
    assert_eq!(placements(&h, CLUSTER).await, [at("nomad/postgres", "r1")]);
}

/// How each unit stands on `target`, by what its current record says.
/// The units that the lists have, each with what it says.
async fn listed(h: &Harness) -> BTreeMap<String, String> {
    let all = crate::store::PlacementQuery {
        limit: 100,
        ..Default::default()
    };
    let found = h.store.read(move |db| db.placements().units(&all)).await;
    let items = found.unwrap().items.into_iter();
    items.map(|u| (u.unit, u.standing.message)).collect()
}

/// A unit shows from the rollout that is to bring it, and until a later
/// commit takes it back, though it was never applied.
#[tokio::test(start_paused = true)]
async fn a_unit_is_listed_before_it_is_first_applied() {
    let h = on_r1().await;
    let with = [
        (
            "nomad/fresh/unit.yaml",
            "spec:\n  resources: [fresh.nomad.hcl]\n",
        ),
        ("nomad/fresh/fresh.nomad.hcl", "job \"fresh\" {}\n"),
        ("host/web/unit.yaml", CHANGED),
    ];
    revision(&h, "r2", &with).await;
    let id = h.start("r2").await;
    h.wait(&id, "an approval", |r, _| {
        r.state == RolloutState::AwaitingApproval
    })
    .await;
    h.idle(5).await;
    assert!(listed(&h).await.contains_key("nomad/fresh"));
    assert!(
        placements(&h, CLUSTER)
            .await
            .iter()
            .all(|(unit, _)| !unit.contains("fresh"))
    );

    h.command(Command::Abort {
        rollout: id,
        note: String::new(),
    })
    .await
    .unwrap();
    h.idle(5).await;
    assert_eq!(listed(&h).await["nomad/fresh"], "Not applied yet");

    revision(&h, "r3", &[("host/web/unit.yaml", CHANGED)]).await;
    complete(&h, &h.start("r3").await).await;
    assert!(!listed(&h).await.contains_key("nomad/fresh"));
}

async fn standing(h: &Harness, target: &str, unit: &str) -> buckle_api::State {
    let (target, unit) = (target.to_owned(), unit.to_owned());
    let found = h
        .store
        .read(move |db| db.placements().state(&target, &unit));
    found.await.unwrap().unwrap().standing.state
}

/// A unit whose apply failed is planned again by the next rollout although
/// that changes nothing of it; the rest stays alone.
#[tokio::test(start_paused = true)]
async fn what_failed_to_apply_is_planned_again() {
    let h = on_r1().await;
    revision(&h, "r2", &[("host/web/unit.yaml", CHANGED)]).await;
    h.script("pi-1", |s| s.apply_fail = Some(vec!["web/http".into()]));
    let id = h.start("r2").await;
    h.wait(&id, "a plan to approve", |_, rows| {
        host(rows, "pi-1").state == HostPhase::Planned
    })
    .await;
    assert_eq!(standing(&h, "pi-1", "host/web").await, State::NeedsYou);
    h.command(Command::Approve {
        target: None,
        rollout: id.clone(),
        phase: "canary".into(),
        digests: vec!["r2:web".into()],
        note: String::new(),
    })
    .await
    .unwrap();
    h.wait(&id, "the failure", |_, rows| {
        host(rows, "pi-1").state == HostPhase::Failed
    })
    .await;
    assert_eq!(standing(&h, "pi-1", "host/web").await, State::Failed);
    assert_eq!(standing(&h, "pi-1", "host/app").await, State::Ok);
    h.command(Command::Abort {
        rollout: id.clone(),
        note: String::new(),
    })
    .await
    .unwrap();
    h.script("pi-1", |s| s.apply_fail = None);
    assert_eq!(standing(&h, "pi-1", "host/web").await, State::Failed);

    // Back to what ran before.
    revision(&h, "r3", &[]).await;
    let id = h.start("r3").await;
    let (_, rows) = complete(&h, &id).await;
    assert_eq!(rows_of(&rows), ["pi-1"], "n1 never left r1");
    assert_eq!(
        rows[0].runtime.units.as_deref(),
        Some(&["web".to_owned()][..])
    );
    assert_eq!(standing(&h, "pi-1", "host/web").await, State::Ok);
}

/// A host whose agent does not know of what it applied is planned whole.
#[rstest]
#[case::reinstalled(None, &["pi-1"])]
#[case::restored(Some("r0"), &["pi-1"])]
#[case::as_it_was(Some("r1"), &[])]
#[tokio::test(start_paused = true)]
async fn a_host_that_lost_its_state_is_planned_whole(
    #[case] applied: Option<&str>,
    #[case] rows: &[&str],
) {
    let mut h = on_r1().await;
    h.disconnect("pi-1");
    h.attach("pi-1");
    h.handle.connected(Connected {
        host: "pi-1".into(),
        applied_revision: applied.map(str::to_owned),
        known_revision: Some("r1".into()),
        new_session: true,
        ..Default::default()
    });
    h.idle(5).await;
    revision(&h, "r2", &[]).await;
    let id = h.start("r2").await;
    let (_, found) = complete(&h, &id).await;
    assert_eq!(rows_of(&found), rows);
    assert!(found.iter().all(|r| r.runtime.units.is_none()));
}

/// Rolling back puts back what the rollout changed, no more, and the next
/// commit changes it again where it still has it.
#[tokio::test(start_paused = true)]
async fn a_rollback_covers_what_the_rollout_changed() {
    let h = on_r1().await;
    revision(&h, "r2", &[("host/web/unit.yaml", CHANGED)]).await;
    h.script("n1", |s| s.bake_fail = true);
    let id = h.start("r2").await;
    for _ in 0..200 {
        let (r, rows) = h.snapshot(&id).await;
        if host(&rows, "n1").state == HostPhase::Failed || r.state == RolloutState::Paused {
            break;
        }
        if host(&rows, "pi-1").state == HostPhase::Planned {
            let _ = h
                .command(Command::Approve {
                    target: None,
                    rollout: id.clone(),
                    phase: "canary".into(),
                    digests: vec!["r2:web".into()],
                    note: String::new(),
                })
                .await;
        }
        h.idle(5).await;
    }
    h.command(Command::Rollback {
        rollout: id.clone(),
        note: String::new(),
    })
    .await
    .unwrap();
    h.wait_state(&id, RolloutState::RolledBack).await;
    let sent = h.sent(|_, m| matches!(m, SMsg::Rollback(_)));
    assert!(!sent.is_empty());
    for (_, to, m) in sent {
        let SMsg::Rollback(r) = m else { unreachable!() };
        assert_eq!(r.units, ["web"], "{to}");
        assert_eq!(r.carried_units, ["app", "logs"], "{to}");
    }
    let placed = placements(&h, "pi-1").await;
    assert!(
        placed.contains(&("host/web".into(), "r1".into())),
        "{placed:?}"
    );

    h.script("n1", |s| s.bake_fail = false);
    let changed = [
        ("host/web/unit.yaml", CHANGED),
        ("host/logs/unit.yaml", CHANGED),
    ];
    revision(&h, "r3", &changed).await;
    let id = h.start("r3").await;
    let (_, rows) = complete(&h, &id).await;
    let asked = host(&rows, "pi-1").runtime.units.clone().unwrap();
    assert_eq!(
        BTreeSet::from_iter(asked),
        BTreeSet::from(["logs".into(), "web".into()])
    );
}

/// A suspended unit that a commit changes keeps its record, so that it is
/// known to be there: it is changed, or removed, once it is resumed.
#[tokio::test(start_paused = true)]
async fn a_suspended_unit_stays_known() {
    let h = on_r1().await;
    let units = || async {
        let placed = placements(&h, "pi-1").await.into_iter();
        placed.map(|(unit, _)| unit).collect::<Vec<_>>()
    };
    h.applied("pi-1", "r1").await;
    h.suspend("pi-1", "web").await.unwrap();
    h.script("pi-1", |s| s.held = vec!["web".into()]);
    let changed = [
        ("host/web/unit.yaml", CHANGED),
        ("host/app/unit.yaml", CHANGED),
    ];
    revision(&h, "r2", &changed).await;
    complete(&h, &h.start("r2").await).await;
    assert_eq!(units().await, ["host/app", "host/logs", "host/web"]);
    assert_eq!(standing(&h, "pi-1", "host/web").await, State::Off);

    h.applied("pi-1", "r2").await;
    h.resume_unit("pi-1", "web").await.unwrap();
    h.script("pi-1", |s| s.held.clear());
    let gone = [("host/web/unit.yaml", ""), ("host/app/unit.yaml", CHANGED)];
    revision(&h, "r3", &gone).await;
    let (_, rows) = complete(&h, &h.start("r3").await).await;
    let asked = host(&rows, "pi-1").runtime.units.clone();
    assert_eq!(asked, Some(vec!["web".to_owned()]));
}

/// A unit that its plan has nothing to change of says nothing of the rollout
/// once it is planned.
#[tokio::test(start_paused = true)]
async fn a_unit_whose_plan_is_empty_is_in_sync() {
    let h = on_r1().await;
    h.script("pi-1", |s| s.still = vec!["app".into()]);
    let changed = [
        ("host/web/unit.yaml", CHANGED),
        ("host/app/unit.yaml", CHANGED),
    ];
    revision(&h, "r2", &changed).await;
    let id = h.start("r2").await;
    h.wait(&id, "a plan to approve", |_, rows| {
        host(rows, "pi-1").state == HostPhase::Planned
    })
    .await;
    assert_eq!(standing(&h, "pi-1", "host/web").await, State::NeedsYou);
    assert_ne!(standing(&h, "pi-1", "host/app").await, State::NeedsYou);
    complete(&h, &id).await;
    for unit in ["host/web", "host/app"] {
        assert_eq!(standing(&h, "pi-1", unit).await, State::Ok, "{unit}");
    }
}

/// A variable set where a secret is there is the same from one commit to
/// the next.
#[tokio::test(start_paused = true)]
async fn what_depends_on_a_secret_being_there_is_left_alone() {
    let h = on_r1().await;
    let fleet = format!(
        "{}vars:\n  - {{ when: 'secrets.TOKEN.present', values: {{ size: 2 }} }}\nsecrets:\n  TOKEN: {{ env: PATH }}\n",
        fleet_yaml_with(PHASES, NOMAD_CLUSTER)
    );
    let web = "spec:\n  tasks:\n    - file.copy: { dest: /etc/web, content: '{{ vars.size }}' }\n";
    let changed = [("buckle.yaml", &*fleet), ("host/web/unit.yaml", web)];
    revision(&h, "r2", &changed).await;
    let (_, rows) = complete(&h, &h.start("r2").await).await;
    assert_eq!(rows_of(&rows), ["n1", "pi-1"]);
    revision(&h, "r3", &changed).await;
    let (_, rows) = complete(&h, &h.start("r3").await).await;
    assert_eq!(rows_of(&rows), Vec::<String>::new());
}

/// Suspending a workload stops its jobs, so resuming it applies it although
/// no commit changed it.
#[tokio::test(start_paused = true)]
async fn a_resumed_workload_is_applied_again() {
    let h = on_r1().await;
    h.applied(CLUSTER, "r1").await;
    h.suspend(CLUSTER, "app").await.unwrap();
    h.idle(5).await;
    h.close_runs(CLUSTER).await;
    h.idle(5).await;
    h.resume_unit(CLUSTER, "app").await.unwrap();
    h.idle(600).await;
    let applied: Vec<String> = h.applies().into_iter().map(|(.., a)| a.workload).collect();
    assert_eq!(applied, ["app"]);
}

#[tokio::test(start_paused = true)]
async fn a_changed_units_plan_marks_the_drift_it_puts_back() {
    let h = on_r1().await;
    let units = |names: &[&str]| -> Vec<String> { names.iter().map(|n| (*n).into()).collect() };
    let drift = plan_json_changing(&units(&["web", "logs"]));
    h.store
        .call(move |db| db.drift().record("pi-1", true, &drift, Utc::now()))
        .await
        .unwrap();
    h.script("pi-1", |s| s.host_changes = Some(units(&["web", "app"])));
    let changed = [
        ("host/web/unit.yaml", CHANGED),
        ("host/app/unit.yaml", CHANGED),
    ];
    revision(&h, "r2", &changed).await;
    let id = h.start("r2").await;
    let (_, rows) = complete(&h, &id).await;
    let row = rows.into_iter().find(|r| r.host == "pi-1").unwrap();
    let marked: Vec<(String, bool)> = h
        .store
        .call(move |db| {
            let plans = crate::rollout::view::PlanViews::of(db, std::slice::from_ref(&row))?;
            let plan = crate::rollout::view::rollout_plan(&row, &plans).expect("a plan");
            let steps = plan.modules.iter();
            Ok(steps
                .flat_map(|m| m.steps.iter().map(|s| (m.module.clone(), s.drifted)))
                .collect())
        })
        .await
        .unwrap();
    assert_eq!(marked, [("web".into(), true), ("app".into(), false)]);
}

/// A cluster that is on no revision this server can read, as after an
/// upgrade, is watched at the stable one.
#[tokio::test(start_paused = true)]
async fn a_cluster_is_watched_at_the_stable_revision_after_an_upgrade() {
    let mut h = on_r1().await;
    h.applied(CLUSTER, "from-2x").await;
    h.disconnect("n1");
    h.idle(5).await;
    h.connect("n1", None);
    h.idle(60).await;
    let leases = h.sent(|_, m| matches!(m, SMsg::Lease(l) if l.target == CLUSTER));
    let Some((_, _, SMsg::Lease(lease))) = leases.last() else {
        panic!("no lease")
    };
    assert_eq!(lease.applied_revision, "r1");
}

/// A cluster that nothing was ever applied to has nothing to watch.
#[tokio::test(start_paused = true)]
async fn a_cluster_that_was_never_deployed_is_not_watched() {
    let mut h = Harness::new().await;
    let asks = "  health: { bake: 30s }\n  phases:\n    - { name: all, select: 'true', approval: required }\n";
    let mut files = vec![("host/web/unit.yaml", CHANGED)];
    h.revision_with("r1", asks, "", &files).await;
    host_with_units(&mut h, "n1", "nomad").await;
    complete(&h, &h.start("r1").await).await;
    // The cluster joins with its first workload, whose plan nobody approves.
    files.extend(TWO_WORKLOADS);
    h.revision_with("r2", asks, NOMAD_CLUSTER, &files).await;
    h.start("r2").await;
    h.idle(60).await;
    h.disconnect("n1");
    h.connect("n1", Some("r1"));
    h.idle(60).await;
    let watched = h.sent(|_, m| matches!(m, SMsg::Lease(l) if !l.applied_revision.is_empty()));
    assert!(watched.is_empty(), "{watched:?}");
}

/// A host that was paused during a rollout catches up on what its commit
/// changed, and on nothing else.
#[tokio::test(start_paused = true)]
async fn a_host_resumed_after_a_rollout_gets_what_the_commit_changed() {
    let h = on_r1().await;
    let status = |status| {
        h.store
            .call(move |db| db.hosts().set_status("pi-1", status))
    };
    status(HostStatus::Paused).await.unwrap();
    h.handle.host_changed("pi-1");
    revision(&h, "r2", &[("host/web/unit.yaml", CHANGED)]).await;
    let id = h.start("r2").await;
    complete(&h, &id).await;
    status(HostStatus::Active).await.unwrap();
    h.handle.host_changed("pi-1");
    h.wait(&id, "pi-1 caught up", |_, rows| {
        let row = rows.iter().find(|r| r.host == "pi-1");
        row.is_some_and(|r| r.state == HostPhase::Healthy)
    })
    .await;
    let asked: Vec<Vec<String>> = h
        .applies()
        .into_iter()
        .filter(|(_, host, _)| host == "pi-1")
        .map(|(.., apply)| apply.units)
        .collect();
    assert_eq!(asked.len(), 1);
    assert!(asked[0].contains(&"web".to_owned()), "{asked:?}");
}
