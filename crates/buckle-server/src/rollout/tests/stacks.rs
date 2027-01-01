//! Terraform stacks in a rollout.

use super::*;
use buckle_core::secrets::{Secret, SecretStore};
use buckle_core::stacks::StackOutput;
use rstest::rstest;

/// What the fake runner publishes of `stack`.
pub(super) fn zone(stack: &str, value: &str) -> SecretStore {
    let mut published = SecretStore::new();
    let value = StackOutput::Value(serde_json::json!(value));
    let outputs = [
        ("zone".to_owned(), value),
        ("token".to_owned(), StackOutput::Sensitive),
    ];
    published.outputs_mut().insert(stack, outputs.into());
    let name = buckle_core::stacks::OutputRef::new(stack, "token").secret_name();
    published.insert(Secret::new(
        name,
        "hunter2".into(),
        &InstallKey::from_bytes(KEY),
    ));
    published
}

const PHASES: &str = "  settle: 1m\n  health: { bake: 1m }\n  phases:\n    - { name: main, select: 'target.driver == \"terraform\"' }\n    - { name: hosts, select: 'target.labels.tier == \"web\"' }\n";
/// Stacks and hosts in one phase.
const ONE_PHASE: &str = "  settle: 1m\n  health: { bake: 1m }\n  phases:\n    - { name: all, select: 'target.driver == \"terraform\" || target.labels.tier in [\"web\", \"canary\"]' }\n";

const RUNNERS: &str =
    "  targets:\n    home: { driver: terraform, served_by: 'plugin.labels.tier == \"canary\"' }\n";

const TF: (&str, &str) = (
    "terraform/dns/main.tf",
    "output \"zone\" {\n  value = \"z\"\n}\noutput \"token\" {\n  value     = \"t\"\n  sensitive = true\n}\n",
);
const DNS: (&str, &str) = ("terraform/dns/unit.yaml", "");
/// A module that reads what `dns` publishes.
const WEB: (&str, &str) = (
    "host/web/unit.yaml",
    "when: 'target.labels.tier == \"web\"'\nspec:\n  tasks:\n    - command.run: { run: [\"echo\", \"{{ units['terraform/dns'].outputs.zone }}\"] }\n",
);

/// A host labelled `canary` that can run stacks (with the OpenTofu it has),
/// and one labelled `web`, both connected.
async fn fleet(opentofu: Option<&str>) -> Harness {
    let mut h = Harness::new().await;
    runner(&mut h, "pi-1", opentofu).await;
    h.enrol("web-1", "web").await;
    h.connect("web-1", None);
    h
}

async fn runner(h: &mut Harness, host: &str, opentofu: Option<&str>) {
    h.enrol(host, "canary").await;
    h.script(host, |s| {
        s.target_digest = Some("stack-plan".into());
        s.unchanged = true;
    });
    if let Some(version) = opentofu {
        has_opentofu(h, host, version).await;
    }
    h.connect(host, None);
}

async fn has_opentofu(h: &Harness, host: &str, version: &str) {
    let facts = serde_json::json!({"opentofu": {"version": version}});
    let (host, at) = (host.to_owned(), h.clock.now());
    h.store
        .call(move |db| db.hosts().record_facts(&host, &facts, at))
        .await
        .unwrap();
}

async fn approve(h: &Harness, rollout: &str, phase: &str, target: &str, digest: &str) {
    h.command(Command::Approve {
        target: Some(target.into()),
        rollout: rollout.into(),
        phase: phase.into(),
        digests: vec![format!("{target}:{digest}")],
        note: String::new(),
    })
    .await
    .expect("the plan is approved");
}

/// Waits until the plan of `target` waits for an approval, then approves it.
async fn planned_and_approved(h: &Harness, id: &str, target: &str) {
    let (_, rows) = h
        .wait(id, "a plan to approve", |_, hs| {
            host(hs, target).state == HostPhase::Planned
        })
        .await;
    h.idle(120).await;
    let row = host(&rows, target);
    assert!(applies_to(h, target).is_empty(), "applied unapproved");
    let digest = row.plan_digest.clone().unwrap();
    let digest = digest.strip_prefix(&format!("{target}:")).unwrap();
    approve(h, id, &row.phase, target, digest).await;
}

