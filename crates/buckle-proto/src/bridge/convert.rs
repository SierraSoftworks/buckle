//! One message at a time, in all four directions.

use super::{Names, Place, path, paths, unit, units};
use crate::{v1, v3};
use prost::Message;
use std::collections::{BTreeMap, HashMap};

const UPGRADE: &str = "upgrade";
const REBOOT: &str = "reboot";
const INSTANCES: &str = "instances";
const UP_TO_DATE: &str = "up to date";

fn filled(s: &str) -> Option<&str> {
    (!s.is_empty()).then_some(s)
}

pub fn secrets(bundle: v1::SecretBundle) -> v3::Secrets {
    v3::Secrets {
        secrets: bundle
            .secrets
            .into_iter()
            .map(|s| v3::Secret {
                name: s.name,
                value: s.value,
                fingerprint: s.fingerprint,
            })
            .collect(),
    }
}

pub fn secret_bundle(secrets: v3::Secrets) -> v1::SecretBundle {
    v1::SecretBundle {
        secrets: secrets
            .secrets
            .into_iter()
            .map(|s| v1::SecretValue {
                name: s.name,
                value: s.value,
                fingerprint: s.fingerprint,
            })
            .collect(),
    }
}

/// The fields of a cluster's `spec`, as far as an executor needs them.
fn spec(c: &v1::ClusterTarget) -> String {
    let mut spec = serde_json::Map::new();
    for (key, value) in [("api", &c.api), ("identity", &c.identity)] {
        if !value.is_empty() {
            spec.insert(key.into(), value.as_str().into());
        }
    }
    for (key, value) in [
        ("namespaces", &c.namespaces),
        ("excluded_namespaces", &c.excluded_namespaces),
    ] {
        if !value.is_empty() {
            spec.insert(key.into(), value.clone().into());
        }
    }
    serde_json::Value::Object(spec).to_string()
}

fn target(c: v1::ClusterTarget) -> v3::Target {
    v3::Target {
        // The fields are those of the built-in drivers.
        spec: match c.kind.as_str() {
            super::HOST | super::TERRAFORM | "nomad" | "kubernetes" => spec(&c),
            _ => String::new(),
        },
        paused: paths(&c.kind, &c.paused_workloads),
        labels: c.labels,
        fingerprint_key: c.fingerprint_key,
    }
}

fn cluster(t: v3::Target, place: &Place) -> v1::ClusterTarget {
    let spec: serde_json::Value = serde_json::from_str(&t.spec).unwrap_or_default();
    let text = |key: &str| spec[key].as_str().unwrap_or_default().to_owned();
    let list = |key: &str| {
        let values = spec[key].as_array().into_iter().flatten();
        values
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect()
    };
    v1::ClusterTarget {
        api: text("api"),
        identity: text("identity"),
        namespaces: list("namespaces"),
        excluded_namespaces: list("excluded_namespaces"),
        paused_workloads: units(&place.driver, &t.paused),
        kind: place.driver.clone(),
        name: place.name.clone(),
        labels: t.labels,
        fingerprint_key: t.fingerprint_key,
    }
}

fn reboot(r: v1::Reboot) -> v3::Reboot {
    v3::Reboot {
        delay: r.delay,
        timeout: r.timeout,
        boot_id: r.boot_id,
        requested_by: r.requested_by,
    }
}

fn reboot_v1(r: v3::Reboot) -> v1::Reboot {
    v1::Reboot {
        delay: r.delay,
        timeout: r.timeout,
        boot_id: r.boot_id,
        requested_by: r.requested_by,
    }
}

fn origin(o: v1::LocalOrigin) -> v3::Origin {
    v3::Origin {
        run: o.run_id,
        uid: o.uid,
        user: o.user,
        pid: o.pid,
    }
}

fn origin_v1(o: v3::Origin) -> v1::LocalOrigin {
    v1::LocalOrigin {
        run_id: o.run,
        uid: o.uid,
        user: o.user,
        pid: o.pid,
    }
}

fn error(e: v1::ErrorDetail) -> v3::Error {
    v3::Error {
        kind: e.kind,
        message: e.message,
        causes: e.causes,
        advice: e.advice,
    }
}

fn error_v1(e: v3::Error) -> v1::ErrorDetail {
    v1::ErrorDetail {
        kind: e.kind,
        message: e.message,
        causes: e.causes,
        advice: e.advice,
    }
}

fn readings(driver: &str, results: Vec<v1::HealthResult>) -> Vec<v3::Reading> {
    results
        .into_iter()
        .map(|r| v3::Reading {
            unit: path(driver, &r.module),
            check: r.check,
            kind: r.kind,
            required: r.required,
            passed: r.passed,
            unknown: r.unknown,
            paused: r.paused,
            reason: r.reason,
            at: r.at,
            duration_ms: r.duration_ms,
        })
        .collect()
}

fn results(driver: &str, readings: Vec<v3::Reading>) -> Vec<v1::HealthResult> {
    readings
        .into_iter()
        .map(|r| v1::HealthResult {
            module: unit(driver, &r.unit),
            check: r.check,
            kind: r.kind,
            required: r.required,
            passed: r.passed,
            unknown: r.unknown,
            paused: r.paused,
            reason: r.reason,
            at: r.at,
            duration_ms: r.duration_ms,
        })
        .collect()
}

