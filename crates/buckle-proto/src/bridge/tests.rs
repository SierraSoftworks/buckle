use super::{Names, convert};
use crate::v1::agent_message::Msg as Said;
use crate::v1::server_message::Msg as Told;
use crate::v1::*;
use prost_types::{Duration, Timestamp};

fn s(text: &str) -> String {
    text.into()
}

fn at() -> Option<Timestamp> {
    Some(Timestamp {
        seconds: 1_800_000_000,
        nanos: 7,
    })
}

fn took() -> Option<Duration> {
    Some(Duration {
        seconds: 3,
        nanos: 0,
    })
}

fn cluster() -> ClusterTarget {
    ClusterTarget {
        kind: s("nomad"),
        name: s("home"),
        api: s("https://nomad"),
        identity: s("nomad"),
        labels: [(s("zone"), s("home"))].into(),
        fingerprint_key: vec![1, 2],
        namespaces: vec![s("edge")],
        excluded_namespaces: vec![s("lab")],
        paused_workloads: vec![s("paste")],
    }
}

fn runner() -> ClusterTarget {
    ClusterTarget {
        kind: s("terraform"),
        name: s("runners"),
        ..Default::default()
    }
}

fn secrets() -> Option<SecretBundle> {
    Some(SecretBundle {
        secrets: vec![SecretValue {
            name: s("db"),
            value: b"hunter2".to_vec(),
            fingerprint: s("0a1b"),
        }],
    })
}

fn reading(module: &str) -> HealthResult {
    HealthResult {
        module: s(module),
        check: s("http"),
        kind: s("http"),
        required: true,
        reason: s("503"),
        at: at(),
        duration_ms: 12,
        ..Default::default()
    }
}

/// (target, workload) as v1 names a host's own work, a cluster's and a
/// stack's.
const HOST: (&str, &str) = ("", "");
const CLUSTER: (&str, &str) = ("home", "web");
const WHOLE_CLUSTER: (&str, &str) = ("home", "");
const STACK: (&str, &str) = ("stack:dns", "");

/// The names of one session, after work for a cluster and a stack.
fn names() -> Names {
    let names = Names::new("pi-1");
    names.learn_cluster("home", Some(&cluster()));
    names.learn_cluster("stack:dns", Some(&runner()));
    names
}

fn said((target, workload): (&str, &str)) -> Vec<Said> {
    let (target, workload) = (s(target), s(workload));
    let module = match target.is_empty() {
        true => "nginx",
        false => match workload.is_empty() {
            true => "dns",
            false => "web",
        },
    };
    vec![
        Said::Plan(PlanResult {
            revision: s("r1"),
            digest: s("d1"),
            plan_json: b"{}".to_vec(),
            changes: 2,
            removals: 1,
            destructive: true,
            deferred_modules: vec![s(module)],
            error: s("no"),
            module_errors: vec![format!("{module}: it: broke")],
            approval_digest: s("a1"),
            target: target.clone(),
            workload: workload.clone(),
            run_id: s("run-1"),
        }),
        Said::Drift(Drift {
            revision: s("r1"),
            plan_digest: s("d1"),
            changes: 1,
            plan_json: b"{}".to_vec(),
            target: target.clone(),
            workload: workload.clone(),
            repaired_units: vec![s(module)],
            ..Default::default()
        }),
        Said::Result(ApplyResult {
            revision: s("r1"),
            plan_digest: s("d1"),
            duration: took(),
            changes: 2,
            applied_revision: s("r0"),
            failed_module: s(module),
            rolled_back_modules: vec![s(module)],
            stale_modules: vec![s(module)],
            failed_checks: vec![format!("{module}/http")],
            error: s("no"),
            outcome_json: b"{}".to_vec(),
            report_id: 9,
            needs_attention: true,
            error_detail: Some(ErrorDetail {
                message: s("no"),
                ..Default::default()
            }),
            run_id: s("run-1"),
            target: target.clone(),
            workload: workload.clone(),
            ..Default::default()
        }),
        Said::Health(HealthReport {
            scope: HealthScope::Bake as i32,
            request_id: s("h1"),
            revision: s("r1"),
            results: vec![reading(module)],
            target: target.clone(),
            workload: workload.clone(),
            local: None,
        }),
        Said::Action(ActionResult {
            action_id: s("x1"),
            module: s(module),
            action: s("restart"),
            revision: s("r1"),
            succeeded: true,
            duration: took(),
            summary: s("restarted"),
            report_id: 4,
            changes: 1,
            target: target.clone(),
            workload: workload.clone(),
            ..Default::default()
        }),
        Said::Facts(Facts {
            json: b"{\"os\":1}".to_vec(),
            collected_at: at(),
            target: target.clone(),
        }),
    ]
}