fn applies_to(h: &Harness, target: &str) -> Vec<(String, pb::Apply)> {
    h.applies()
        .into_iter()
        .filter(|(_, _, a)| a.target == target)
        .map(|(_, to, a)| (to, a))
        .collect()
}

async fn target(h: &Harness, id: &str) -> Option<crate::store::HostRecord> {
    let id = id.to_owned();
    h.store
        .call(move |db| db.hosts().target(&id))
        .await
        .unwrap()
}

/// Rolls out `r1` with a `dns` stack to its end.
async fn applied(h: &Harness, stack: (&str, &str)) {
    h.revision_with("r1", ONE_PHASE, RUNNERS, &[stack, TF])
        .await;
    let id = h.start("r1").await;
    planned_and_approved(h, &id, "stack:dns").await;
    h.wait_state(&id, RolloutState::Completed).await;
}

/// A plugin that lives in a cluster runs stacks as a host does.
#[tokio::test(start_paused = true)]
async fn a_stack_runs_on_a_plugin_inside_a_cluster() {
    let mut h = Harness::new().await;
    h.enrol_executor("inside", "nomad").await;
    h.script("inside", |s| {
        s.target_digest = Some("stack-plan".into());
    });
    has_opentofu(&h, "inside", "1.10.0").await;
    h.connect("inside", None);
    let inside = "  targets:\n    home: { driver: terraform, served_by: 'plugin.issuer == \"nomad\" && plugin.subject == \"default/buckle\"' }\n  issuers: { nomad: { jwks: 'http://nomad:4646/jwks' } }\n";
    h.revision_with("r1", ONE_PHASE, inside, &[DNS, TF]).await;
    let id = h.start("r1").await;
    planned_and_approved(&h, &id, "stack:dns").await;
    h.wait_state(&id, RolloutState::Completed).await;
    assert_eq!(applies_to(&h, "stack:dns").remove(0).0, "inside");
}

/// The first apply of a stack asks even in a phase that does not, what reads
/// from it waits, and what does not goes ahead.
#[tokio::test(start_paused = true)]
async fn a_stack_applies_before_what_reads_its_outputs() {
    let h = fleet(Some("1.10.0")).await;
    h.revision_with("r1", ONE_PHASE, RUNNERS, &[DNS, TF, WEB])
        .await;
    let id = h.start("r1").await;
    h.wait(&id, "the runner's own row", |_, hs| {
        host(hs, "pi-1").state == HostPhase::Healthy
    })
    .await;
    assert!(
        h.sent(|to, m| to == "web-1" && matches!(m, SMsg::Plan(_)))
            .is_empty(),
        "web reads an output that is not there yet"
    );
    planned_and_approved(&h, &id, "stack:dns").await;
    let (_, rows) = h.wait_state(&id, RolloutState::Completed).await;
    assert_eq!(host(&rows, "web-1").state, HostPhase::Healthy);
    let order: Vec<String> = h
        .applies()
        .into_iter()
        .map(|(_, to, a)| match a.target.is_empty() {
            true => to,
            false => a.target,
        })
        .filter(|t| t != "pi-1")
        .collect();
    assert_eq!(order, ["stack:dns", "web-1"]);
    let (to, apply) = applies_to(&h, "stack:dns").remove(0);
    assert_eq!(to, "pi-1");
    assert_eq!(apply.plan_digest, "stack:dns:stack-plan");
    assert!(
        apply.approval_digest.is_empty() && !apply.force_plan,
        "a stack applies the plan that was approved, no other"
    );
}