fn occasion(scope: i32) -> v3::Occasion {
    match v1::HealthScope::try_from(scope).unwrap_or_default() {
        v1::HealthScope::Unspecified => v3::Occasion::Unspecified,
        v1::HealthScope::Baseline => v3::Occasion::Baseline,
        v1::HealthScope::Bake => v3::Occasion::Bake,
        v1::HealthScope::Rollout => v3::Occasion::Rollout,
        v1::HealthScope::Drift => v3::Occasion::Watch,
        v1::HealthScope::Manual => v3::Occasion::Manual,
    }
}

fn health_scope(occasion: i32) -> v1::HealthScope {
    match v3::Occasion::try_from(occasion).unwrap_or_default() {
        v3::Occasion::Unspecified => v1::HealthScope::Unspecified,
        v3::Occasion::Baseline => v1::HealthScope::Baseline,
        v3::Occasion::Bake => v1::HealthScope::Bake,
        v3::Occasion::Rollout => v1::HealthScope::Rollout,
        v3::Occasion::Watch => v1::HealthScope::Drift,
        v3::Occasion::Manual => v1::HealthScope::Manual,
    }
}

pub fn node(n: v1::NodeOperationResult) -> v3::Node {
    v3::Node {
        registered: n.registered,
        eligible: n.eligible,
        draining: n.draining,
        changed: n.changed,
        summary: n.summary,
        pool: n.pool,
        token: n.token,
    }
}

pub fn node_v1(n: v3::Node) -> v1::NodeOperationResult {
    v1::NodeOperationResult {
        registered: n.registered,
        eligible: n.eligible,
        draining: n.draining,
        changed: n.changed,
        summary: n.summary,
        pool: n.pool,
        token: n.token,
    }
}

pub fn node_action(op: v1::NodeOp) -> String {
    let op = match op {
        v1::NodeOp::Unspecified => "",
        v1::NodeOp::Status => "status",
        v1::NodeOp::Undrain => "undrain",
        v1::NodeOp::Drain => "drain",
        v1::NodeOp::Join => "join",
    };
    format!("node.{op}")
}

/// `None` when `action` is not about a node.
pub fn node_op(action: &str) -> Option<v1::NodeOp> {
    Some(match action.strip_prefix("node.")? {
        "status" => v1::NodeOp::Status,
        "undrain" => v1::NodeOp::Undrain,
        "drain" => v1::NodeOp::Drain,
        "join" => v1::NodeOp::Join,
        _ => v1::NodeOp::Unspecified,
    })
}

/// What the server has assigned but not yet sent: v1 assigns a revision ahead
/// of each message that works on it, and v3 sends both as one.
#[derive(Default)]
pub struct Assigned(HashMap<String, v1::Assign>);

impl Assigned {
    /// The work on `target` at `revision`, or only the revision's name where
    /// nothing was assigned.
    fn work(&mut self, target_id: &str, revision: &str) -> v3::Work {
        match self.0.remove(target_id) {
            Some(a) if a.revision == revision => v3::Work {
                revision: a.revision,
                digest: a.tree_digest,
                stable: a.stable,
                secrets: a.secrets.map(secrets),
                target: a.cluster.map(target),
                remove: a.destroy,
            },
            _ => v3::Work {
                revision: revision.to_owned(),
                ..Default::default()
            },
        }
    }