fn event((target, workload): (&str, &str), module: &str) -> Said {
    Said::Apply(ApplyEvent {
        revision: s("r1"),
        plan_digest: s("d1"),
        at: at(),
        event_json: b"{}".to_vec(),
        module: s(module),
        step_id: s("install"),
        step_state: s("done"),
        target: s(target),
        workload: s(workload),
        action_id: s("x1"),
        ..Default::default()
    })
}

fn only_hosts_say() -> Vec<Said> {
    vec![
        Said::Hello(Hello {
            host_id: s("pi-1"),
            agent_version: s("3.0.0"),
            token: s("t"),
            labels: [(s("role"), s("web"))].into(),
            applied_revision: s("r1"),
            unreported_apply_revisions: vec![s("r1")],
            unreported_local_runs: vec![s("l1")],
            platform: s("linux"),
            boot_id: s("b1"),
            workload_token: s("jwt"),
            workload_jwks: s("{}"),
            drivers: vec![crate::v3::Driver {
                name: s("host"),
                version: s("3.0.0"),
                traits: Some(Default::default()),
                ..Default::default()
            }],
            ..Default::default()
        }),
        Said::Heartbeat(Heartbeat {
            at: at(),
            applied_revision: s("r1"),
            busy: true,
        }),
        Said::Rollback(LocalRollback {
            from_revision: s("r2"),
            to_revision: s("r1"),
            reason: s("unhealthy"),
            at: at(),
            modules: vec![s("nginx"), s("web")],
            evidence: vec![reading("nginx")],
            succeeded: true,
            report_id: 3,
            ..Default::default()
        }),
        Said::Upgrade(UpgradeResult {
            version: s("3.1.0"),
            outcome: UpgradeOutcome::UpToDate as i32,
            error: String::new(),
        }),
        Said::Upgrade(UpgradeResult {
            version: s("3.1.0"),
            outcome: UpgradeOutcome::Failed as i32,
            error: s("no such release"),
        }),
        Said::RebootFailed(RebootFailed {
            boot_id: s("b1"),
            error: s("still here"),
        }),
        Said::NodeOperation(NodeOperationDone {
            op_id: s("op-1"),
            result: Some(NodeOperationResult {
                registered: true,
                changed: true,
                summary: s("drained"),
                token: s("join"),
                ..Default::default()
            }),
            error: String::new(),
        }),
        Said::NodeOperation(NodeOperationDone {
            op_id: s("op-2"),
            result: None,
            error: s("two nodes fit"),
        }),
        Said::TargetStatus(TargetStatus {
            target: s("home"),
            reachable: false,
            error: s("refused"),
            at: at(),
            waiting: false,
            machines: None,
            needs_someone: false,
        }),
        Said::TargetStatus(TargetStatus {
            target: s("home"),
            reachable: true,
            error: s("no node"),
            at: at(),
            waiting: true,
            machines: Some(crate::v3::TargetMachines {
                machines: vec![crate::v3::TargetMachine {
                    name: s("pi-1"),
                    available: false,
                }],
            }),
            needs_someone: true,
        }),
        event(HOST, "nginx"),
        event(HOST, ""),
        event(CLUSTER, "web"),
        // A stack's events name it by their target alone.
        event(STACK, "dns"),
    ]
}