/// A stack is planned again only when something it is given changed, itself
/// or through a stack it reads from; one that is not is counted.
#[rstest]
#[case::nothing("", &[])]
#[case::its_files("vars: { ttl: 60 }\n", &["stack:cdn", "stack:dns"])]
#[tokio::test(start_paused = true)]
async fn an_unchanged_stack_has_no_plan(#[case] dns: &str, #[case] planned: &[&str]) {
    let h = fleet(Some("1.10.0")).await;
    let cdn = [
        (
            "terraform/cdn/unit.yaml",
            "vars: { zone: \"{{ units['terraform/dns'].outputs.zone }}\" }\n",
        ),
        ("terraform/cdn/main.tf", "variable \"zone\" {}\n"),
    ];
    let files = |dns| [("terraform/dns/unit.yaml", dns), TF, cdn[0], cdn[1]];
    h.revision_with("r1", ONE_PHASE, RUNNERS, &files(DNS.1))
        .await;
    let id = h.start("r1").await;
    planned_and_approved(&h, &id, "stack:dns").await;
    planned_and_approved(&h, &id, "stack:cdn").await;
    h.wait_state(&id, RolloutState::Completed).await;

    h.revision_with("r2", ONE_PHASE, RUNNERS, &files(dns)).await;
    let id = h.start("r2").await;
    let (record, rows) = h.wait_state(&id, RolloutState::Completed).await;
    let mut stacks: Vec<&str> = rows
        .iter()
        .filter(|r| r.runtime.kind == TargetKind::Stack)
        .map(|r| r.host.as_str())
        .collect();
    stacks.sort_unstable();
    assert_eq!(stacks, planned);
    let detail = view::detail(&record, &rows, &[], &[]);
    let left: u32 = detail.phases.iter().map(|p| p.unchanged).sum();
    let shown = detail.phases.iter().flat_map(|p| &p.hosts);
    let shown = shown.filter(|h| h.kind == TargetKind::Stack).count();
    assert_eq!((shown, left as usize), (planned.len(), 2 - planned.len()));
    for stack in ["stack:dns", "stack:cdn"] {
        let record = target(&h, stack).await.unwrap();
        assert_eq!(record.applied_revision.as_deref(), Some("r2"), "{stack}");
    }
}

/// A rollout frozen by a server that kept only the names still loads.
#[test]
fn settled_stacks_load_without_their_phase() {
    let stored = serde_json::json!(["dns", { "name": "cdn", "phase_index": 1 }]);
    let stacks: Vec<super::super::model::SettledStack> = serde_json::from_value(stored).unwrap();
    let read: Vec<_> = stacks
        .iter()
        .map(|s| (s.name.as_str(), s.phase_index))
        .collect();
    assert_eq!(read, [("dns", None), ("cdn", Some(1))]);
}

/// Even a phase that asks for nothing asks before a stack deletes something.
#[rstest]
#[case::changes(false, "", false)]
#[case::deletes(true, "", true)]
#[case::its_own_policy(false, "approval: required\n", true)]
#[tokio::test(start_paused = true)]
async fn a_stacks_plan_asks_by_the_stricter_policy(
    #[case] destructive: bool,
    #[case] policy: &str,
    #[case] asks: bool,
) {
    let h = fleet(Some("1.10.0")).await;
    let dns = format!("{}{policy}", DNS.1);
    applied(&h, (DNS.0, &dns)).await;
    h.script("pi-1", |s| {
        s.destructive = destructive;
        s.target_digest = Some("second".into());
    });
    let changed = format!("{dns}vars: {{ ttl: 60 }}\n");
    h.revision_with("r2", ONE_PHASE, RUNNERS, &[(DNS.0, &changed), TF])
        .await;
    let id = h.start("r2").await;
    h.wait(&id, "the stack's plan", |_, hs| {
        host(hs, "stack:dns").plan_digest.is_some()
    })
    .await;
    h.idle(1200).await;
    assert_eq!(applies_to(&h, "stack:dns").len(), if asks { 1 } else { 2 });
    if asks {
        approve(&h, &id, "all", "stack:dns", "second").await;
    }
    h.wait_state(&id, RolloutState::Completed).await;
    assert_eq!(applies_to(&h, "stack:dns").len(), 2);
}