    /// The message a plugin gets. An Assign is kept for the one it precedes.
    pub fn carry(&mut self, names: &Names, message: v1::ServerMessage) -> Option<v3::ToPlugin> {
        use v1::server_message::Msg;
        use v3::to_plugin::Message as To;
        let message = match message.msg? {
            Msg::Assign(a) => {
                names.learn_cluster(&a.target, a.cluster.as_ref());
                self.0.insert(a.target.clone(), a);
                return None;
            }
            Msg::Welcome(w) => To::Welcome(v3::Welcome {
                session: w.session_id,
                server_version: w.server_version,
                token: w.issued_token,
                standing: w.status,
                labels: w.labels,
                stable: stable(w.stable_revision, w.stable_tree_digest, w.secrets),
                paused: paths(super::HOST, &w.paused_modules),
                local_apply_off: w.local_runs.is_some_and(|l| l.apply_off),
            }),
            Msg::HostUpdate(u) => To::Welcome(v3::Welcome {
                standing: u.status,
                labels: u.labels,
                stable: stable(u.stable_revision, u.stable_tree_digest, u.secrets),
                paused: paths(super::HOST, &u.paused_modules),
                local_apply_off: u.local_runs.is_some_and(|l| l.apply_off),
                ..Default::default()
            }),
            Msg::Lease(l) => {
                names.learn_cluster(&l.target, l.cluster.as_ref());
                let mut work = self.work(&l.target, &l.applied_revision);
                if let Some(cluster) = l.cluster {
                    work.target = Some(target(cluster));
                }
                let watch = l.watch.unwrap_or_default();
                let scope = names.scope(&l.target, &[""; 0]);
                To::Lease(v3::Lease {
                    units: paths(&scope.driver, &l.units),
                    scope: Some(scope),
                    work: Some(work),
                    health_every: watch.health,
                    drift_every: watch.drift,
                    drift_in: l.drift_in,
                    ended: false,
                    reason: String::new(),
                })
            }
            Msg::Release(r) => To::Lease(v3::Lease {
                scope: Some(names.scope(&r.target, &[""; 0])),
                ended: true,
                reason: r.reason,
                ..Default::default()
            }),
            Msg::Interrupt(i) => To::Cancel(v3::Cancel {
                scope: Some(names.scope(&i.target, &[""; 0])),
                reason: i.reason,
            }),
            Msg::CheckDrift(c) => To::Plan(v3::Plan {
                scope: Some(names.scope(&c.target, &[c.workload])),
                work: None,
            }),
            Msg::Plan(p) => To::Plan(v3::Plan {
                work: Some(self.work(&p.target, &p.revision)),
                scope: Some(scope(names, &p.target, p.workload, p.units)),
            }),
            Msg::Apply(a) => To::Apply(v3::Apply {
                work: Some(self.work(&a.target, &a.revision)),
                unchanged: paths(super::HOST, &a.carried_units),
                scope: Some(scope(names, &a.target, a.workload, a.units)),
                digest: a.plan_digest,
                approval_digest: a.approval_digest,
                any_plan: a.force_plan,
                force: a.force,
                waived_checks: a.waived_checks,
                rollout: a.rollout_id,
                phase: a.phase,
                back: None,
                traceparent: a.traceparent,
                run: a.run_id,
            }),
            Msg::Rollback(r) => To::Apply(v3::Apply {
                work: Some(self.work(&r.target, &r.revision)),
                unchanged: paths(super::HOST, &r.carried_units),
                scope: Some(scope(names, &r.target, r.workload, r.units)),
                rollout: r.rollout_id,
                back: Some(v3::Back { reason: r.reason }),
                traceparent: r.traceparent,
                run: r.run_id,
                ..Default::default()
            }),
            Msg::Health(h) => To::Check(v3::Check {
                work: Some(self.work(&h.target, &h.revision)),
                run: h.request_id,
                scope: Some(scope(names, &h.target, h.workload, h.modules)),
                occasion: occasion(h.scope) as i32,
                until: h.until,
                traceparent: h.traceparent,
            }),
            Msg::Action(a) => To::Act(v3::Act {
                work: Some(self.work(&a.target, &a.revision)),
                run: a.action_id,
                scope: Some(names.scope(&a.target, &[a.module])),
                action: a.action,
                arguments: filled(&a.instances)
                    .map(|i| (INSTANCES.to_owned(), i.to_owned()))
                    .into_iter()
                    .collect(),
                deadline: None,
                traceparent: a.traceparent,
            }),
            Msg::Upgrade(u) => To::Act(v3::Act {
                scope: Some(names.scope("", &[""; 0])),
                action: UPGRADE.into(),
                arguments: [
                    ("version".to_owned(), u.version),
                    ("when_idle".to_owned(), u.when_idle.to_string()),
                ]
                .into(),
                ..Default::default()
            }),
            Msg::NodeOperation(n) => {
                names.learn_cluster(&n.target, n.cluster.as_ref());
                let action = node_action(n.op());
                To::Act(v3::Act {
                    run: n.op_id,
                    scope: Some(names.scope(&n.target, &[""; 0])),
                    work: Some(v3::Work {
                        revision: n.revision,
                        target: n.cluster.map(target),
                        ..Default::default()
                    }),
                    action,
                    arguments: [
                        ("node", n.node),
                        ("pool", n.pool),
                        ("aliases", n.aliases.join(",")),
                    ]
                    .into_iter()
                    .filter(|(_, v)| !v.is_empty())
                    .map(|(k, v)| (k.to_owned(), v))
                    .collect(),
                    deadline: n.deadline,
                    traceparent: String::new(),
                })
            }
            Msg::Ack(a) => To::Ack(v3::Ack {
                reports: a.report_ids,
            }),
            // HTTP/2 keeps the connection alive, and a refusal is a status.
            Msg::Ping(_) | Msg::Rejected(_) => return None,
        };
        Some(v3::ToPlugin {
            message: Some(message),
        })
    }
}

/// A host's `units`, or the cluster's one `workload`.
fn scope(names: &Names, target: &str, workload: String, units: Vec<String>) -> v3::Scope {
    match target.is_empty() {
        true => names.scope(target, &units),
        false => names.scope(target, &[workload]),
    }
}

fn stable(revision: String, digest: String, bundle: Option<v1::SecretBundle>) -> Option<v3::Work> {
    Some(v3::Work {
        revision,
        digest,
        stable: true,
        secrets: bundle.map(secrets),
        ..Default::default()
    })
}

