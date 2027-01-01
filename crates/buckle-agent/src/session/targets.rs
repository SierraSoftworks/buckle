//! Work for the cluster targets this host executes for: the session's side
//! of [`crate::cluster`]. Each instruction follows a targeted Assign naming
//! its revision; every report names the target, and the workload placement
//! when the instruction was scoped to one (plans, applies and checks then
//! concern that workload alone).

use super::Shared;
use super::work::{About, Ready, Sampling};
use crate::cluster::{Assignment, ClusterDriver, Job, TargetSpec};
use crate::driver::{Act, Approval, Cx};
use crate::transport::grpc::set_parent_from_traceparent;
use crate::transport::{Instruction, WireCluster, WireSecret};
use buckle_core::model::ClusterKind;
use buckle_core::plan::RevisionId;
use buckle_core::secrets::InstallKey;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

impl Shared {
    /// Runs a targeted instruction. Returns the revision an Apply or
    /// Rollback left applied on the cluster, when it succeeded.
    pub(super) async fn target_op(
        &self,
        target: String,
        instruction: Instruction,
    ) -> Option<RevisionId> {
        let workload = instruction.workload().map(str::to_owned);
        let about = About {
            target: target.clone(),
            unit: workload.clone(),
        };
        match instruction {
            Instruction::Assign {
                revision,
                secrets,
                tree_digest,
                cluster,
                ..
            } => {
                self.target_assign(target, revision, secrets, tree_digest, cluster)
                    .await;
                None
            }
            Instruction::RequestPlan { revision, .. } => {
                let span = tracing::info_span!(
                    "agent.plan",
                    buckle.host = %self.host_id,
                    buckle.target = %target,
                    buckle.workload = workload.as_deref().unwrap_or(""),
                    buckle.revision = %revision.0,
                );
                async {
                    let ready = self.cluster_job(&about, &revision).await;
                    let cancel = CancellationToken::new();
                    self.plan_with(&about, revision, ready, cancel).await;
                }
                .instrument(span)
                .await;
                None
            }
            Instruction::Apply {
                revision,
                plan_digest,
                approval_digest,
                rollout_id,
                phase,
                traceparent,
                run,
                ..
            } => {
                let span = tracing::info_span!(
                    "agent.apply",
                    buckle.host = %self.host_id,
                    buckle.target = %target,
                    buckle.workload = workload.as_deref().unwrap_or(""),
                    buckle.revision = %revision.0,
                    buckle.rollout = rollout_id.as_deref().unwrap_or(""),
                    buckle.phase = phase.as_deref().unwrap_or(""),
                );
                set_parent_from_traceparent(&span, traceparent.as_deref());
                let approval = Approval {
                    intent: approval_digest,
                    plan: plan_digest,
                };
                let cx = Cx::apply(run, rollout_id, CancellationToken::new());
                self.apply_cluster(&about, revision, approval, cx)
                    .instrument(span)
                    .await
            }
            Instruction::Rollback {
                revision,
                reason,
                rollout_id,
                run,
                traceparent,
                ..
            } => {
                let span = tracing::info_span!(
                    "agent.apply",
                    buckle.host = %self.host_id,
                    buckle.target = %target,
                    buckle.revision = %revision.0,
                    buckle.rollout = rollout_id.as_deref().unwrap_or(""),
                    rollback = true
                );
                set_parent_from_traceparent(&span, traceparent.as_deref());
                tracing::warn!(%target, workload = workload.as_deref().unwrap_or(""), revision = %revision.short(), %reason, "rolling a cluster back on the server's instruction");
                let cx = Cx::apply(run, rollout_id, CancellationToken::new());
                self.apply_cluster(&about, revision, Approval::default(), cx)
                    .instrument(span)
                    .await
            }
            Instruction::RunHealth {
                request_id,
                scope,
                modules,
                until,
                traceparent,
                revision,
                ..
            } => {
                let span = tracing::info_span!(
                    "agent.health",
                    buckle.host = %self.host_id,
                    buckle.target = %target,
                    scope = ?scope,
                    request = %request_id
                );
                set_parent_from_traceparent(&span, traceparent.as_deref());
                let sampling = Sampling {
                    request_id,
                    scope,
                    units: modules,
                    until,
                    revision,
                };
                let ready = async |revision: &RevisionId| self.cluster_job(&about, revision).await;
                self.check_with(&about, sampling, ready)
                    .instrument(span)
                    .await;
                None
            }
            Instruction::RunAction {
                action_id,
                module,
                action,
                revision,
                traceparent,
                instances,
                ..
            } => {
                let span = tracing::info_span!(
                    "agent.action",
                    buckle.host = %self.host_id,
                    buckle.target = %target,
                    buckle.revision = %revision.0,
                    buckle.module = %module,
                    buckle.action = %action,
                    buckle.action_id = %action_id,
                );
                set_parent_from_traceparent(&span, traceparent.as_deref());
                async {
                    let ready = self.cluster_job(&about, &revision).await;
                    let act = Act {
                        unit: &module,
                        action: &action,
                        instances,
                    };
                    self.act_with(&about, revision, ready, action_id, act).await;
                }
                .instrument(span)
                .await;
                None
            }
            other => {
                tracing::debug!(%target, instruction = ?std::mem::discriminant(&other), "nothing to do for a cluster target");
                None
            }
        }
    }