/// A stack without a runner says why, and goes once there is one.
#[rstest]
#[case::missing(None, "pi-1 has no OpenTofu")]
#[case::too_old(Some("1.9.0"), "pi-1 has OpenTofu 1.9.0")]
#[tokio::test(start_paused = true)]
async fn a_stack_waits_for_a_host_with_opentofu(#[case] has: Option<&str>, #[case] why: &str) {
    let h = fleet(has).await;
    h.revision_with("r1", ONE_PHASE, RUNNERS, &[DNS, TF]).await;
    let id = h.start("r1").await;
    h.wait(&id, "the reason", |_, hs| {
        let row = host(hs, "stack:dns");
        row.runtime
            .waiting
            .as_ref()
            .is_some_and(|w| w.reason.contains(why))
    })
    .await;
    has_opentofu(&h, "pi-1", "1.10.0").await;
    planned_and_approved(&h, &id, "stack:dns").await;
    h.wait_state(&id, RolloutState::Completed).await;
}

/// Stacks on one runner take turns, up to its `parallel`.
#[rstest]
#[case::one_by_one(1)]
#[case::together(2)]
#[tokio::test(start_paused = true)]
async fn a_runner_runs_as_many_stacks_as_it_says(#[case] parallel: usize) {
    let h = fleet(Some("1.10.0")).await;
    let runners = format!(
        "  targets:\n    home: {{ driver: terraform, served_by: 'plugin.labels.tier == \"canary\"', spec: {{ parallel: {parallel} }} }}\n"
    );
    let files = [
        DNS,
        TF,
        ("terraform/cdn/unit.yaml", ""),
        ("terraform/cdn/main.tf", ""),
    ];
    let phases = "  health: { bake: 1m }\n  phases:\n    - { name: all, select: 'target.driver == \"terraform\"', parallel: 5 }\n";
    h.script("pi-1", |s| s.silent_apply = true);
    h.revision_with("r1", phases, &runners, &files).await;
    let id = h.start("r1").await;
    for stack in ["stack:dns", "stack:cdn"] {
        h.wait(&id, "a plan", |_, hs| host(hs, stack).plan_digest.is_some())
            .await;
        approve(&h, &id, "all", stack, "stack-plan").await;
    }
    h.idle(300).await;
    assert_eq!(h.applies().len(), parallel);
}

/// A host applies nothing of its own while it runs a stack.
#[tokio::test(start_paused = true)]
async fn a_host_waits_for_the_stack_it_runs() {
    let h = fleet(Some("1.10.0")).await;
    applied(&h, DNS).await;
    h.script("pi-1", |s| {
        s.silent_target_apply = true;
        s.unchanged = false;
    });
    // The stack comes first, and the host's row a phase later.
    let phases = "  health: { bake: 1m }\n  phases:\n    - { name: stacks, select: 'target.driver == \"terraform\"' }\n";
    let changed = "vars: { ttl: 60 }\n";
    h.revision_with("r2", phases, RUNNERS, &[(DNS.0, changed), TF])
        .await;
    let id = h.start("r2").await;
    h.wait(&id, "the stack applying", |_, hs| {
        host(hs, "stack:dns").state == HostPhase::Applying
    })
    .await;
    let own = h.applies().iter().filter(|a| a.2.target.is_empty()).count();
    h.start_action(&["pi-1"], false).await.unwrap_err();
    h.idle(600).await;
    assert_eq!(
        h.applies().iter().filter(|a| a.2.target.is_empty()).count(),
        own
    );
}