/// A plugin's message, as the server handles it.
pub fn from_plugin(names: &Names, message: v3::FromPlugin) -> Vec<v1::AgentMessage> {
    use v1::agent_message::Msg;
    use v3::from_plugin::Message as From;
    let messages = match message.message {
        None | Some(From::Ask(_)) => Vec::new(),
        Some(From::Register(r)) => vec![Msg::Hello(hello(r))],
        // A comparison that failed says nothing of what drifted.
        Some(From::Planned(p)) if p.drift && !p.error.is_empty() => Vec::new(),
        Some(From::Planned(p)) => vec![planned(names, p)],
        Some(From::Status(s)) => status(names, s).into_iter().collect(),
        Some(From::Finished(f)) => finished(names, f).into_iter().collect(),
        Some(From::Observed(o)) => observed(names, o),
    };
    messages
        .into_iter()
        .map(|msg| v1::AgentMessage { msg: Some(msg) })
        .collect()
}

fn hello(r: v3::Register) -> v1::Hello {
    let machine = r.machine.unwrap_or_default();
    v1::Hello {
        host_id: r.name,
        agent_version: r.version,
        labels: machine.labels,
        applied_revision: machine.revision,
        last_plan_digest: machine.plan_digest,
        token: r.token,
        platform: machine.platform,
        arch: machine.arch,
        bootstrap: machine.enrolling,
        unreported_apply_revisions: r.unreported_revisions,
        capabilities: Vec::new(),
        boot_id: machine.boot_id,
        workload_token: r.identity,
        workload_jwks: r.identity_keys,
        unreported_local_runs: r.unreported_runs,
        drivers: r.drivers,
    }
}

fn planned(names: &Names, p: v3::Planned) -> v1::agent_message::Msg {
    use v1::agent_message::Msg;
    let place = names.place(p.scope);
    let workload = place.workload();
    let bare = |paths: &[String]| units(&place.driver, paths);
    if p.drift {
        return Msg::Drift(v1::Drift {
            revision: p.revision,
            plan_digest: p.digest,
            changes: p.changes,
            removals: p.removals,
            plan_json: p.detail,
            repaired_units: bare(&p.repaired),
            target: place.target,
            workload,
        });
    }
    Msg::Plan(v1::PlanResult {
        revision: p.revision,
        digest: p.digest,
        plan_json: p.detail,
        changes: p.changes,
        removals: p.removals,
        destructive: p.destructive,
        deferred_modules: bare(&p.deferred),
        error: p.error,
        module_errors: p
            .unit_errors
            .into_iter()
            .map(|e| format!("{}: {}", unit(&place.driver, &e.unit), e.error))
            .collect(),
        approval_digest: p.approval_digest,
        target: place.target,
        workload,
        run_id: p.run,
    })
}

fn status(names: &Names, s: v3::Status) -> Option<v1::agent_message::Msg> {
    use v1::agent_message::Msg;
    let state = s.state();
    let place = names.place(s.scope);
    let Some(step) = s.step else {
        // Of one unit, it is no word on the target.
        return (!place.target.is_empty() && place.unit.is_empty()).then(|| {
            Msg::TargetStatus(v1::TargetStatus {
                target: place.target,
                reachable: state != v3::State::Unknown,
                error: s.message,
                at: s.at,
                waiting: matches!(
                    state,
                    v3::State::Waiting | v3::State::NeedsYou | v3::State::Failed
                ),
                machines: s.machines,
                needs_someone: matches!(state, v3::State::NeedsYou | v3::State::Failed),
            })
        });
    };
    // On a host the scope names the unit at work, on a cluster the
    // placement, which is the same.
    let module = place.unit.clone();
    Some(Msg::Apply(v1::ApplyEvent {
        revision: step.revision,
        plan_digest: step.plan_digest,
        at: s.at,
        event_json: step.detail,
        workload: place.workload(),
        module,
        step_id: step.id,
        step_state: step.state,
        error: step.error.map(error_v1),
        target: place.target,
        action_id: step.run,
        local: step.origin.map(origin_v1),
    }))
}

