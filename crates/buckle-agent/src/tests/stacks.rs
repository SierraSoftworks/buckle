//! A stack's lane, with the OpenTofu `BUCKLE_TOFU` names (run
//! `scripts/opentofu.sh`); skipped without one.

use super::{Harness, Setup, assign, bundle_files, welcome};
use crate::tests::fake_server::ServerSession;
use buckle_proto::v1 as pb;
use pb::agent_message::Msg as AMsg;
use pb::server_message::Msg as SMsg;
use std::time::Duration;

const YAML: &str = "version: 3
secrets:
  state_key: { file: state_key }
fleet:
  targets:
    home: { driver: terraform, served_by: 'plugin.host == \"test-host\"' }
  state: { key: state_key }
";

/// `terraform_data.record` with the value `mail`, and what it says of it.
const RECORD: &str = r#"
resource "terraform_data" "record" { input = "mail" }
output "name" { value = terraform_data.record.output }
output "token" {
  value     = "hunter2"
  sensitive = true
}
"#;

struct Stack {
    harness: Harness,
    session: ServerSession,
}

impl Stack {
    /// An agent that was given each of `revisions` (its name and the stack's
    /// configuration); `None` when there is no OpenTofu to run them.
    async fn start(revisions: &[(&str, &str)]) -> Option<Self> {
        if std::env::var_os("BUCKLE_TOFU").is_none() {
            eprintln!("BUCKLE_TOFU is not set; skipping (run scripts/opentofu.sh)");
            return None;
        }
        let mut harness = Harness::start(Setup::default()).await;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let all = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(harness.dir.path(), all).expect("chmod");
        }
        let session = harness.sessions.accept().await;
        session.send(welcome(None, None)).await;
        let stack = Stack { harness, session };
        for (revision, tf) in revisions {
            stack.assign(revision, tf, false).await;
        }
        Some(stack)
    }

    async fn assign(&self, revision: &str, tf: &str, destroy: bool) {
        let bundle = bundle_files(&[
            ("buckle.yaml", YAML),
            ("terraform/dns/unit.yaml", ""),
            ("terraform/dns/main.tf", tf),
        ]);
        let digest = self.harness.fleet.add_revision(revision, bundle);
        let SMsg::Assign(mut assign) = assign(revision, &digest) else {
            unreachable!()
        };
        assign.target = "stack:dns".into();
        assign.destroy = destroy;
        assign.secrets = Some(pb::SecretBundle {
            secrets: vec![pb::SecretValue {
                name: "state_key".into(),
                value: b"a passphrase that is long enough".to_vec(),
                fingerprint: "0a1b2c3d".into(),
            }],
        });
        self.session.send(SMsg::Assign(assign)).await;
    }

    async fn plan(&mut self, revision: &str) -> pb::PlanResult {
        let plan = pb::RequestPlan {
            target: "stack:dns".into(),
            revision: revision.into(),
            ..Default::default()
        };
        self.session.send(SMsg::Plan(plan)).await;
        self.session.expect(super::plan_result).await
    }

    /// Asks for an apply, with the lock taken for it.
    async fn ask_apply(&mut self, revision: &str, digest: &str) {
        self.harness.fleet.hold_stack("run-1");
        let apply = pb::Apply {
            target: "stack:dns".into(),
            run_id: "run-1".into(),
            ..super::apply(revision, digest)
        };
        self.session.send(SMsg::Apply(apply)).await;
    }

    async fn apply(&mut self, revision: &str, digest: &str) -> pb::ApplyResult {
        self.ask_apply(revision, digest).await;
        self.session.expect(super::apply_result).await
    }

    fn outputs(&self) -> Vec<String> {
        let outputs = self.harness.fleet.stack().outputs;
        outputs.into_iter().map(|s| s.name).collect()
    }
}

#[tokio::test]
async fn a_stack_is_planned_applied_and_watched() {
    let Some(mut stack) = Stack::start(&[("r1", RECORD)]).await else {
        return;
    };
    let plan = stack.plan("r1").await;
    assert_eq!(
        (plan.error.as_str(), plan.target.as_str()),
        ("", "stack:dns")
    );
    assert!(plan.changes > 0);

    // Something else was approved: the runner says what it would do instead.
    stack.ask_apply("r1", "sha256:00").await;
    let stale = stack.session.expect(super::plan_result).await;
    assert_eq!(
        (stale.digest, stale.run_id.as_str()),
        (plan.digest.clone(), "run-1")
    );
    assert!(stack.harness.fleet.stack().states.is_empty());

    let result = stack.apply("r1", &plan.digest).await;
    assert!(result.succeeded, "{}", result.error);
    assert_eq!(
        (result.applied_revision.as_str(), result.target.as_str()),
        ("r1", "stack:dns")
    );
    // The server gives the lock back with the result, which therefore comes
    // after all that the run saved.
    assert_eq!(result.run_id, "run-1");
    assert!(!stack.harness.fleet.stack().states.is_empty());
    assert!(
        stack
            .outputs()
            .iter()
            .any(|n| n == "stacks.dns.outputs.token")
    );

    // Leased, which comes with its work, it is looked at without being asked.
    stack.assign("r1", RECORD, false).await;
    let lease = pb::Lease {
        units: Vec::new(),
        target: "stack:dns".into(),
        applied_revision: "r1".into(),
        watch: None,
        cluster: None,
        drift_in: Some(prost_types::Duration {
            seconds: 0,
            nanos: 1_000_000,
        }),
    };
    stack.session.send(SMsg::Lease(lease)).await;
    let drift = stack
        .session
        .expect(|m| match m {
            AMsg::Drift(d) => Some(d.clone()),
            _ => None,
        })
        .await;
    assert_eq!((drift.target.as_str(), drift.changes), ("stack:dns", 0));

    // A revision given to remove the stack removes what it made.
    stack.assign("r2", RECORD, true).await;
    let plan = stack.plan("r2").await;
    assert!(plan.destructive);
    let result = stack.apply("r2", &plan.digest).await;
    assert!(result.succeeded, "{}", result.error);
    assert_eq!(stack.outputs(), ["stacks.*"], "nothing sensitive is left");
}

