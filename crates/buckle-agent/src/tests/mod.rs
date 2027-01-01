//! Behavioural tests of the agent against an in-process fake server.
//!
//! Most scenarios run the real gRPC transport over in-memory pipes with tokio
//! time paused, so heartbeats, drift intervals, bake windows, backoff and the
//! local rollback watchdog run in virtual time; enrolment runs over a real
//! localhost TCP port.

pub(crate) mod fake_server;
mod hardening;
mod lanes;
#[cfg(unix)]
mod local;
mod reboot;
mod scenarios;
mod stacks;

use crate::config::AgentConfig;
use crate::session::{Agent, AgentOptions};
use crate::store::Store;
use crate::testing::{FakeHost, FakeUpdater};
use crate::transport::Transport;
use crate::transport::grpc::GrpcTransport;
use buckle_proto::v1 as pb;
use fake_server::{FakeFleet, Sessions};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// A minimal buckle.yaml with the rollout policy the watchdog reads.
pub const FLEET_YAML: &str = "version: 3\nrollout:\n  settle: 2m\n  local_rollback: { enabled: true, after: 5m, on_health: true }\n";

/// A revision bundle with `yaml` as its buckle.yaml, and the unit that the
/// fake host's plans change, put back unasked when it drifts.
pub fn bundle(yaml: &str) -> Vec<u8> {
    bundle_files(&[
        ("buckle.yaml", yaml),
        ("host/m/unit.yaml", "drift: { approval: auto }\n"),
    ])
}

pub struct Harness {
    pub fleet: FakeFleet,
    pub sessions: Sessions,
    pub runner: Arc<FakeHost>,
    pub updater: Arc<FakeUpdater>,
    pub dir: tempfile::TempDir,
    pub shutdown: CancellationToken,
    pub handle: Option<JoinHandle<buckle_core::Result<i32>>>,
}

/// Prepares the state directory before the agent starts.
pub type Prepare = Box<dyn FnOnce(&Path)>;

pub struct Setup {
    pub yaml: String,
    pub runner: Arc<FakeHost>,
    pub tcp: bool,
    /// Prepares the state directory before the agent starts.
    pub prepare: Option<Prepare>,
    /// Builds a host to use instead of `runner`, given the state
    /// directory (`runner` is then only reachable if the wrapper delegates).
    pub custom_runner: Option<HostFactory>,
    /// The Nomad cluster targets reach (else none is reachable).
    pub cluster: Option<buckle_nomad::testing::FakeNomad>,
    /// The Kubernetes cluster targets reach (else none is reachable).
    pub kube: Option<buckle_kube::testing::FakeKube>,
    /// Serve local runs on [`Harness::socket`].
    pub local_socket: bool,
}

/// Reaches every cluster target through one in-memory Nomad or Kubernetes.
struct FakeCluster {
    nomad: Option<buckle_nomad::testing::FakeNomad>,
    kube: Option<buckle_kube::testing::FakeKube>,
}

impl crate::cluster::Connect for FakeCluster {
    fn nomad(
        &self,
        _target: &str,
        _spec: &crate::cluster::TargetSpec,
    ) -> buckle_core::Result<buckle_nomad::Nomad> {
        self.nomad
            .as_ref()
            .map(|n| n.client())
            .ok_or_else(|| buckle_core::error::system("no Nomad cluster in this test", &[]))
    }
    fn kubernetes(
        &self,
        _target: &str,
        _spec: &crate::cluster::TargetSpec,
    ) -> buckle_core::Result<buckle_kube::Kube> {
        self.kube
            .as_ref()
            .map(|k| k.client())
            .ok_or_else(|| buckle_core::error::system("no Kubernetes cluster in this test", &[]))
    }
}

/// A revision bundle of `files` (`buckle.yaml` among them).
pub fn bundle_files(files: &[(&str, &str)]) -> Vec<u8> {
    let dir = tempfile::tempdir().expect("tempdir");
    for (path, content) in files {
        let p = dir.path().join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, content).expect("write");
    }
    crate::bundle::pack_dir(dir.path()).expect("pack")
}

/// Builds a host for a state directory.
pub type HostFactory = Box<dyn FnOnce(&Path) -> Arc<dyn crate::driver::host::Host>>;

impl Default for Setup {
    fn default() -> Self {
        Self {
            yaml: String::new(),
            runner: FakeHost::new(),
            tcp: false,
            prepare: None,
            custom_runner: None,
            cluster: None,
            kube: None,
            local_socket: false,
        }
    }
}