/// An apply whose runner vanished may still be running there: the stack
/// fails, and no other host is handed it.
#[tokio::test(start_paused = true)]
async fn an_apply_never_moves_to_another_host() {
    let mut h = fleet(Some("1.10.0")).await;
    h.revision_with("r1", ONE_PHASE, RUNNERS, &[DNS, TF]).await;
    h.script("pi-1", |s| s.silent_target_apply = true);
    let id = h.start("r1").await;
    planned_and_approved(&h, &id, "stack:dns").await;
    h.wait(&id, "the stack applying", |_, hs| {
        host(hs, "stack:dns").state == HostPhase::Applying
    })
    .await;
    runner(&mut h, "pi-2", Some("1.10.0")).await;
    h.idle(60).await;
    h.disconnect("pi-1");
    let (_, rows) = h
        .wait(&id, "the stack failing", |_, hs| {
            host(hs, "stack:dns").state == HostPhase::Failed
        })
        .await;
    let error = host(&rows, "stack:dns").runtime.error.clone().unwrap();
    assert!(
        error.contains("pi-1") && error.contains("locked"),
        "{error}"
    );
    assert_eq!(applies_to(&h, "stack:dns").len(), 1);
    assert!(
        !h.sent(|to, m| to == "pi-2" && matches!(m, SMsg::Plan(p) if !p.target.is_empty()))
            .iter()
            .any(|_| true),
        "nothing is planned elsewhere until an operator retries"
    );
}

/// The stack is locked before its runner hears of the apply. Where somebody
/// else has the lock, the row says who, and the runner is not told.
#[tokio::test(start_paused = true)]
async fn a_stack_somebody_else_holds_is_not_applied() {
    let h = fleet(Some("1.10.0")).await;
    h.revision_with("r1", ONE_PHASE, RUNNERS, &[DNS, TF]).await;
    let import = crate::stacks::Holder {
        host: "pi-9".into(),
        run: "import".into(),
    };
    let now = h.clock.now();
    let held = h.states.lock("dns", &import, "import", "r1", now).await;
    held.unwrap();
    let id = h.start("r1").await;
    planned_and_approved(&h, &id, "stack:dns").await;
    let (_, rows) = h
        .wait(&id, "the stack failing", |_, hs| {
            host(hs, "stack:dns").state == HostPhase::Failed
        })
        .await;
    let error = host(&rows, "stack:dns").runtime.error.clone().unwrap();
    assert!(error.contains("import on pi-9"), "{error}");
    assert!(applies_to(&h, "stack:dns").is_empty());

    let over = h.states.finish("dns", &import, h.clock.now()).await;
    assert!(over.unwrap());
    h.command(Command::Retry {
        rollout: id.clone(),
        host: "stack:dns".into(),
        workload: String::new(),
        note: String::new(),
    })
    .await
    .unwrap();
    h.wait_state(&id, RolloutState::Completed).await;
}