#[tokio::test]
async fn a_stack_that_cannot_be_planned_says_why() {
    let Some(mut stack) = Stack::start(&[("r1", "resource \"nope\" {}\n")]).await else {
        return;
    };
    let plan = stack.plan("r1").await;
    // Not only that OpenTofu failed, but where and why.
    assert!(plan.error.contains("main.tf"), "{}", plan.error);
    assert_eq!(plan.target, "stack:dns");
    stack.ask_apply("r1", "sha256:00").await;
    let refused = stack.session.expect(super::plan_result).await;
    assert!(!refused.error.is_empty());
    assert_eq!(refused.run_id, "run-1", "the server gives its lock back");
}

/// Told to stop, by the server or because the agent does, a run ends without
/// losing what it made.
#[rstest::rstest]
#[case::by_the_server(false)]
#[case::with_the_agent(true)]
#[tokio::test]
async fn an_interrupted_stack_keeps_what_it_made(#[case] agent_stops: bool) {
    let slow = r#"
resource "terraform_data" "first" {}
resource "terraform_data" "slow" {
  depends_on = [terraform_data.first]
  provisioner "local-exec" { command = "echo under way; sleep 2" }
}
resource "terraform_data" "never" { depends_on = [terraform_data.slow] }
"#;
    let Some(mut stack) = Stack::start(&[("r1", slow)]).await else {
        return;
    };
    let plan = stack.plan("r1").await;
    stack.ask_apply("r1", &plan.digest).await;
    stack
        .session
        .expect(|m| match m {
            AMsg::Apply(e) => String::from_utf8_lossy(&e.event_json)
                .contains("under way")
                .then_some(()),
            _ => None,
        })
        .await;
    if agent_stops {
        stack.harness.shutdown.cancel();
        let stopped = tokio::time::timeout(Duration::from_secs(60), stack.harness.join());
        stopped.await.expect("in time").expect("cleanly");
    } else {
        let interrupt = pb::Interrupt {
            target: "stack:dns".into(),
            reason: "aborted".into(),
        };
        stack.session.send(SMsg::Interrupt(interrupt)).await;
        let result = stack.session.expect(super::apply_result).await;
        assert!(!result.succeeded && !result.error.is_empty());
    }
    let kept = stack.harness.fleet.stack();
    assert!(!kept.states.is_empty());
    assert!(kept.outputs.is_empty(), "it did not get to its outputs");
}

/// An agent that is killed in the middle of an apply leaves a state the server
/// does not have, and nobody who says how it went.
#[tokio::test(start_paused = true)]
async fn the_next_agent_ends_an_apply_that_was_cut_short() {
    const STATE: &[u8] = br#"{"serial": 1, "lineage": "a", "encrypted_data": "x"}"#;
    let prepare = |dir: &std::path::Path| {
        let run = dir.join("stacks/run-9");
        std::fs::create_dir_all(&run).expect("mkdir");
        let record = r#"{"run":{"stack":"dns","target":"home","revision":"r1","run_id":"run-9"},"version":0}"#;
        std::fs::write(run.join("run.json"), record).expect("write");
        std::fs::write(run.join("00000001.tfstate"), STATE).expect("write");
    };
    let mut harness = Harness::start(Setup {
        prepare: Some(Box::new(prepare)),
        ..Default::default()
    })
    .await;
    harness.fleet.hold_stack("run-9");
    let mut session = harness.sessions.accept().await;
    assert_eq!(session.hello.unreported_local_runs, ["run-9"]);
    session.send(welcome(None, None)).await;
    let result = session.expect(super::apply_result).await;
    assert_eq!(
        (
            result.run_id.as_str(),
            result.target.as_str(),
            result.succeeded
        ),
        ("run-9", "stack:dns", false)
    );
    assert!(result.error.contains("dns"), "{}", result.error);
    assert_eq!(harness.fleet.stack().states, [STATE]);
}