impl Harness {
    pub async fn start(setup: Setup) -> Self {
        let (fleet, sessions) = FakeFleet::new();
        let dir = tempfile::tempdir().expect("tempdir");
        let state_dir = dir.path().join("state");
        if let Some(prepare) = setup.prepare {
            prepare(&state_dir);
        }
        let server = if setup.tcp {
            fleet.serve_tcp().await
        } else {
            "http://fake.buckle".to_owned()
        };
        let yaml = format!(
            "server: {server}\nhost_id: test-host\nstate_dir: {}\ntls: {{ insecure_plaintext: true }}\nlabels: {{ role: worker }}\n{}",
            state_dir.display(),
            setup.yaml
        );
        let config: AgentConfig = serde_yaml::from_str(&yaml).expect("config");
        let transport: Arc<dyn Transport> = if setup.tcp {
            Arc::new(GrpcTransport::new(&config).expect("transport"))
        } else {
            Arc::new(GrpcTransport::from_channel(
                fleet.in_memory_channel(),
                Store::new(&state_dir),
                config.bootstrap_token.clone(),
            ))
        };
        let updater = Arc::new(FakeUpdater::default());
        let options = AgentOptions {
            agent_version: "2.0.0-test".into(),
            backoff_jitter: false,
            ..Default::default()
        };
        let runner: Arc<dyn crate::driver::host::Host> = match setup.custom_runner {
            Some(build) => build(&state_dir),
            None => setup.runner.clone(),
        };
        let mut agent =
            Agent::new(config, transport, runner, updater.clone(), options).expect("agent");
        if setup.cluster.is_some() || setup.kube.is_some() {
            agent = agent.with_cluster_connect(Arc::new(FakeCluster {
                nomad: setup.cluster,
                kube: setup.kube,
            }));
        }
        if setup.local_socket {
            agent = agent.with_local_socket(dir.path().join("agent.sock"), None);
        }
        let shutdown = CancellationToken::new();
        let handle = tokio::spawn(agent.run(shutdown.clone()));
        Self {
            fleet,
            sessions,
            runner: setup.runner,
            updater,
            dir,
            shutdown,
            handle: Some(handle),
        }
    }

    pub fn state_dir(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    /// Where the agent serves local runs (with [`Setup::local_socket`]).
    #[cfg(unix)]
    pub fn socket(&self) -> PathBuf {
        self.dir.path().join("agent.sock")
    }

    pub async fn stop(mut self) -> buckle_core::Result<i32> {
        self.shutdown.cancel();
        self.join().await
    }

    pub async fn join(&mut self) -> buckle_core::Result<i32> {
        let handle = self.handle.take().expect("running");
        tokio::time::timeout(fake_server::WAIT, handle)
            .await
            .expect("the agent stopped")
            .expect("the agent did not panic")
    }
}

pub fn welcome(stable: Option<&str>, issued_token: Option<&str>) -> pb::server_message::Msg {
    pb::server_message::Msg::Welcome(pb::Welcome {
        server_version: "2.0.0".into(),
        session_id: "s1".into(),
        stable_revision: stable.unwrap_or_default().into(),
        issued_token: issued_token.unwrap_or_default().into(),
        status: "active".into(),
        local_runs: Some(pb::LocalRuns::default()),
        ..Default::default()
    })
}

pub fn assign(revision: &str, tree_digest: &str) -> pb::server_message::Msg {
    pb::server_message::Msg::Assign(pb::Assign {
        revision: revision.into(),
        tree_digest: tree_digest.into(),
        ..Default::default()
    })
}

pub fn request_plan(revision: &str) -> pb::server_message::Msg {
    pb::server_message::Msg::Plan(pb::RequestPlan {
        target: String::new(),
        workload: String::new(),
        revision: revision.into(),
        select: String::new(),
    })
}

pub fn apply(revision: &str, digest: &str) -> pb::Apply {
    pb::Apply {
        revision: revision.into(),
        plan_digest: digest.into(),
        ..Default::default()
    }
}

pub fn plan_result(msg: &pb::agent_message::Msg) -> Option<pb::PlanResult> {
    match msg {
        pb::agent_message::Msg::Plan(p) => Some(p.clone()),
        _ => None,
    }
}

pub fn apply_result(msg: &pb::agent_message::Msg) -> Option<pb::ApplyResult> {
    match msg {
        pb::agent_message::Msg::Result(r) => Some(r.clone()),
        _ => None,
    }
}

pub fn health_report(msg: &pb::agent_message::Msg) -> Option<pb::HealthReport> {
    match msg {
        pb::agent_message::Msg::Health(h) => Some(h.clone()),
        _ => None,
    }
}