/// A runner that comes back says which runs it knows. An apply that it never
/// got is sent again, as the run that holds the lock; one that it knows is
/// waited for. One that it had begun and knows nothing of is never run twice:
/// it fails, and the unit stays locked until somebody has looked.
#[rstest]
#[case::lost(false, false)]
#[case::known(true, false)]
#[case::begun_and_lost(false, true)]
#[tokio::test(start_paused = true)]
async fn an_apply_that_its_runner_never_got_is_sent_again(
    #[case] known: bool,
    #[case] begun: bool,
) {
    let mut h = fleet(Some("1.10.0")).await;
    h.revision_with("r1", ONE_PHASE, RUNNERS, &[DNS, TF]).await;
    h.script("pi-1", |s| s.silent_target_apply = true);
    let id = h.start("r1").await;
    planned_and_approved(&h, &id, "stack:dns").await;
    h.wait(&id, "the stack applying", |_, hs| {
        host(hs, "stack:dns").state == HostPhase::Applying
    })
    .await;
    h.disconnect("pi-1");
    h.script("pi-1", |s| s.silent_target_apply = false);
    let apply = applies_to(&h, "stack:dns")[0].1.clone();
    let first = apply.run_id.clone();
    if begun {
        let at = h.clock.now();
        let run = crate::store::RunRecord {
            id: String::new(),
            host: "stack:dns".into(),
            rollout: Some(id.clone()),
            revision: "r1".into(),
            plan_digest: apply.plan_digest,
            started_at: at,
            finished_at: at,
            outcome: crate::store::RUNNING.into(),
            changes: 0,
            removals: 0,
            error: None,
            trace_id: None,
            outcome_json: None,
            action: None,
            local: None,
        };
        let began = h.store.call(move |db| db.runs().add(&run).map(|_| ()));
        began.await.unwrap();
    }
    h.attach("pi-1");
    h.handle.connected(Connected {
        host: "pi-1".into(),
        applied_revision: None,
        known_revision: None,
        last_plan_digest: None,
        unreported_apply_revisions: Vec::new(),
        unreported_runs: Some(known.then(|| first.clone()).into_iter().collect()),
        new_session: true,
        boot_id: None,
        dns_name: None,
    });
    if known {
        h.idle(60).await;
        assert_eq!(applies_to(&h, "stack:dns").len(), 1);
        return;
    }
    if begun {
        h.wait(&id, "the stack failing", |_, hs| {
            host(hs, "stack:dns").state == HostPhase::Failed
        })
        .await;
        h.idle(60).await;
        assert_eq!(applies_to(&h, "stack:dns").len(), 1);
        assert!(h.states.locked("dns").await.unwrap().is_some());
        return;
    }
    h.wait_state(&id, RolloutState::Completed).await;
    let applies = applies_to(&h, "stack:dns");
    let runs: Vec<_> = applies.iter().map(|(_, a)| a.run_id.as_str()).collect();
    assert_eq!(runs, [first.as_str(); 2]);
}

/// An apply plans again first; one that cannot has applied nothing.
#[tokio::test(start_paused = true)]
async fn an_apply_that_cannot_plan_fails_the_stack_and_a_retry_plans_it_again() {
    let h = fleet(Some("1.10.0")).await;
    h.revision_with("r1", ONE_PHASE, RUNNERS, &[DNS, TF, WEB])
        .await;
    h.script("pi-1", |s| {
        s.apply_plan_error = Some(("stack:dns", "the provider is down".into()))
    });
    let id = h.start("r1").await;
    planned_and_approved(&h, &id, "stack:dns").await;
    let (_, rows) = h
        .wait(&id, "the stack failing", |_, hs| {
            host(hs, "stack:dns").state == HostPhase::Failed
        })
        .await;
    let error = host(&rows, "stack:dns").runtime.error.clone().unwrap();
    assert!(error.contains("the provider is down"), "{error}");
    h.idle(600).await;
    let (_, rows) = h.snapshot(&id).await;
    assert!(
        !host(&rows, "web-1").runtime.applied,
        "it reads from the stack that failed"
    );
    h.script("pi-1", |s| s.apply_plan_error = None);
    h.command(Command::Retry {
        rollout: id.clone(),
        host: "stack:dns".into(),
        workload: String::new(),
        note: String::new(),
    })
    .await
    .unwrap();
    h.wait_state(&id, RolloutState::Completed).await;
}