fn finished(names: &Names, f: v3::Finished) -> Option<v1::agent_message::Msg> {
    use v1::agent_message::Msg;
    use v3::finished::What;
    let place = names.place(f.scope);
    let driver = place.driver.as_str();
    let named = |is: fn(&v3::UnitResult) -> bool| -> Vec<String> {
        f.units
            .iter()
            .filter(|u| is(u))
            .map(|u| unit(driver, &u.unit))
            .collect()
    };
    // A plugin that applies all of a revision or nothing need not say which.
    let all = What::Applied(v3::Applied {
        revision: match f.succeeded {
            true => f.revision.clone(),
            false => String::new(),
        },
    });
    Some(match f.what.unwrap_or(all) {
        What::Applied(applied) => Msg::Result(v1::ApplyResult {
            failed_module: named(|u| u.failed).into_iter().next().unwrap_or_default(),
            rolled_back_modules: named(|u| u.rolled_back),
            not_started_modules: named(|u| u.not_started),
            stale_modules: named(|u| u.stale),
            failed_checks: f
                .units
                .iter()
                .flat_map(|u| {
                    let name = unit(driver, &u.unit);
                    u.failed_checks.iter().map(move |c| format!("{name}/{c}"))
                })
                .collect(),
            revision: f.revision,
            plan_digest: f.plan_digest,
            succeeded: f.succeeded,
            duration: f.duration,
            changes: f.changes,
            removals: f.removals,
            applied_revision: applied.revision,
            error: f.error,
            outcome_json: f.detail,
            report_id: f.report,
            needs_attention: f.needs_you,
            error_detail: f.error_detail.map(error_v1),
            reboot: f.reboot.map(reboot_v1),
            workload: place.workload(),
            target: place.target,
            local: f.origin.map(origin_v1),
            run_id: f.run,
            cut: f.cut,
        }),
        What::Reverted(r) => Msg::Rollback(v1::LocalRollback {
            modules: f.units.iter().map(|u| unit(driver, &u.unit)).collect(),
            from_revision: r.from,
            to_revision: f.revision,
            reason: r.reason,
            at: r.at,
            evidence: results(driver, r.evidence),
            succeeded: f.succeeded,
            report_id: f.report,
            rollback_error: f.error,
            rollback_outcome_json: f.detail,
        }),
        What::Acted(a) => match a.action.as_str() {
            UPGRADE => Msg::Upgrade(v1::UpgradeResult {
                version: f.revision,
                outcome: match (f.succeeded, a.summary.as_str()) {
                    (false, _) => v1::UpgradeOutcome::Failed,
                    (true, UP_TO_DATE) => v1::UpgradeOutcome::UpToDate,
                    (true, _) => v1::UpgradeOutcome::Updated,
                } as i32,
                error: f.error,
            }),
            REBOOT if f.run.is_empty() => Msg::RebootFailed(v1::RebootFailed {
                boot_id: f.reboot.unwrap_or_default().boot_id,
                error: f.error,
            }),
            action if node_op(action).is_some() => Msg::NodeOperation(v1::NodeOperationDone {
                op_id: f.run,
                result: a.node.map(node_v1),
                error: f.error,
            }),
            _ => Msg::Action(v1::ActionResult {
                action_id: f.run,
                module: place.unit.clone(),
                action: a.action,
                revision: f.revision,
                succeeded: f.succeeded,
                duration: f.duration,
                summary: a.summary,
                error: f.error,
                error_detail: f.error_detail.map(error_v1),
                outcome_json: f.detail,
                report_id: f.report,
                plan_digest: f.plan_digest,
                changes: f.changes,
                reboot: f.reboot.map(reboot_v1),
                workload: place.workload(),
                target: place.target,
            }),
        },
    })
}

fn observed(names: &Names, o: v3::Observed) -> Vec<v1::agent_message::Msg> {
    use v1::agent_message::Msg;
    let place = names.place(o.scope);
    let mut messages = Vec::new();
    if !o.facts.is_empty() {
        messages.push(Msg::Facts(v1::Facts {
            json: o.facts,
            collected_at: o.at,
            target: place.target.clone(),
        }));
    }
    if let Some(h) = o.health {
        messages.push(Msg::Health(v1::HealthReport {
            scope: health_scope(h.occasion) as i32,
            request_id: h.run,
            revision: o.revision.clone(),
            results: results(&place.driver, h.readings),
            workload: place.workload(),
            target: place.target.clone(),
            local: h.origin.map(origin_v1),
        }));
    }
    if messages.is_empty() && place.target.is_empty() {
        messages.push(Msg::Heartbeat(v1::Heartbeat {
            at: o.at,
            applied_revision: o.revision,
            busy: o.busy,
        }));
    }
    messages
}

