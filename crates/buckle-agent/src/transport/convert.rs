//! Conversions between the transport-neutral agent types and the protobuf
//! messages in [`buckle_proto::v1`].

use super::{
    ApplyPolicy, Hello, HostUpdate, Instruction, LocalRollbackRecord, Report, UpgradeReport,
    WatchConfig, Welcome, WireCluster, WireSecret,
};
use buckle_core::health::{HealthReport, HealthResult, HealthStatus};
use buckle_core::plan::RevisionId;
use buckle_core::secrets::SecretStore;
use buckle_core::secrets::sinks::TransportSink;
use buckle_proto::v1 as pb;

/// A protobuf timestamp for a UTC instant.
pub fn timestamp(at: chrono::DateTime<chrono::Utc>) -> prost_types::Timestamp {
    prost_types::Timestamp {
        seconds: at.timestamp(),
        nanos: at.timestamp_subsec_nanos() as i32,
    }
}

/// The UTC instant of a protobuf timestamp, if it is representable.
pub fn from_timestamp(ts: &prost_types::Timestamp) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::from_timestamp(ts.seconds, ts.nanos.max(0) as u32)
}

fn non_empty(s: String) -> Option<String> {
    if s.is_empty() { None } else { Some(s) }
}

/// A filt-rs selector of every task of `units`; `None` selects all.
pub fn unit_selector(units: &[String]) -> Option<String> {
    let all: Vec<String> = units
        .iter()
        .map(|unit| format!("unit.id == {}", serde_json::Value::String(unit.clone())))
        .collect();
    (!all.is_empty()).then(|| all.join(" || "))
}

fn json_bytes<T: serde::Serialize>(value: &T) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_else(|err| {
        tracing::error!(error = %err, "could not serialise a report document as JSON");
        Vec::new()
    })
}

/// A node operation on the wire.
pub fn node_op_to_proto(op: buckle_core::task::NodeOp) -> pb::NodeOp {
    use buckle_core::task::NodeOp;
    match op {
        NodeOp::Status => pb::NodeOp::Status,
        NodeOp::Undrain => pb::NodeOp::Undrain,
        NodeOp::Drain => pb::NodeOp::Drain,
        NodeOp::Join => pb::NodeOp::Join,
    }
}

fn node_op_from_proto(op: pb::NodeOp) -> Option<buckle_core::task::NodeOp> {
    use buckle_core::task::NodeOp;
    match op {
        pb::NodeOp::Unspecified => None,
        pb::NodeOp::Status => Some(NodeOp::Status),
        pb::NodeOp::Undrain => Some(NodeOp::Undrain),
        pb::NodeOp::Drain => Some(NodeOp::Drain),
        pb::NodeOp::Join => Some(NodeOp::Join),
    }
}

/// A node operation's result as the server sent it.
pub fn node_reply_from_proto(r: pb::NodeOperationResult) -> buckle_core::task::NodeReply {
    buckle_core::task::NodeReply {
        registered: r.registered,
        eligible: r.eligible,
        draining: r.draining,
        changed: r.changed,
        summary: r.summary,
        pool: r.pool,
        token: (!r.token.is_empty()).then(|| r.token.into()),
    }
}

fn node_reply_to_proto(r: &buckle_core::task::NodeReply) -> pb::NodeOperationResult {
    use secrecy::ExposeSecret;
    pb::NodeOperationResult {
        registered: r.registered,
        eligible: r.eligible,
        draining: r.draining,
        changed: r.changed,
        summary: r.summary.clone(),
        pool: r.pool.clone(),
        token: r
            .token
            .as_ref()
            .map(|t| t.expose_secret().to_owned())
            .unwrap_or_default(),
    }
}

/// The protobuf Hello.
pub fn hello_to_proto(hello: &Hello) -> pb::Hello {
    pb::Hello {
        host_id: hello.host_id.clone(),
        agent_version: hello.agent_version.clone(),
        labels: hello
            .labels
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        applied_revision: hello
            .applied_revision
            .as_ref()
            .map(|r| r.0.clone())
            .unwrap_or_default(),
        last_plan_digest: hello.last_plan_digest.clone().unwrap_or_default(),
        token: hello.token.clone().unwrap_or_default(),
        platform: hello.platform.clone(),
        arch: hello.arch.clone(),
        bootstrap: hello.bootstrap,
        unreported_apply_revisions: hello
            .unreported_apply_revisions
            .iter()
            .map(|r| r.0.clone())
            .collect(),
        unreported_local_runs: hello.unreported_runs.clone(),
        capabilities: Vec::new(),
        boot_id: hello.boot_id.clone().unwrap_or_default(),
        workload_token: hello.workload_token.clone().unwrap_or_default(),
        workload_jwks: hello.workload_jwks.clone().unwrap_or_default(),
        drivers: hello
            .drivers
            .iter()
            .map(|d| driver_to_proto(*d, &hello.agent_version))
            .collect(),
    }
}