/// What an agent says reaches the server as it was said, although the two
/// ends name things differently in between.
#[test]
fn what_a_plugin_says_arrives_as_it_was_said() {
    let all = [HOST, CLUSTER, STACK].map(said).into_iter().flatten();
    for message in all.chain(only_hosts_say()) {
        let sent = AgentMessage {
            msg: Some(message.clone()),
        };
        let between = convert::to_server(&names(), sent.clone()).expect("it is carried");
        let got = convert::from_plugin(&names(), between.clone());
        assert_eq!(got, [sent], "{between:?}");
    }
}

/// A target whose plugin says anything but that it is fine takes no work, and
/// a state of one unit is no word on its target.
#[rstest::rstest]
#[case::fine(crate::v3::State::Ok, &[], Some((true, false)))]
#[case::busy(crate::v3::State::Working, &[], Some((true, false)))]
#[case::not_yet(crate::v3::State::Waiting, &[], Some((true, true)))]
#[case::needs_someone(crate::v3::State::NeedsYou, &[], Some((true, true)))]
#[case::broken(crate::v3::State::Failed, &[], Some((true, true)))]
#[case::no_answer(crate::v3::State::Unknown, &[], Some((false, false)))]
#[case::one_unit(crate::v3::State::Failed, &["web"], None)]
fn a_targets_state_says_whether_it_takes_work(
    #[case] state: crate::v3::State,
    #[case] units: &[&str],
    #[case] expected: Option<(bool, bool)>,
) {
    let said = crate::v3::FromPlugin {
        message: Some(crate::v3::from_plugin::Message::Status(crate::v3::Status {
            scope: Some(crate::v3::Scope {
                driver: s("nomad"),
                target: s("home"),
                units: units.iter().map(|u| s(u)).collect(),
            }),
            state: state as i32,
            ..Default::default()
        })),
    };
    let got = convert::from_plugin(&names(), said);
    let got = got.into_iter().find_map(|m| match m.msg {
        Some(Said::TargetStatus(t)) => Some((t.reachable, t.waiting)),
        _ => None,
    });
    assert_eq!(got, expected);
}

fn told((target, workload): (&str, &str), of: Option<ClusterTarget>) -> Vec<(bool, Told)> {
    let (target, workload) = (s(target), s(workload));
    let units = match target.is_empty() {
        true => vec![s("nginx"), s("web")],
        false => Vec::new(),
    };
    let module = match (target.is_empty(), workload.is_empty()) {
        (true, _) => "nginx",
        (false, true) => "dns",
        (false, false) => "web",
    };
    vec![
        (
            true,
            Told::Plan(RequestPlan {
                revision: s("r1"),
                units: units.clone(),
                target: target.clone(),
                workload: workload.clone(),
            }),
        ),
        (
            true,
            Told::Apply(Apply {
                revision: s("r1"),
                plan_digest: s("d1"),
                waived_checks: vec![s("nginx/http")],
                rollout_id: s("o1"),
                phase: s("canary"),
                force: true,
                traceparent: s("00-a"),
                units: units.clone(),
                force_plan: true,
                approval_digest: s("a1"),
                target: target.clone(),
                workload: workload.clone(),
                carried_units: vec![s("old")],
                run_id: s("run-1"),
                ..Default::default()
            }),
        ),
        (
            true,
            Told::Rollback(Rollback {
                revision: s("r1"),
                reason: s("unhealthy"),
                rollout_id: s("o1"),
                units: units.clone(),
                target: target.clone(),
                workload: workload.clone(),
                ..Default::default()
            }),
        ),
        (
            true,
            Told::Health(RunHealth {
                request_id: s("h1"),
                scope: HealthScope::Baseline as i32,
                modules: units.clone(),
                until: at(),
                target: target.clone(),
                revision: s("r1"),
                workload: workload.clone(),
                ..Default::default()
            }),
        ),
        (
            true,
            Told::Action(RunAction {
                action_id: s("x1"),
                module: s(module),
                action: s("restart"),
                revision: s("r1"),
                target: target.clone(),
                workload: workload.clone(),
                instances: s("all"),
                ..Default::default()
            }),
        ),
        (
            false,
            Told::CheckDrift(CheckDrift {
                target: target.clone(),
                workload,
            }),
        ),
        (
            of.is_some(),
            match of {
                None => Told::Upgrade(Upgrade {
                    version: s("3.1.0"),
                    when_idle: true,
                }),
                Some(_) => Told::Lease(Lease {
                    target,
                    cluster: of,
                    applied_revision: s("r1"),
                    watch: Some(Watch {
                        health: took(),
                        drift: took(),
                    }),
                    drift_in: took(),
                    units: Vec::new(),
                }),
            },
        ),
    ]
}