/// What a plugin says, as it goes to the server. Hello is
/// [`register`]'s, and a node operation's request an Ask.
pub fn to_server(names: &Names, message: v1::AgentMessage) -> Option<v3::FromPlugin> {
    use v1::agent_message::Msg;
    use v3::from_plugin::Message as From;
    let message = match message.msg? {
        Msg::Hello(h) => From::Register(register(h)),
        Msg::Facts(f) => From::Observed(v3::Observed {
            scope: Some(names.scope(&f.target, &[""; 0])),
            at: f.collected_at,
            facts: f.json,
            ..Default::default()
        }),
        Msg::Heartbeat(h) => From::Observed(v3::Observed {
            scope: Some(names.scope("", &[""; 0])),
            at: h.at,
            revision: h.applied_revision,
            busy: h.busy,
            ..Default::default()
        }),
        Msg::Health(h) => {
            let scope = names.scope(&h.target, &placement(&h.target, h.workload));
            From::Observed(v3::Observed {
                health: Some(v3::Health {
                    run: h.request_id,
                    occasion: occasion(h.scope) as i32,
                    readings: readings(&scope.driver, h.results),
                    origin: h.local.map(origin),
                }),
                scope: Some(scope),
                revision: h.revision,
                ..Default::default()
            })
        }
        Msg::Plan(p) => {
            let scope = names.scope(&p.target, &placement(&p.target, p.workload));
            From::Planned(v3::Planned {
                revision: p.revision,
                digest: p.digest,
                approval_digest: p.approval_digest,
                changes: p.changes,
                removals: p.removals,
                destructive: p.destructive,
                detail: p.plan_json,
                deferred: paths(&scope.driver, &p.deferred_modules),
                unit_errors: p
                    .module_errors
                    .iter()
                    .map(|e| {
                        let (module, error) = e.split_once(": ").unwrap_or(("", e));
                        v3::UnitError {
                            unit: path(&scope.driver, module),
                            error: error.to_owned(),
                        }
                    })
                    .collect(),
                error: p.error,
                drift: false,
                repaired: Vec::new(),
                scope: Some(scope),
                run: p.run_id,
                steps: Vec::new(),
            })
        }
        Msg::Drift(d) => {
            let scope = names.scope(&d.target, &placement(&d.target, d.workload));
            From::Planned(v3::Planned {
                revision: d.revision,
                digest: d.plan_digest,
                changes: d.changes,
                removals: d.removals,
                detail: d.plan_json,
                drift: true,
                repaired: paths(&scope.driver, &d.repaired_units),
                scope: Some(scope),
                ..Default::default()
            })
        }
        Msg::Apply(e) => {
            let about = match e.target.is_empty() {
                true => e.module,
                false => e.workload,
            };
            From::Status(v3::Status {
                scope: Some(names.scope(&e.target, filled(&about).as_slice())),
                at: e.at,
                state: v3::State::Working as i32,
                message: String::new(),
                step: Some(v3::Step {
                    run: e.action_id,
                    revision: e.revision,
                    plan_digest: e.plan_digest,
                    id: e.step_id,
                    state: e.step_state,
                    error: e.error.map(error),
                    detail: e.event_json,
                    origin: e.local.map(origin),
                }),
                machines: None,
            })
        }
        Msg::TargetStatus(s) => From::Status(v3::Status {
            scope: Some(names.scope(&s.target, &[""; 0])),
            at: s.at,
            state: match (s.reachable, s.waiting) {
                (true, false) => v3::State::Ok,
                (true, true) if s.needs_someone => v3::State::NeedsYou,
                (true, true) => v3::State::Waiting,
                (false, _) => v3::State::Unknown,
            } as i32,
            message: s.error,
            step: None,
            machines: s.machines,
        }),
        Msg::Result(r) => From::Finished(applied(names, r)),
        Msg::Rollback(r) => {
            let scope = names.scope("", &r.modules);
            From::Finished(v3::Finished {
                report: r.report_id,
                units: scope
                    .units
                    .iter()
                    .map(|u| v3::UnitResult {
                        unit: u.clone(),
                        rolled_back: true,
                        ..Default::default()
                    })
                    .collect(),
                what: Some(v3::finished::What::Reverted(v3::Reverted {
                    from: r.from_revision,
                    reason: r.reason,
                    at: r.at,
                    evidence: readings(&scope.driver, r.evidence),
                })),
                scope: Some(scope),
                revision: r.to_revision,
                succeeded: r.succeeded,
                error: r.rollback_error,
                detail: r.rollback_outcome_json,
                ..Default::default()
            })
        }
        Msg::Action(a) => From::Finished(v3::Finished {
            report: a.report_id,
            scope: Some(names.scope(&a.target, &[a.module])),
            run: a.action_id,
            revision: a.revision,
            plan_digest: a.plan_digest,
            succeeded: a.succeeded,
            error: a.error,
            error_detail: a.error_detail.map(error),
            duration: a.duration,
            changes: a.changes,
            detail: a.outcome_json,
            reboot: a.reboot.map(reboot),
            what: acted(a.action, a.summary, None),
            ..Default::default()
        }),
        Msg::Upgrade(u) => {
            let outcome = u.outcome();
            From::Finished(v3::Finished {
                scope: Some(names.scope("", &[""; 0])),
                revision: u.version,
                succeeded: outcome != v1::UpgradeOutcome::Failed,
                error: u.error,
                what: acted(
                    UPGRADE.into(),
                    match outcome {
                        v1::UpgradeOutcome::UpToDate => UP_TO_DATE.into(),
                        _ => String::new(),
                    },
                    None,
                ),
                ..Default::default()
            })
        }
        Msg::RebootFailed(r) => From::Finished(v3::Finished {
            scope: Some(names.scope("", &[""; 0])),
            error: r.error,
            reboot: Some(v3::Reboot {
                boot_id: r.boot_id,
                ..Default::default()
            }),
            what: acted(REBOOT.into(), String::new(), None),
            ..Default::default()
        }),
        Msg::NodeOperation(n) => From::Finished(v3::Finished {
            run: n.op_id,
            succeeded: n.error.is_empty(),
            error: n.error,
            what: acted("node.done".into(), String::new(), n.result.map(node)),
            ..Default::default()
        }),
    };
    Some(v3::FromPlugin {
        message: Some(message),
    })
}

fn acted(action: String, summary: String, node: Option<v3::Node>) -> Option<v3::finished::What> {
    Some(v3::finished::What::Acted(v3::Acted {
        action,
        summary,
        node,
    }))
}

/// The one workload that a report about a cluster names, if it does.
fn placement(target: &str, workload: String) -> Vec<String> {
    match target.is_empty() || workload.is_empty() {
        true => Vec::new(),
        false => vec![workload],
    }
}