fn machines_to_proto(machines: &[crate::cluster::Machine]) -> buckle_proto::v3::TargetMachines {
    let machine = |m: &crate::cluster::Machine| buckle_proto::v3::TargetMachine {
        name: m.name.clone(),
        available: m.available,
    };
    buckle_proto::v3::TargetMachines {
        machines: machines.iter().map(machine).collect(),
    }
}

/// A driver of this agent, which has the agent's own version.
fn driver_to_proto(driver: buckle_core::model::Driver, version: &str) -> buckle_proto::v3::Driver {
    let t = driver.traits();
    buckle_proto::v3::Driver {
        name: driver.to_string(),
        version: version.to_owned(),
        traits: Some(buckle_proto::v3::Traits {
            whole_target: t.whole_target,
            one_target: t.one_target,
            state: t.state,
            lock: t.lock,
            outputs: t.outputs,
            machines: t.machines,
            drains: t.drains,
            renders: t.renders,
            exact_approval: t.exact_approval,
        }),
        ..Default::default()
    }
}

fn duration_to_proto(d: std::time::Duration) -> prost_types::Duration {
    prost_types::Duration {
        seconds: d.as_secs() as i64,
        nanos: d.subsec_nanos() as i32,
    }
}

/// The reboot a run asked for, as announced in its ApplyResult.
pub fn reboot_to_proto(reboot: &buckle_core::reboot::RebootRequest) -> pb::Reboot {
    pb::Reboot {
        delay: Some(duration_to_proto(reboot.delay)),
        timeout: Some(duration_to_proto(reboot.timeout)),
        boot_id: reboot.boot_id.clone().unwrap_or_default(),
        requested_by: reboot.requested_by.clone(),
    }
}

/// Secrets from a protobuf bundle.
/// A cluster target as the server described it. The fingerprint key is
/// moved, not copied: the WireCluster zeroes it on drop.
fn cluster_from_proto(mut c: pb::ClusterTarget) -> WireCluster {
    WireCluster {
        kind: std::mem::take(&mut c.kind),
        api: std::mem::take(&mut c.api),
        identity: std::mem::take(&mut c.identity),
        labels: std::mem::take(&mut c.labels).into_iter().collect(),
        fingerprint_key: std::mem::take(&mut c.fingerprint_key),
        namespaces: std::mem::take(&mut c.namespaces),
        excluded_namespaces: std::mem::take(&mut c.excluded_namespaces),
        paused_workloads: std::mem::take(&mut c.paused_workloads),
    }
}

/// A positive protobuf duration; `None` when absent or not positive.
fn duration_from_proto(d: Option<&prost_types::Duration>) -> Option<std::time::Duration> {
    let d = d?;
    let secs = u64::try_from(d.seconds).ok()?;
    let nanos = u32::try_from(d.nanos).ok()?;
    let out = std::time::Duration::new(secs, nanos);
    (!out.is_zero()).then_some(out)
}