    async fn target_assign(
        &self,
        target: String,
        revision: RevisionId,
        secrets: Vec<WireSecret>,
        tree_digest: Option<String>,
        cluster: Option<WireCluster>,
    ) {
        let assigned = async {
            let cluster = cluster.ok_or_else(|| {
                buckle_core::error::system(
                    format!("The server assigned {target} without describing the cluster."),
                    &["Upgrade the Buckle server to match this agent."],
                )
            })?;
            let spec = target_spec(&cluster)?;
            let rev = self
                .ensure_revision(&revision, tree_digest.as_deref())
                .await?;
            let secrets = Arc::new(super::import_secrets(&secrets, &self.install_key));
            let mut data = self.data.lock().await;
            data.assignments.insert(Assignment {
                target: target.clone(),
                spec: Arc::new(spec),
                revision: rev,
                secrets,
            });
            Ok::<_, buckle_core::Error>(())
        }
        .await;
        match assigned {
            Ok(()) => {
                tracing::info!(%target, revision = %revision.short(), "cluster revision assigned")
            }
            Err(err) => {
                tracing::error!(%target, revision = %revision.short(), error = %err.description(), "could not take on the cluster's revision");
                self.plan_failed(&About::target(target), revision, &err, None)
                    .await;
            }
        }
    }

    async fn assignment(
        &self,
        target: &str,
        revision: &RevisionId,
    ) -> buckle_core::Result<Assignment> {
        self.data
            .lock()
            .await
            .assignments
            .get(target, revision)
            .cloned()
            .ok_or_else(|| {
                buckle_core::error::system(
                    format!(
                        "This agent holds no assignment of {} for {target}.",
                        revision.short()
                    ),
                    &["The server sends one before each request; it re-sends both after a reconnect."],
                )
            })
    }

    /// What the driver's calls about `about` at `revision` take.
    async fn cluster_job(&self, about: &About, revision: &RevisionId) -> Ready<dyn ClusterDriver> {
        let assignment = self.assignment(&about.target, revision).await?;
        let driver = self.clusters.of(assignment.spec.kind).clone();
        let job = Job {
            assignment,
            unit: about.unit.clone(),
        };
        Ok((driver, job))
    }

    async fn apply_cluster(
        &self,
        about: &About,
        revision: RevisionId,
        approval: Approval,
        cx: Cx,
    ) -> Option<RevisionId> {
        let ready = self.cluster_job(about, &revision).await;
        self.apply_with(about, revision, ready, approval, cx).await
    }
}

/// The cluster as the server described it.
pub(super) fn target_spec(cluster: &WireCluster) -> buckle_core::Result<TargetSpec> {
    let kind: ClusterKind = cluster.kind.parse().map_err(|e: String| {
        buckle_core::error::system(e, &["Upgrade this agent to match the server."])
    })?;
    if let ClusterKind::Outside(_) = kind {
        return Err(buckle_core::error::user(
            format!("This agent has no {kind} driver."),
            &["Let the plugin that has it serve the target (`served_by` in buckle.yaml)."],
        ));
    }
    let identity = buckle_core::model::ClusterIdentity::parse(&cluster.identity)
        .map_err(|e| buckle_core::error::system(e, &["Upgrade this agent to match the server."]))?;
    let fingerprints = InstallKey::from_slice(&cluster.fingerprint_key).ok_or_else(|| {
        buckle_core::error::system(
            "The server sent no fingerprint key for the cluster.",
            &["Upgrade the Buckle server to match this agent."],
        )
    })?;
    Ok(TargetSpec {
        kind,
        api: (!cluster.api.is_empty()).then(|| cluster.api.clone()),
        identity,
        labels: cluster.labels.clone(),
        fingerprints: Arc::new(fingerprints),
        bounds: buckle_core::model::Bounds {
            namespaces: cluster.namespaces.clone(),
            excluded: cluster.excluded_namespaces.clone(),
        },
        paused: cluster.paused_workloads.iter().cloned().collect(),
    })
}