/// A stack that leaves the repository is let go of, or destroyed last once
/// someone approves.
#[rstest]
#[case::kept("", false)]
#[case::destroyed("removal: purge\n", true)]
#[tokio::test(start_paused = true)]
async fn a_removed_stack_is_let_go_of(#[case] removal: &str, #[case] destroys: bool) {
    let h = fleet(Some("1.10.0")).await;
    let dns = format!("{}{removal}", DNS.1);
    applied(&h, (DNS.0, &dns)).await;
    let state = crate::stacks::Sealed::by_driver(b"x".to_vec());
    h.states.write("dns", 0, state).await.unwrap();

    // Its row follows whichever revision was synced last; what it last
    // applied is what counts.
    let other = if destroys { "" } else { "removal: purge\n" };
    let stale = format!("{}{other}", DNS.1);
    h.revision_with("r0", PHASES, RUNNERS, &[(DNS.0, &stale), TF])
        .await;
    let r0 = h.revisions.load("r0").await.unwrap();
    let now = h.clock.now();
    h.store
        .call(move |db| crate::targets::sync_declared(db, &r0, now))
        .await
        .unwrap();

    h.script("web-1", |s| s.unchanged = false);
    h.script("pi-1", |s| s.target_digest = Some("destroy".into()));
    h.revision_with("r2", PHASES, RUNNERS, &[]).await;
    let id = h.start("r2").await;
    if destroys {
        h.wait(&id, "web-1", |_, hs| {
            host(hs, "web-1").state == HostPhase::Healthy
        })
        .await;
        h.wait(&id, "the plan to destroy it", |_, hs| {
            host(hs, "stack:dns").plan_digest.is_some()
        })
        .await;
        h.idle(600).await;
        assert_eq!(applies_to(&h, "stack:dns").len(), 1, "destroyed unapproved");
        let told = h.sent(|_, m| matches!(m, SMsg::Assign(a) if a.target == "stack:dns"));
        let Some((_, _, SMsg::Assign(last))) = told.last() else {
            panic!("the stack was never assigned");
        };
        assert!(last.destroy && last.revision == "r1");
        approve(&h, &id, "hosts", "stack:dns", "destroy").await;
    }
    let (_, rows) = h.wait_state(&id, RolloutState::Completed).await;
    h.idle(60).await;
    assert_eq!(rows.iter().any(|r| r.host == "stack:dns"), destroys);
    assert_eq!(applies_to(&h, "stack:dns").len(), 1 + usize::from(destroys));
    assert!(target(&h, "stack:dns").await.is_none());
    assert!(h.secrets.outputs.stack("dns").is_none());
    assert!(h.states.read("dns").await.unwrap().is_none());
}

/// A stack still locked by a run is not forgotten under it.
#[tokio::test(start_paused = true)]
async fn a_removed_stack_stays_until_its_lock_is_free() {
    let h = fleet(Some("1.10.0")).await;
    applied(&h, DNS).await;
    let run = crate::stacks::Holder {
        host: "pi-1".into(),
        run: "import".into(),
    };
    h.states
        .lock("dns", &run, "import", "r1", h.clock.now())
        .await
        .unwrap();
    for (revision, stays) in [("r2", true), ("r3", false)] {
        h.revision_with(revision, PHASES, RUNNERS, &[]).await;
        let id = h.start(revision).await;
        h.wait_state(&id, RolloutState::Completed).await;
        h.idle(60).await;
        assert_eq!(target(&h, "stack:dns").await.is_some(), stays);
        let over = h.states.finish("dns", &run, h.clock.now()).await;
        over.unwrap();
    }
}

/// Undoing a stack may delete what it made: a rollback leaves it alone.
#[tokio::test(start_paused = true)]
async fn a_rollback_leaves_stacks_as_they_are() {
    let mut h = fleet(Some("1.10.0")).await;
    applied(&h, DNS).await;
    h.stable("r1").await;
    h.connect("pi-1", Some("r1"));
    h.connect("web-1", Some("r1"));
    let changed = "vars: { ttl: 60 }\n";
    let web = (
        "host/web/unit.yaml",
        "needs: ['terraform/dns']\nwhen: 'target.labels.tier == \"web\"'\nspec:\n  tasks:\n    - command.run: { run: [\"x\"] }\n",
    );
    let phases = ONE_PHASE.replace(
        "health: { bake: 1m }",
        "health: { bake: 1m }\n  on_failure: rollback",
    );
    h.revision_with("r2", &phases, RUNNERS, &[(DNS.0, changed), TF, web])
        .await;
    h.script("web-1", |s| s.bake_fail = true);
    let id = h.start("r2").await;
    let (_, rows) = h.wait_state(&id, RolloutState::RolledBack).await;
    assert_eq!(host(&rows, "stack:dns").state, HostPhase::Healthy);
    assert!(
        h.sent(|_, m| matches!(m, SMsg::Rollback(r) if r.target == "stack:dns"))
            .is_empty()
    );
}