fn register(h: v1::Hello) -> v3::Register {
    v3::Register {
        name: h.host_id,
        version: h.agent_version,
        token: h.token,
        identity: h.workload_token,
        identity_keys: h.workload_jwks,
        drivers: h.drivers,
        machine: Some(v3::Machine {
            platform: h.platform,
            arch: h.arch,
            boot_id: h.boot_id,
            labels: h.labels,
            revision: h.applied_revision,
            plan_digest: h.last_plan_digest,
            enrolling: h.bootstrap,
        }),
        unreported_revisions: h.unreported_apply_revisions,
        unreported_runs: h.unreported_local_runs,
    }
}

fn applied(names: &Names, r: v1::ApplyResult) -> v3::Finished {
    let scope = names.scope(&r.target, &placement(&r.target, r.workload));
    let mut by_unit: BTreeMap<String, v3::UnitResult> = BTreeMap::new();
    let mut of = |name: &str, set: &dyn Fn(&mut v3::UnitResult)| {
        let entry = by_unit.entry(path(&scope.driver, name)).or_default();
        set(entry);
    };
    if let Some(failed) = filled(&r.failed_module) {
        of(failed, &|u| u.failed = true);
    }
    for unit in &r.rolled_back_modules {
        of(unit, &|u| u.rolled_back = true);
    }
    for unit in &r.not_started_modules {
        of(unit, &|u| u.not_started = true);
    }
    for unit in &r.stale_modules {
        of(unit, &|u| u.stale = true);
    }
    for check in &r.failed_checks {
        let (unit, check) = check.split_once('/').unwrap_or((check, ""));
        of(unit, &|u| u.failed_checks.push(check.to_owned()));
    }
    v3::Finished {
        report: r.report_id,
        scope: Some(scope),
        run: r.run_id,
        revision: r.revision,
        plan_digest: r.plan_digest,
        succeeded: r.succeeded,
        error: r.error,
        error_detail: r.error_detail.map(error),
        duration: r.duration,
        changes: r.changes,
        removals: r.removals,
        detail: r.outcome_json,
        units: by_unit
            .into_iter()
            .map(|(unit, result)| v3::UnitResult { unit, ..result })
            .collect(),
        needs_you: r.needs_attention,
        cut: r.cut,
        reboot: r.reboot.map(reboot),
        origin: r.local.map(origin),
        what: Some(v3::finished::What::Applied(v3::Applied {
            revision: r.applied_revision,
        })),
        steps: Vec::new(),
    }
}

/// What a plugin is told, as the agent handles it: work is assigned first and
/// asked for second.
pub fn from_server(names: &Names, message: v3::ToPlugin) -> Vec<v1::ServerMessage> {
    use v1::server_message::Msg;
    use v3::to_plugin::Message as To;
    let messages = match message.message {
        None | Some(To::Answer(_)) => Vec::new(),
        Some(To::Welcome(w)) => {
            let work = w.stable.unwrap_or_default();
            let paused_modules = units(super::HOST, &w.paused);
            let local_runs = Some(v1::LocalRuns {
                apply_off: w.local_apply_off,
            });
            let secrets = work.secrets.map(secret_bundle);
            vec![match w.session.is_empty() {
                true => Msg::HostUpdate(v1::HostUpdate {
                    status: w.standing,
                    labels: w.labels,
                    stable_revision: work.revision,
                    secrets,
                    stable_tree_digest: work.digest,
                    paused_modules,
                    local_runs,
                }),
                false => Msg::Welcome(v1::Welcome {
                    server_version: w.server_version,
                    session_id: w.session,
                    stable_revision: work.revision,
                    issued_token: w.token,
                    labels: w.labels,
                    status: w.standing,
                    secrets,
                    stable_tree_digest: work.digest,
                    paused_modules,
                    local_runs,
                }),
            }]
        }
        Some(To::Lease(l)) => {
            let place = names.place(l.scope);
            if l.ended {
                vec![Msg::Release(v1::Release {
                    target: place.target,
                    reason: l.reason,
                })]
            } else {
                let mut work = l.work.unwrap_or_default();
                let cluster = work.target.clone().map(|t| cluster(t, &place));
                let revision = std::mem::take(&mut work.revision);
                let mut messages = Vec::new();
                if !revision.is_empty() {
                    work.revision = revision.clone();
                    messages.push(assign(&place, String::new(), work));
                }
                messages.push(Msg::Lease(v1::Lease {
                    target: place.target,
                    cluster,
                    applied_revision: revision,
                    watch: Some(v1::Watch {
                        health: l.health_every,
                        drift: l.drift_every,
                    }),
                    drift_in: l.drift_in,
                    units: units(&place.driver, &l.units),
                }));
                messages
            }
        }
        Some(To::Plan(p)) => {
            let place = names.place(p.scope);
            let workload = place.workload();
            match p.work {
                None => vec![Msg::CheckDrift(v1::CheckDrift {
                    target: place.target,
                    workload,
                })],
                Some(work) => {
                    let revision = work.revision.clone();
                    let assign = assign_known(&place, &workload, work);
                    let plan = Msg::Plan(v1::RequestPlan {
                        revision,
                        units: host_units(&place),
                        target: place.target,
                        workload,
                    });
                    assign.into_iter().chain([plan]).collect()
                }
            }
        }
        Some(To::Apply(a)) => {
            let place = names.place(a.scope);
            let workload = place.workload();
            let work = a.work.unwrap_or_default();
            let revision = work.revision.clone();
            let carried_units = units(super::HOST, &a.unchanged);
            let assign = assign_known(&place, &workload, work);
            let apply = match a.back {
                Some(back) => Msg::Rollback(v1::Rollback {
                    revision,
                    reason: back.reason,
                    rollout_id: a.rollout,
                    traceparent: a.traceparent,
                    units: host_units(&place),
                    target: place.target,
                    workload,
                    carried_units,
                    run_id: a.run,
                }),
                None => Msg::Apply(v1::Apply {
                    revision,
                    plan_digest: a.digest,
                    approval_token: String::new(),
                    waived_checks: a.waived_checks,
                    rollout_id: a.rollout,
                    phase: a.phase,
                    force: a.force,
                    traceparent: a.traceparent,
                    units: host_units(&place),
                    force_plan: a.any_plan,
                    approval_digest: a.approval_digest,
                    target: place.target,
                    workload,
                    carried_units,
                    run_id: a.run,
                }),
            };
            assign.into_iter().chain([apply]).collect()
        }
        Some(To::Check(c)) => {
            let place = names.place(c.scope);
            let workload = place.workload();
            let work = c.work.unwrap_or_default();
            let revision = work.revision.clone();
            let assign = assign_known(&place, &workload, work);
            let check = Msg::Health(v1::RunHealth {
                request_id: c.run,
                scope: health_scope(c.occasion) as i32,
                modules: host_units(&place),
                until: c.until,
                traceparent: c.traceparent,
                target: place.target,
                revision,
                workload,
            });
            assign.into_iter().chain([check]).collect()
        }
        Some(To::Act(a)) => act(names, a),
        Some(To::Cancel(c)) => vec![Msg::Interrupt(v1::Interrupt {
            target: names.place(c.scope).target,
            reason: c.reason,
        })],
        Some(To::Ack(a)) => vec![Msg::Ack(v1::Ack {
            report_ids: a.reports,
        })],
    };
    messages
        .into_iter()
        .map(|msg| v1::ServerMessage { msg: Some(msg) })
        .collect()
}