/// What the server asks for arrives as it was asked, behind what the work
/// needs: both travel in one message.
#[test]
fn what_a_plugin_is_told_arrives_with_what_it_needs() {
    for (place, of) in [
        (HOST, None),
        (CLUSTER, Some(cluster())),
        (STACK, Some(runner())),
    ] {
        for (works, message) in told(place, of.clone()) {
            // A lease is of the whole target.
            let workload = match message {
                Told::Lease(_) => String::new(),
                _ => s(place.1),
            };
            let assign = Told::Assign(Assign {
                revision: s("r1"),
                stable: true,
                secrets: secrets(),
                tree_digest: s("sha256:1"),
                target: s(place.0),
                cluster: of.clone(),
                workload,
                destroy: false,
            });
            let (server, plugin) = (names(), names());
            let mut assigned = convert::Assigned::default();
            if works {
                let alone = ServerMessage {
                    msg: Some(assign.clone()),
                };
                assert_eq!(assigned.carry(&server, alone), None);
            }
            let asked = ServerMessage {
                msg: Some(message.clone()),
            };
            let between = assigned.carry(&server, asked).expect("it is carried");
            let got: Vec<Told> = convert::from_server(&plugin, between)
                .into_iter()
                .filter_map(|m| m.msg)
                .collect();
            match works {
                true => assert_eq!(got, [assign, message]),
                false => assert_eq!(got, [message]),
            }
        }
    }
}

/// A report repeated after a restart comes before any work, so that the
/// agent does not yet know which driver its target belongs to.
#[test]
fn a_report_repeated_before_any_work_still_names_its_target() {
    for place in [CLUSTER, WHOLE_CLUSTER, STACK] {
        let message = Said::Result(ApplyResult {
            revision: s("r1"),
            target: s(place.0),
            workload: s(place.1),
            report_id: 9,
            ..Default::default()
        });
        let sent = AgentMessage { msg: Some(message) };
        let between = convert::to_server(&Names::new("pi-1"), sent.clone()).unwrap();
        assert_eq!(convert::from_plugin(&names(), between), [sent]);
    }
}

#[test]
fn secrets_and_tokens_are_not_printed() {
    let mut assigned = convert::Assigned::default();
    let names = names();
    assigned.carry(
        &names,
        ServerMessage {
            msg: Some(Told::Assign(Assign {
                revision: s("r1"),
                secrets: secrets(),
                ..Default::default()
            })),
        },
    );
    let plan = assigned.carry(
        &names,
        ServerMessage {
            msg: Some(Told::Plan(RequestPlan {
                revision: s("r1"),
                ..Default::default()
            })),
        },
    );
    let register = convert::to_server(
        &names,
        AgentMessage {
            msg: Some(Said::Hello(Hello {
                host_id: s("pi-1"),
                token: s("hunter2"),
                workload_token: s("hunter3"),
                ..Default::default()
            })),
        },
    );
    let printed = format!("{plan:?} {register:?}");
    assert!(
        printed.contains("db") && printed.contains("pi-1"),
        "{printed}"
    );
    let value = format!("{:?}", b"hunter2".to_vec());
    for secret in ["hunter2", "hunter3", value.as_str()] {
        assert!(!printed.contains(secret), "{printed}");
    }
}