/// An abort stops what a runner is applying.
#[tokio::test(start_paused = true)]
async fn an_abort_interrupts_the_apply_of_a_stack() {
    let h = fleet(Some("1.10.0")).await;
    h.revision_with("r1", ONE_PHASE, RUNNERS, &[DNS, TF]).await;
    h.script("pi-1", |s| s.silent_target_apply = true);
    let id = h.start("r1").await;
    planned_and_approved(&h, &id, "stack:dns").await;
    h.wait(&id, "the stack applying", |_, hs| {
        host(hs, "stack:dns").state == HostPhase::Applying
    })
    .await;
    h.command(Command::Abort {
        rollout: id.clone(),
        note: "wrong zone".into(),
    })
    .await
    .unwrap();
    h.wait_state(&id, RolloutState::Aborted).await;
    h.idle(10).await;
    let told =
        h.sent(|to, m| to == "pi-1" && matches!(m, SMsg::Interrupt(i) if i.target == "stack:dns"));
    assert_eq!(told.len(), 1);
}

/// A runner looks for drift an interval after the stack last applied or was
/// looked at, not an interval after it was leased.
#[tokio::test(start_paused = true)]
async fn a_new_lease_says_when_drift_is_next_due() {
    let mut h = fleet(Some("1.10.0")).await;
    applied(&h, DNS).await;
    h.idle(3600).await;
    h.disconnect("pi-1");
    h.connect("pi-1", Some("r1"));
    h.idle(60).await;
    let leases = h.sent(|_, m| matches!(m, SMsg::Lease(l) if l.target == "stack:dns"));
    let Some((_, _, SMsg::Lease(lease))) = leases.last() else {
        panic!("the stack was never leased");
    };
    assert_eq!(lease.applied_revision, "r1");
    let due = lease.drift_in.as_ref().expect("it applied").seconds;
    assert!((22 * 3600..=23 * 3600).contains(&due), "{due}");
}

/// A repair of a stack plans that stack, and not what reads its outputs. It
/// starts unasked where the stack says so.
#[rstest]
#[case::asked("", false)]
#[case::unasked("drift: { approval: auto }\n", true)]
#[tokio::test(start_paused = true)]
async fn a_drifted_stack_is_repaired_by_itself(#[case] dns: &str, #[case] unasked: bool) {
    let h = fleet(Some("1.10.0")).await;
    let cdn = [
        (
            "terraform/cdn/unit.yaml",
            "vars: { zone: \"{{ units['terraform/dns'].outputs.zone }}\" }\n",
        ),
        ("terraform/cdn/main.tf", "variable \"zone\" {}\n"),
    ];
    let files = [("terraform/dns/unit.yaml", dns), TF, cdn[0], cdn[1]];
    h.revision_with("r1", ONE_PHASE, RUNNERS, &files).await;
    let id = h.start("r1").await;
    planned_and_approved(&h, &id, "stack:dns").await;
    planned_and_approved(&h, &id, "stack:cdn").await;
    h.wait_state(&id, RolloutState::Completed).await;
    h.log.lock().unwrap().clear();
    h.script("pi-1", |s| s.target_changes = Some(vec!["dns".into()]));

    let found = [("dns".to_owned(), false)].into();
    h.handle.drifted("stack:dns", None, found);
    h.idle(600).await;
    if !unasked {
        assert!(applies_to(&h, "stack:dns").is_empty());
        let scope = buckle_api::RepairScope {
            target: Some("stack:dns".into()),
            units: Vec::new(),
        };
        let note = String::new();
        let id = h.command(Command::Repair { scope, note }).await.unwrap();
        planned_and_approved(&h, &id, "stack:dns").await;
        h.wait_state(&id, RolloutState::Completed).await;
    }
    let applied: Vec<String> = h.applies().into_iter().map(|(.., a)| a.target).collect();
    assert_eq!(applied, ["stack:dns"]);
}