/// Of a host, the units that a message is about.
fn host_units(place: &Place) -> Vec<String> {
    match place.target.is_empty() {
        true => place.units.clone(),
        false => Vec::new(),
    }
}

fn assign(place: &Place, workload: String, work: v3::Work) -> v1::server_message::Msg {
    v1::server_message::Msg::Assign(v1::Assign {
        cluster: work.target.map(|t| cluster(t, place)),
        revision: work.revision,
        stable: work.stable,
        secrets: work.secrets.map(secret_bundle),
        tree_digest: work.digest,
        target: place.target.clone(),
        workload,
        destroy: work.remove,
    })
}

/// The Assign of `work`, unless it only names a revision that was assigned
/// before.
fn assign_known(place: &Place, workload: &str, work: v3::Work) -> Option<v1::server_message::Msg> {
    (!work.digest.is_empty() || work.secrets.is_some() || work.target.is_some() || work.remove)
        .then(|| assign(place, workload.to_owned(), work))
}

fn act(names: &Names, mut a: v3::Act) -> Vec<v1::server_message::Msg> {
    use v1::server_message::Msg;
    let place = names.place(a.scope);
    let mut argument = |name: &str| a.arguments.remove(name).unwrap_or_default();
    if place.target.is_empty() && a.action == UPGRADE {
        return vec![Msg::Upgrade(v1::Upgrade {
            version: argument("version"),
            when_idle: argument("when_idle") == "true",
        })];
    }
    let work = a.work.unwrap_or_default();
    if let Some(op) = node_op(&a.action) {
        return vec![Msg::NodeOperation(v1::RunNodeOperation {
            op_id: a.run,
            cluster: work.target.map(|t| cluster(t, &place)),
            target: place.target,
            op: op as i32,
            node: argument("node"),
            pool: argument("pool"),
            aliases: filled(&argument("aliases"))
                .map(|all| all.split(',').map(str::to_owned).collect())
                .unwrap_or_default(),
            revision: work.revision,
            deadline: a.deadline,
        })];
    }
    let workload = place.workload();
    let revision = work.revision.clone();
    let instances = argument(INSTANCES);
    let assign = assign_known(&place, &workload, work);
    let action = Msg::Action(v1::RunAction {
        action_id: a.run,
        module: place.unit.clone(),
        action: a.action,
        revision,
        traceparent: a.traceparent,
        target: place.target,
        workload,
        instances,
    });
    assign.into_iter().chain([action]).collect()
}

/// The secrets in a [`v3::SecretNames`] answer.
pub fn decode_secrets(data: &[u8]) -> Result<v1::SecretBundle, prost::DecodeError> {
    v3::Secrets::decode(data).map(secret_bundle)
}