pub fn secrets_from_proto(bundle: Option<pb::SecretBundle>) -> Vec<WireSecret> {
    bundle
        .map(|b| {
            b.secrets
                .into_iter()
                .map(|mut s| WireSecret {
                    name: std::mem::take(&mut s.name),
                    // Moved, not copied: the wire buffer becomes the
                    // WireSecret's, which zeroes it on drop.
                    value: std::mem::take(&mut s.value),
                    fingerprint: std::mem::take(&mut s.fingerprint),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// What a stack publishes, for the server to hand on.
pub fn secrets_to_proto(store: &SecretStore) -> pb::SecretBundle {
    let secrets = store
        .export(&TransportSink)
        .into_iter()
        .map(|(name, fingerprint, value)| pb::SecretValue {
            name,
            value,
            fingerprint: fingerprint.as_hex(),
        })
        .collect();
    pb::SecretBundle { secrets }
}

/// The instruction a server message carries, or `None` for an empty message.
pub fn instruction_from_proto(message: pb::ServerMessage) -> Option<Instruction> {
    use pb::server_message::Msg;
    Some(match message.msg? {
        Msg::Welcome(w) => Instruction::Welcome(Welcome {
            server_version: w.server_version,
            session_id: w.session_id,
            stable_revision: non_empty(w.stable_revision).map(RevisionId),
            issued_token: non_empty(w.issued_token),
            labels: w.labels.into_iter().collect(),
            status: w.status,
            secrets: secrets_from_proto(w.secrets),
            stable_tree_digest: non_empty(w.stable_tree_digest),
            paused_modules: w.paused_modules,
            local_apply: apply_policy(w.local_runs),
        }),
        Msg::Assign(a) => Instruction::Assign {
            revision: RevisionId(a.revision),
            stable: a.stable,
            secrets: secrets_from_proto(a.secrets),
            tree_digest: non_empty(a.tree_digest),
            target: non_empty(a.target),
            workload: non_empty(a.workload),
            cluster: a.cluster.map(cluster_from_proto),
            destroy: a.destroy,
        },
        Msg::Interrupt(i) => Instruction::Interrupt {
            target: i.target,
            reason: i.reason,
        },
        Msg::Lease(l) => {
            let watch = l.watch.unwrap_or_default();
            let defaults = WatchConfig::default();
            Instruction::Lease {
                target: l.target,
                cluster: l.cluster.map(cluster_from_proto),
                applied_revision: non_empty(l.applied_revision).map(RevisionId),
                watch: WatchConfig {
                    health: duration_from_proto(watch.health.as_ref()).unwrap_or(defaults.health),
                    drift: duration_from_proto(watch.drift.as_ref()).unwrap_or(defaults.drift),
                },
                drift_in: duration_from_proto(l.drift_in.as_ref()),
            }
        }
        Msg::Release(r) => Instruction::Release {
            target: r.target,
            reason: r.reason,
        },
        Msg::CheckDrift(c) => Instruction::CheckDrift {
            target: non_empty(c.target),
            workload: non_empty(c.workload),
        },
        Msg::NodeOperation(n) => match node_op_from_proto(n.op()) {
            Some(op) => Instruction::NodeOperation {
                op_id: n.op_id,
                target: n.target,
                cluster: n.cluster.map(cluster_from_proto),
                op,
                node: n.node,
                aliases: n.aliases,
                pool: non_empty(n.pool),
                revision: non_empty(n.revision).map(RevisionId),
                deadline: duration_from_proto(n.deadline.as_ref()),
            },
            // An operation a newer server knows: nothing this agent can do.
            None => Instruction::Ping,
        },
        Msg::Plan(p) => Instruction::RequestPlan {
            revision: RevisionId(p.revision),
            select: unit_selector(&p.units),
            target: non_empty(p.target),
            workload: non_empty(p.workload),
        },
        // The server always binds a digest: an empty one never matches a plan
        // and is refused as stale, rather than meaning "apply anything".
        // Only an operator's explicit force apply binds nothing.
        Msg::Apply(a) => Instruction::Apply {
            revision: RevisionId(a.revision),
            plan_digest: (!a.force_plan).then_some(a.plan_digest),
            approval_digest: (!a.force_plan)
                .then(|| non_empty(a.approval_digest))
                .flatten(),
            waived_checks: a.waived_checks,
            force: a.force,
            traceparent: non_empty(a.traceparent),
            select: unit_selector(&a.units),
            carried: a.carried_units,
            rollout_id: non_empty(a.rollout_id),
            phase: non_empty(a.phase),
            run: non_empty(a.run_id),
            target: non_empty(a.target),
            workload: non_empty(a.workload),
        },
        Msg::Rollback(r) => Instruction::Rollback {
            revision: RevisionId(r.revision),
            reason: r.reason,
            select: unit_selector(&r.units),
            carried: r.carried_units,
            rollout_id: non_empty(r.rollout_id),
            run: non_empty(r.run_id),
            traceparent: non_empty(r.traceparent),
            target: non_empty(r.target),
            workload: non_empty(r.workload),
        },
        Msg::Health(h) => {
            let scope = pb::HealthScope::try_from(h.scope)
                .ok()
                .and_then(pb::HealthScope::to_core)
                .map(scope_to_core)
                .unwrap_or(buckle_core::health::HealthScope::Manual);
            Instruction::RunHealth {
                request_id: h.request_id,
                scope,
                modules: h.modules,
                until: h.until.as_ref().and_then(from_timestamp),
                traceparent: non_empty(h.traceparent),
                target: non_empty(h.target),
                revision: non_empty(h.revision).map(RevisionId),
                workload: non_empty(h.workload),
            }
        }
        Msg::Action(a) => Instruction::RunAction {
            action_id: a.action_id,
            module: a.module,
            action: a.action,
            revision: RevisionId(a.revision),
            traceparent: non_empty(a.traceparent),
            target: non_empty(a.target),
            workload: non_empty(a.workload),
            instances: buckle_core::engine::task_actions::Instances::parse(&a.instances),
        },
        Msg::Ping(_) => Instruction::Ping,
        Msg::Upgrade(u) => Instruction::Upgrade {
            version: u.version,
            when_idle: u.when_idle,
        },
        Msg::HostUpdate(u) => Instruction::HostUpdate(HostUpdate {
            status: u.status,
            labels: u.labels.into_iter().collect(),
            stable_revision: non_empty(u.stable_revision).map(RevisionId),
            secrets: secrets_from_proto(u.secrets),
            stable_tree_digest: non_empty(u.stable_tree_digest),
            paused_modules: u.paused_modules,
            local_apply: apply_policy(u.local_runs),
        }),
        Msg::Ack(a) => Instruction::Ack {
            report_ids: a.report_ids,
        },
        Msg::Rejected(r) => Instruction::Rejected {
            reason: r.reason,
            retry: r.retry,
        },
    })
}

/// The core health scope for the protocol mirror type.
pub fn scope_to_core(scope: pb::buckle_health::HealthScope) -> buckle_core::health::HealthScope {
    use buckle_core::health::HealthScope as C;
    use pb::buckle_health::HealthScope as P;
    match scope {
        P::Baseline => C::Baseline,
        P::Bake => C::Bake,
        P::Rollout => C::Rollout,
        P::Drift => C::Drift,
        P::Manual => C::Manual,
    }
}

/// The protocol scope for a core health scope.
pub fn scope_to_proto(scope: buckle_core::health::HealthScope) -> pb::HealthScope {
    use buckle_core::health::HealthScope as C;
    use pb::buckle_health::HealthScope as P;
    let mirror = match scope {
        C::Baseline => P::Baseline,
        C::Bake => P::Bake,
        C::Rollout => P::Rollout,
        C::Drift => P::Drift,
        C::Manual => P::Manual,
    };
    mirror.into()
}

/// A protobuf health result.
pub fn health_result_to_proto(result: &HealthResult) -> pb::HealthResult {
    let (passed, unknown, reason) = match &result.status {
        HealthStatus::Pass => (true, false, String::new()),
        HealthStatus::Fail { reason } => (false, false, reason.clone()),
        HealthStatus::Unknown { reason } => (false, true, reason.clone()),
        HealthStatus::Paused => (false, true, "paused".to_owned()),
    };
    pb::HealthResult {
        module: result.module.clone(),
        check: result.check.clone(),
        kind: result.kind.clone(),
        required: result.required,
        passed,
        unknown,
        reason,
        paused: result.status == HealthStatus::Paused,
        at: Some(timestamp(result.at)),
        duration_ms: result.duration_ms.min(u32::MAX as u64) as u32,
    }
}

/// A protobuf health report.
pub fn health_report_to_proto(
    request_id: Option<&str>,
    revision: Option<&RevisionId>,
    report: &HealthReport,
) -> pb::HealthReport {
    pb::HealthReport {
        local: None,
        target: String::new(),
        workload: String::new(),
        scope: scope_to_proto(report.scope) as i32,
        request_id: request_id.unwrap_or_default().to_owned(),
        revision: revision.map(|r| r.0.clone()).unwrap_or_default(),
        results: report.results.iter().map(health_result_to_proto).collect(),
    }
}

/// Whether an unsuccessful outcome is the engine's "needs attention": no
/// module failed or rolled back, but some stayed blocked.
pub fn needs_attention(outcome: &buckle_core::engine::ApplyOutcome) -> bool {
    use buckle_core::engine::ModuleStatus;
    !outcome.succeeded
        && outcome.failed_module.is_none()
        && outcome.rolled_back_modules.is_empty()
        && outcome
            .module_results
            .iter()
            .any(|m| m.status == ModuleStatus::Blocked)
        && !outcome.module_results.iter().any(|m| {
            matches!(
                m.status,
                ModuleStatus::Failed | ModuleStatus::Unhealthy | ModuleStatus::RolledBack
            )
        })
}

/// A structured error on the wire.
pub fn error_detail_to_proto(report: &buckle_core::error::ErrorReport) -> pb::ErrorDetail {
    pb::ErrorDetail {
        kind: match report.kind {
            buckle_core::error::ErrorKind::User => "user",
            buckle_core::error::ErrorKind::System => "system",
        }
        .to_owned(),
        message: report.message.clone(),
        causes: report.causes.clone(),
        advice: report.advice.clone(),
    }
}

/// An apply event on the wire: the event as JSON plus its module, step id,
/// step state and (for a failure) structured error as plain fields.
pub fn apply_event_to_proto(
    revision: &buckle_core::plan::RevisionId,
    plan_digest: &str,
    at: chrono::DateTime<chrono::Utc>,
    event: &buckle_core::engine::ApplyEvent,
) -> pb::ApplyEvent {
    use buckle_core::engine::ApplyEvent as E;
    let module = match event {
        E::ModuleStarted { module }
        | E::ModuleFinished { module, .. }
        | E::StepStarted { module, .. }
        | E::StepFinished { module, .. }
        | E::StepFailed { module, .. }
        | E::StepBlocked { module, .. }
        | E::StepSkipped { module, .. }
        | E::StepProgress { module, .. }
        | E::HandlerRun { module, .. }
        | E::HealthChecked { module, .. } => module.clone(),
        E::RemovalRun { .. } | E::FactsRefreshed { .. } => String::new(),
    };
    let step_state = event
        .step_state()
        .and_then(|s| match serde_json::to_value(s) {
            Ok(serde_json::Value::String(s)) => Some(s),
            _ => None,
        })
        .unwrap_or_default();
    pb::ApplyEvent {
        local: None,
        target: String::new(),
        workload: String::new(),
        action_id: String::new(),
        revision: revision.0.clone(),
        plan_digest: plan_digest.to_owned(),
        at: Some(timestamp(at)),
        event_json: json_bytes(event),
        module,
        step_id: event
            .step()
            .map(|(_, id)| id.to_owned())
            .unwrap_or_default(),
        step_state,
        error: match event {
            E::StepFailed {
                error_detail: Some(detail),
                ..
            } => Some(error_detail_to_proto(detail)),
            E::StepFailed { error, .. } => Some(pb::ErrorDetail {
                kind: "system".into(),
                message: error.clone(),
                ..Default::default()
            }),
            _ => None,
        },
    }
}

fn plan_result(plan: &buckle_core::plan::Plan, error: String) -> pb::PlanResult {
    pb::PlanResult {
        run_id: String::new(),
        target: String::new(),
        workload: String::new(),
        module_errors: plan
            .indeterminate
            .iter()
            .filter(|i| i.plan_error)
            .map(|i| format!("{}: {}", i.module, i.reason))
            .collect(),
        revision: plan.revision.0.clone(),
        digest: plan.digest.to_string(),
        plan_json: json_bytes(plan),
        changes: plan.changes() as u32,
        removals: plan.removals.len() as u32,
        destructive: plan.is_destructive(),
        deferred_modules: plan.deferred.iter().map(|d| d.module.clone()).collect(),
        error,
        approval_digest: plan.intent_digest().to_string(),
    }
}

fn local_rollback_to_proto(record: &LocalRollbackRecord) -> pb::LocalRollback {
    pb::LocalRollback {
        from_revision: record.from.0.clone(),
        to_revision: record.to.0.clone(),
        reason: record.reason.clone(),
        at: Some(timestamp(record.at)),
        modules: record.modules.clone(),
        evidence: record.evidence.iter().map(health_result_to_proto).collect(),
        succeeded: record.succeeded,
        report_id: record.report_id,
        rollback_error: record.rollback_error.clone().unwrap_or_default(),
        rollback_outcome_json: record
            .rollback_outcome
            .as_ref()
            .map(json_bytes)
            .unwrap_or_default(),
    }
}

/// The protobuf messages for a report (a drift pass is one message; every
/// other report is exactly one).
pub fn report_to_proto(report: &Report) -> pb::AgentMessage {
    use pb::agent_message::Msg;
    let msg = match report {
        Report::Hello(hello) => Msg::Hello(hello_to_proto(hello)),
        Report::Facts(facts) => Msg::Facts(pb::Facts {
            target: String::new(),
            json: json_bytes(&facts.tree),
            collected_at: Some(timestamp(chrono::Utc::now())),
        }),
        Report::Heartbeat {
            applied_revision,
            busy,
        } => Msg::Heartbeat(pb::Heartbeat {
            at: Some(timestamp(chrono::Utc::now())),
            applied_revision: applied_revision
                .as_ref()
                .map(|r| r.0.clone())
                .unwrap_or_default(),
            busy: *busy,
        }),
        Report::Plan(plan) => Msg::Plan(plan_result(plan, String::new())),
        Report::PlanFailed {
            revision,
            error,
            target,
        } => Msg::Plan(pb::PlanResult {
            revision: revision.0.clone(),
            error: error.clone(),
            target: target.clone().unwrap_or_default(),
            ..Default::default()
        }),
        Report::StalePlan {
            plan,
            approved_digest,
        } => Msg::Plan(plan_result(
            plan,
            format!(
                "stale plan: the approved plan was {approved_digest} but the host now plans {}",
                plan.digest
            ),
        )),
        Report::ApplyEvent {
            revision,
            plan_digest,
            at,
            event,
            action_id,
        } => Msg::Apply(pb::ApplyEvent {
            action_id: action_id.clone().unwrap_or_default(),
            ..apply_event_to_proto(revision, plan_digest, *at, event)
        }),
        Report::ActionResult(run) => {
            let outcome = &run.outcome;
            Msg::Action(pb::ActionResult {
                target: String::new(),
                workload: String::new(),
                action_id: run.action_id.clone(),
                module: run.module.clone(),
                action: run.action.clone(),
                revision: run.revision.0.clone(),
                succeeded: outcome.succeeded,
                duration: Some(prost_types::Duration {
                    seconds: (outcome.duration_ms / 1000) as i64,
                    nanos: ((outcome.duration_ms % 1000) * 1_000_000) as i32,
                }),
                summary: run.summary(),
                error: outcome.error.clone().unwrap_or_default(),
                error_detail: outcome.error_detail.as_ref().map(error_detail_to_proto),
                outcome_json: json_bytes(outcome),
                report_id: run.report_id,
                plan_digest: outcome.plan_digest.to_string(),
                changes: outcome.changes as u32,
                reboot: outcome.reboot.as_ref().map(reboot_to_proto),
            })
        }
        Report::ApplyResult {
            report_id,
            revision,
            outcome,
            applied_revision,
        } => Msg::Result(pb::ApplyResult {
            run_id: String::new(),
            local: None,
            target: String::new(),
            workload: String::new(),
            report_id: *report_id,
            needs_attention: needs_attention(outcome),
            cut: outcome.cut,
            revision: revision.0.clone(),
            plan_digest: outcome.plan_digest.to_string(),
            succeeded: outcome.succeeded,
            duration: Some(prost_types::Duration {
                seconds: (outcome.duration_ms / 1000) as i64,
                nanos: ((outcome.duration_ms % 1000) * 1_000_000) as i32,
            }),
            changes: outcome.changes as u32,
            removals: outcome.removals as u32,
            applied_revision: applied_revision
                .as_ref()
                .map(|r| r.0.clone())
                .unwrap_or_default(),
            failed_module: outcome.failed_module.clone().unwrap_or_default(),
            rolled_back_modules: outcome.rolled_back_modules.clone(),
            not_started_modules: outcome.not_started.clone(),
            error: outcome.error.clone().unwrap_or_default(),
            error_detail: outcome.error_detail.as_ref().map(error_detail_to_proto),
            outcome_json: json_bytes(outcome),
            stale_modules: outcome
                .module_results
                .iter()
                .filter(|m| m.stale)
                .map(|m| m.module.clone())
                .collect(),
            reboot: outcome.reboot.as_ref().map(reboot_to_proto),
            failed_checks: outcome
                .health
                .as_ref()
                .map(|h| {
                    h.failures(&[])
                        .map(|r| format!("{}/{}", r.module, r.check))
                        .collect()
                })
                .unwrap_or_default(),
        }),
        Report::Health {
            request_id,
            revision,
            report,
        } => Msg::Health(health_report_to_proto(
            request_id.as_deref(),
            revision.as_ref(),
            report,
        )),
        Report::Drift {
            revision,
            plan,
            repaired,
        } => Msg::Drift(pb::Drift {
            target: String::new(),
            workload: String::new(),
            revision: revision.0.clone(),
            plan_digest: plan
                .as_ref()
                .map(|p| p.digest.to_string())
                .unwrap_or_default(),
            changes: plan.as_ref().map(|p| p.changes() as u32).unwrap_or(0),
            removals: plan.as_ref().map(|p| p.removals.len() as u32).unwrap_or(0),
            repaired_units: repaired.clone(),
            plan_json: plan.as_ref().map(json_bytes).unwrap_or_default(),
        }),
        Report::LocalRollback(record) => Msg::Rollback(local_rollback_to_proto(record)),
        Report::Upgrade { version, outcome } => {
            let (outcome, error) = match outcome {
                UpgradeReport::Updated => (pb::UpgradeOutcome::Updated, String::new()),
                UpgradeReport::UpToDate => (pb::UpgradeOutcome::UpToDate, String::new()),
                UpgradeReport::Failed(e) => (pb::UpgradeOutcome::Failed, e.clone()),
            };
            Msg::Upgrade(pb::UpgradeResult {
                version: version.clone(),
                outcome: outcome as i32,
                error,
            })
        }
        Report::RebootFailed { boot_id, error } => Msg::RebootFailed(pb::RebootFailed {
            boot_id: boot_id.clone().unwrap_or_default(),
            error: error.clone(),
        }),
        Report::NodeOperation { op_id, result } => Msg::NodeOperation(pb::NodeOperationDone {
            op_id: op_id.clone(),
            result: result.as_ref().ok().map(node_reply_to_proto),
            error: result.as_ref().err().cloned().unwrap_or_default(),
        }),
        Report::TargetStatus {
            reachable,
            error,
            standing,
        } => Msg::TargetStatus(pb::TargetStatus {
            target: String::new(),
            reachable: *reachable,
            error: match reachable {
                true => standing.waiting.clone().or(standing.unread.clone()),
                false => error.clone(),
            }
            .unwrap_or_default(),
            at: Some(timestamp(chrono::Utc::now())),
            waiting: *reachable && standing.waiting.is_some(),
            needs_someone: false,
            machines: standing.machines.as_deref().map(machines_to_proto),
        }),
        Report::For {
            target,
            workload,
            report,
        } => {
            let mut inner = report_to_proto(report);
            if let Some(msg) = inner.msg.as_mut() {
                set_target(msg, target, workload.as_deref().unwrap_or_default());
            }
            return inner;
        }
        Report::OfRun { run, report } => {
            let mut inner = report_to_proto(report);
            match inner.msg.as_mut() {
                Some(Msg::Plan(m)) => m.run_id = run.clone(),
                Some(Msg::Result(m)) => m.run_id = run.clone(),
                _ => {}
            }
            return inner;
        }
        Report::Local { origin, report } => {
            let mut inner = report_to_proto(report);
            let local = Some(pb::LocalOrigin {
                run_id: origin.run_id.clone(),
                uid: origin.uid,
                user: origin.user.clone(),
                pid: origin.pid.unwrap_or_default(),
            });
            match inner.msg.as_mut() {
                Some(Msg::Apply(m)) => m.local = local,
                Some(Msg::Result(m)) => m.local = local,
                Some(Msg::Health(m)) => m.local = local,
                _ => {}
            }
            return inner;
        }
    };
    pb::AgentMessage { msg: Some(msg) }
}

/// Names the cluster `target` (and the `workload` placement, when the
/// report is scoped to one) on a report that carries them.
fn set_target(msg: &mut pb::agent_message::Msg, target: &str, workload: &str) {
    use pb::agent_message::Msg;
    let (t, w): (&mut String, Option<&mut String>) = match msg {
        Msg::Facts(m) => (&mut m.target, None),
        Msg::Plan(m) => (&mut m.target, Some(&mut m.workload)),
        Msg::Apply(m) => (&mut m.target, Some(&mut m.workload)),
        Msg::Result(m) => (&mut m.target, Some(&mut m.workload)),
        Msg::Health(m) => (&mut m.target, Some(&mut m.workload)),
        Msg::Drift(m) => (&mut m.target, Some(&mut m.workload)),
        Msg::Action(m) => (&mut m.target, Some(&mut m.workload)),
        Msg::TargetStatus(m) => (&mut m.target, None),
        _ => return,
    };
    *t = target.to_owned();
    if let Some(w) = w {
        *w = workload.to_owned();
    }
}

/// What the server said about applies from a host's own command line.
fn apply_policy(local_runs: Option<pb::LocalRuns>) -> ApplyPolicy {
    match local_runs {
        None => ApplyPolicy::Unknown,
        Some(l) if l.apply_off => ApplyPolicy::Off,
        Some(_) => ApplyPolicy::Allowed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use buckle_core::engine::{ApplyEvent, ApplyOutcome};
    use buckle_core::health::HealthScope;
    use rstest::rstest;

    #[rstest]
    #[case(HealthScope::Baseline)]
    #[case(HealthScope::Bake)]
    #[case(HealthScope::Rollout)]
    #[case(HealthScope::Drift)]
    #[case(HealthScope::Manual)]
    fn health_scopes_survive_the_wire(#[case] scope: HealthScope) {
        let message = pb::ServerMessage {
            msg: Some(pb::server_message::Msg::Health(pb::RunHealth {
                request_id: "r1".into(),
                scope: scope_to_proto(scope) as i32,
                ..Default::default()
            })),
        };
        match instruction_from_proto(message) {
            Some(Instruction::RunHealth {
                scope: got,
                until,
                traceparent,
                ..
            }) => {
                assert_eq!(got, scope);
                assert_eq!(until, None);
                assert_eq!(traceparent, None);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn an_empty_apply_digest_stays_bound() {
        let message = pb::ServerMessage {
            msg: Some(pb::server_message::Msg::Apply(pb::Apply {
                revision: "r".into(),
                ..Default::default()
            })),
        };
        match instruction_from_proto(message) {
            Some(Instruction::Apply { plan_digest, .. }) => {
                assert_eq!(plan_digest, Some(String::new()))
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn health_results_map_pass_fail_and_unknown() {
        let mk = |status| HealthResult {
            module: "m".into(),
            check: "c".into(),
            kind: "http".into(),
            required: true,
            status,
            at: chrono::Utc::now(),
            duration_ms: 5,
        };
        let pass = health_result_to_proto(&mk(HealthStatus::Pass));
        assert!(pass.passed && !pass.unknown);
        let fail = health_result_to_proto(&mk(HealthStatus::fail("down")));
        assert!(!fail.passed && !fail.unknown);
        assert_eq!(fail.reason, "down");
        let unknown = health_result_to_proto(&mk(HealthStatus::unknown("no curl")));
        assert!(!unknown.passed && unknown.unknown);
    }

    #[test]
    fn blocked_modules_without_failures_need_attention() {
        use buckle_core::engine::{ModuleOutcome, ModuleStatus};
        let plan = crate::testing::plan_with_changes(&RevisionId::new("r"), 1);
        let mut outcome = crate::testing::succeeded(&plan);
        assert!(!needs_attention(&outcome));
        outcome.succeeded = false;
        outcome.module_results = vec![ModuleOutcome {
            duration_ms: 1,
            error: Some("waiting on a lock".into()),
            ..ModuleOutcome::new("m", ModuleStatus::Blocked)
        }];
        let report = Report::ApplyResult {
            report_id: 1,
            revision: RevisionId::new("r"),
            outcome: outcome.clone(),
            applied_revision: None,
        };
        match report_to_proto(&report).msg {
            Some(pb::agent_message::Msg::Result(r)) => {
                assert!(r.needs_attention);
                assert!(!r.succeeded);
            }
            other => panic!("unexpected {other:?}"),
        }
        outcome.failed_module = Some("m".into());
        outcome.module_results[0].status = ModuleStatus::Failed;
        assert!(!needs_attention(&outcome), "a failure is a failure");
    }

    #[rstest]
    #[case::started(
        ApplyEvent::StepStarted { module: "m".into(), task_id: "t".into(), id: "file.copy[/x]".into(), kind: "file.copy".into() },
        "running",
        false
    )]
    #[case::finished(
        ApplyEvent::StepFinished { module: "m".into(), task_id: "t".into(), id: "file.copy[/x]".into(), kind: "file.copy".into(), changed: true, summary: "wrote".into() },
        "changed",
        false
    )]
    #[case::blocked(
        ApplyEvent::StepBlocked { module: "m".into(), task_id: "t".into(), id: "file.copy[/x]".into(), kind: "file.copy".into(), reason: "no tool".into() },
        "blocked",
        false
    )]
    #[case::failed(
        ApplyEvent::StepFailed {
            module: "m".into(), task_id: "t".into(), id: "file.copy[/x]".into(), kind: "file.copy".into(),
            error: "write failed".into(),
            error_detail: Some(buckle_core::error::ErrorReport::user("write failed").with_causes(["disk full"]).with_advice(["free space"])),
        },
        "failed",
        true
    )]
    fn step_events_carry_their_id_state_and_error_on_the_wire(
        #[case] event: ApplyEvent,
        #[case] state: &str,
        #[case] has_error: bool,
    ) {
        let wire = apply_event_to_proto(&RevisionId::new("r"), "d", chrono::Utc::now(), &event);
        assert_eq!(wire.module, "m");
        assert_eq!(wire.step_id, "file.copy[/x]");
        assert_eq!(wire.step_state, state);
        assert_eq!(wire.error.is_some(), has_error);
        if let Some(error) = wire.error {
            assert_eq!(error.kind, "user");
            assert_eq!(error.message, "write failed");
            assert_eq!(error.causes, vec!["disk full"]);
            assert_eq!(error.advice, vec!["free space"]);
        }
        let back: ApplyEvent = serde_json::from_slice(&wire.event_json).unwrap();
        assert_eq!(back.step(), event.step());
    }

    #[test]
    fn the_apply_result_carries_the_whole_outcome_and_its_run_error() {
        let plan = crate::testing::plan_with_changes(&RevisionId::new("r"), 400);
        let mut outcome = crate::testing::succeeded(&plan);
        outcome.succeeded = false;
        outcome.error_detail = Some(
            buckle_core::error::ErrorReport::system("state could not be saved")
                .with_advice(["check the disk"]),
        );
        let report = Report::ApplyResult {
            report_id: 1,
            revision: RevisionId::new("r"),
            outcome: outcome.clone(),
            applied_revision: None,
        };
        match report_to_proto(&report).msg {
            Some(pb::agent_message::Msg::Result(r)) => {
                let back: ApplyOutcome = serde_json::from_slice(&r.outcome_json).unwrap();
                assert_eq!(back.module_results.len(), outcome.module_results.len());
                let detail = r.error_detail.expect("the run error");
                assert_eq!(detail.kind, "system");
                assert_eq!(detail.advice, vec!["check the disk"]);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn module_plan_errors_travel_with_the_plan() {
        let mut plan = crate::testing::plan_with_changes(&RevisionId::new("r"), 1);
        plan.indeterminate = vec![
            buckle_core::plan::Indeterminate {
                module: "nomad".into(),
                reason: "var 'dc' is undefined".into(),
                plan_error: true,
                error_detail: None,
            },
            buckle_core::plan::Indeterminate {
                module: "docker".into(),
                reason: "facts missing".into(),
                plan_error: false,
                error_detail: None,
            },
        ];
        match report_to_proto(&Report::Plan(plan)).msg {
            Some(pb::agent_message::Msg::Plan(p)) => {
                assert_eq!(p.error, "", "the plan itself is valid");
                assert_eq!(
                    p.module_errors,
                    vec!["nomad: var 'dc' is undefined".to_string()]
                );
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn wire_secrets_never_debug_their_value() {
        let s = WireSecret {
            name: "db".into(),
            value: b"hunter2".to_vec(),
            fingerprint: "abcd".into(),
        };
        let shown = format!("{s:?}");
        assert!(shown.contains("db"));
        assert!(!shown.contains("hunter2"));
    }

    #[test]
    fn welcome_debug_hides_the_issued_token_and_secret_values() {
        let message = pb::ServerMessage {
            msg: Some(pb::server_message::Msg::Welcome(pb::Welcome {
                issued_token: "per-host-token-value".into(),
                secrets: Some(pb::SecretBundle {
                    secrets: vec![pb::SecretValue {
                        name: "db".into(),
                        value: b"hunter2".to_vec(),
                        fingerprint: "0a1b2c3d".into(),
                    }],
                }),
                ..Default::default()
            })),
        };
        let instruction = instruction_from_proto(message).expect("welcome");
        let shown = format!("{instruction:?}");
        assert!(!shown.contains("per-host-token-value"), "{shown}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(shown.contains("<redacted>"), "{shown}");
        assert!(shown.contains("0a1b2c3d"), "{shown}");
    }
}
