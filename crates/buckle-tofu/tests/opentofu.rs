//! Whole runs against a real OpenTofu, fetched by `scripts/opentofu.sh` (CI
//! runs them on the x64 Linux job).
//!
//! Skipped unless `BUCKLE_TOFU` is the path of an OpenTofu binary. The
//! stacks use only what OpenTofu has built in, so no provider is fetched.

use async_trait::async_trait;
use buckle_core::engine::loader::load_dir;
use buckle_core::engine::{ApplyEvent, Revision, StepState};
use buckle_core::plan::{Diff, Planned as StepPlan, RevisionId};
use buckle_core::secrets::sinks::{ApiSink, Sink};
use buckle_core::secrets::{InstallKey, Secret, SecretStore};
use buckle_core::stacks::StackOutput;
use buckle_tofu::{Applied, Planned, Session, Settings, StateStore, Tofu};
use serde_json::json;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const TOKEN: &str = "cf-t0ken-value";

macro_rules! tofu_or_skip {
    () => {
        match std::env::var_os("BUCKLE_TOFU") {
            Some(path) => Tofu::at(Path::new(&path)).await.unwrap(),
            None => {
                eprintln!("BUCKLE_TOFU is not set; skipping (run scripts/opentofu.sh)");
                return;
            }
        }
    };
}

/// Keeps every state in memory, as OpenTofu sent it.
#[derive(Default)]
struct Memory {
    states: Mutex<Vec<Vec<u8>>>,
}

#[async_trait]
impl StateStore for Memory {
    async fn read(&self) -> buckle_core::Result<Option<Vec<u8>>> {
        Ok(self.states.lock().unwrap().last().cloned())
    }

    async fn write(&self, state: Vec<u8>) -> buckle_core::Result<()> {
        self.states.lock().unwrap().push(state);
        Ok(())
    }
}

/// One stack, `site`, and its state across runs.
struct Fixture {
    tofu: Tofu,
    state: Arc<Memory>,
    base: tempfile::TempDir,
    cancel: CancellationToken,
}

impl Fixture {
    fn new(tofu: Tofu) -> Self {
        let base = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let everyone = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(base.path(), everyone).unwrap();
        }
        Self {
            tofu,
            state: Default::default(),
            base,
            cancel: CancellationToken::new(),
        }
    }

    fn settings(&self) -> Settings {
        let key = InstallKey::from_bytes([3; 32]);
        let mut secrets = SecretStore::new();
        secrets.insert(Secret::new("CF", TOKEN.into(), &key));
        Settings {
            tofu: self.tofu.clone(),
            secrets: Arc::new(secrets),
            state_key: Secret::new("STATE", "a ${long} pass$${phrase} \"x\"".into(), &key),
            state: self.state.clone(),
            base: self.base.path().to_owned(),
            cancel: self.cancel.clone(),
        }
    }

    /// A run of the stack with these files and `vars`.
    async fn open(&self, tf: &str, vars: &str) -> buckle_core::Result<Session> {
        let revision = revision(tf, vars);
        let stack = revision.0.stack("site").unwrap();
        let settings = self.settings();
        let inputs = stack.inputs(&revision.0, settings.secrets.clone())?;
        Session::open(settings, stack, RevisionId::new("test"), &inputs).await
    }

    async fn run(&self, tf: &str, vars: &str) -> (Planned, Applied, Vec<ApplyEvent>) {
        let session = self.open(tf, vars).await.unwrap();
        let planned = session.plan(false).await.unwrap();
        let (applied, events) = apply(&session, &planned).await;
        (planned, applied, events)
    }

    fn states(&self) -> usize {
        self.state.states.lock().unwrap().len()
    }
}

fn revision(tf: &str, vars: &str) -> (Revision, tempfile::TempDir) {
    let repo = tempfile::tempdir().unwrap();
    let files = [
        (
            "buckle.yaml",
            "version: 3\nfleet:\n  targets:\n    home: { driver: terraform, served_by: 'plugin.host == \"pi\"' }\n  state: { key: STATE }\nsecrets: { CF: { env: CF }, STATE: { env: STATE } }\n".to_owned(),
        ),
        (
            "terraform/site/unit.yaml",
            format!("vars: {vars}\nspec:\n  env: {{ CLOUDFLARE_API_TOKEN: '{{{{ secrets.CF }}}}' }}\n"),
        ),
        ("terraform/site/main.tf", tf.to_owned()),
        (
            "terraform/_shared/echo/main.tf",
            "variable \"x\" {}\nresource \"terraform_data\" \"echo\" {\n  input = var.x\n}\n".to_owned(),
        ),
    ];
    for (path, content) in files {
        let path = repo.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
    (
        load_dir(repo.path(), RevisionId::new("test")).unwrap(),
        repo,
    )
}

async fn apply(session: &Session, planned: &Planned) -> (Applied, Vec<ApplyEvent>) {
    let (send, mut receive) = mpsc::channel(4);
    let collect = async {
        let mut events = Vec::new();
        while let Some(event) = receive.recv().await {
            events.push(event);
        }
        events
    };
    let run = async move { session.apply(planned, &send).await };
    tokio::join!(run, collect)
}

fn diff<'a>(planned: &'a Planned, key: &str) -> &'a Diff {
    let steps = &planned.plan.modules[0].steps;
    let step = steps
        .iter()
        .find(|s| s.resource.key == key)
        .unwrap_or_else(|| panic!("no step {key} in {steps:#?}"));
    match &step.planned {
        StepPlan::Change { diff } => diff,
        other => panic!("{key}: {other:?}"),
    }
}

const STACK: &str = r#"
variable "names" { type = list(string) }
variable "token" { sensitive = true }
module "echo" {
  source = "../_shared/echo"
  x      = var.names
}
resource "terraform_data" "fixed" {
  input            = "x"
  triggers_replace = var.names[0]
}
resource "terraform_data" "secret" { input = var.token }
resource "terraform_data" "each" {
  for_each = toset(var.names)
  input    = each.key
}
output "names" { value = module.echo.x }
output "token" {
  value     = var.token
  sensitive = true
}
"#;

fn stack() -> String {
    // The shared module publishes nothing, so the output reads the variable.
    STACK.replace("module.echo.x", "var.names")
}

#[tokio::test]
async fn a_stack_is_planned_applied_and_left_alone() {
    let fixture = Fixture::new(tofu_or_skip!());
    let vars = |names: &str| format!("{{ names: {names}, token: '{{{{ secrets.CF }}}}' }}");

    let (planned, applied, events) = fixture.run(&stack(), &vars("[a, b]")).await;
    assert!(applied.error.is_none(), "{:?}", applied.error);
    assert!(matches!(
        diff(&planned, "module.echo.terraform_data.echo"),
        Diff::Create { .. }
    ));
    assert!(
        applied
            .outcome
            .steps
            .iter()
            .all(|s| s.state == StepState::Changed)
    );
    let count = |f: fn(&ApplyEvent) -> bool| events.iter().filter(|e| f(e)).count();
    let steps = applied.outcome.steps.len();
    assert_eq!(
        count(|e| matches!(e, ApplyEvent::StepFinished { .. })),
        steps
    );
    let resources = applied.resources.unwrap();
    assert!(resources.contains(&"module.echo.terraform_data.echo".to_owned()));
    let published = applied.outputs.unwrap();
    let outputs = published.outputs().stack("site").unwrap();
    assert_eq!(outputs["names"], StackOutput::Value(json!(["a", "b"])));
    assert_eq!(outputs["token"], StackOutput::Sensitive);
    assert_eq!(
        published.iter().next().unwrap().reveal(ApiSink.witness()),
        TOKEN,
        "a reader gets the value"
    );
    let shown = format!("{planned:?} {events:?} {:?}", applied.outcome);
    assert!(!shown.contains(TOKEN), "{shown}");

    // The same inputs again change nothing.
    let again = fixture.open(&stack(), &vars("[a, b]")).await.unwrap();
    let again = again.plan(false).await.unwrap();
    assert_eq!(again.changes(), 0, "{again:?}");

    // Other inputs update, replace and delete.
    let (planned, applied, _) = fixture.run(&stack(), &vars("[c, b]")).await;
    assert!(matches!(
        diff(&planned, "module.echo.terraform_data.echo"),
        Diff::Update { unified: Some(text), .. } if text.get().contains("+  \"c\"")
    ));
    assert!(matches!(
        diff(&planned, "terraform_data.fixed"),
        Diff::Replace { summary, .. } if summary.contains("triggers_replace")
    ));
    assert!(matches!(
        diff(&planned, "terraform_data.each[\"a\"]"),
        Diff::Delete { .. }
    ));
    assert!(applied.error.is_none(), "{:?}", applied.error);
}

#[tokio::test]
async fn state_is_saved_encrypted_and_can_be_moved() {
    let fixture = Fixture::new(tofu_or_skip!());
    let tf = "resource \"terraform_data\" \"x\" {\n  input = \"in the clear\"\n}\n";
    let (_, applied, _) = fixture.run(tf, "{}").await;
    assert!(applied.error.is_none(), "{:?}", applied.error);
    for state in fixture.state.states.lock().unwrap().iter() {
        let text = String::from_utf8(state.clone()).unwrap();
        assert!(!text.contains("in the clear") && text.contains("encrypted_data"));
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(json["serial"].is_u64() && json["lineage"].is_string());
    }
    let session = Session::state_only(fixture.settings()).await.unwrap();
    let state = session.pull().await.unwrap();
    let state = state.expose(ApiSink.witness());
    assert!(state.contains("in the clear"));

    // Another stack takes the state over, and finds its resource there.
    let other = Fixture::new(fixture.tofu.clone());
    let session = Session::state_only(other.settings()).await.unwrap();
    session.push(state.as_bytes()).await.unwrap();
    let planned = other
        .open(tf, "{}")
        .await
        .unwrap()
        .plan(false)
        .await
        .unwrap();
    assert_eq!(planned.changes(), 0, "{planned:?}");
}

#[tokio::test]
async fn a_failed_resource_says_why_and_the_rest_is_kept() {
    let fixture = Fixture::new(tofu_or_skip!());
    let tf = r#"
resource "terraform_data" "good" {}
resource "terraform_data" "bad" {
  depends_on = [terraform_data.good]
  provisioner "local-exec" { command = "echo trying; exit 3" }
}
resource "terraform_data" "after" { depends_on = [terraform_data.bad] }
"#;
    let (_, applied, events) = fixture.run(tf, "{}").await;
    let error = applied.error.expect("the apply fails").description();
    assert!(error.contains("terraform_data.bad"), "{error}");
    assert!(applied.outputs.is_none());
    let states: Vec<_> = ["good", "bad", "after"]
        .map(|name| {
            let id = format!("terraform_data[terraform_data.{name}]");
            let step = applied.outcome.steps.iter().find(|s| s.id == id);
            step.unwrap().state
        })
        .into();
    assert_eq!(
        states,
        [StepState::Changed, StepState::Failed, StepState::NotRun]
    );
    assert!(events.iter().any(
        |e| matches!(e, ApplyEvent::StepProgress { message, .. } if message.contains("trying"))
    ));
    assert!(fixture.states() > 0);
}

#[tokio::test]
async fn an_interrupted_apply_saves_its_state() {
    let fixture = Fixture::new(tofu_or_skip!());
    let tf = r#"
resource "terraform_data" "first" {}
resource "terraform_data" "slow" {
  depends_on = [terraform_data.first]
  provisioner "local-exec" { command = "echo started; sleep 2" }
}
resource "terraform_data" "never" { depends_on = [terraform_data.slow] }
"#;
    let session = fixture.open(tf, "{}").await.unwrap();
    let planned = session.plan(false).await.unwrap();
    let (send, mut receive) = mpsc::channel(4);
    let cancel = fixture.cancel.clone();
    let watch = async move {
        while let Some(event) = receive.recv().await {
            if matches!(&event, ApplyEvent::StepProgress { message, .. } if message.contains("started"))
            {
                cancel.cancel();
            }
        }
    };
    let run = async {
        let applied = session.apply(&planned, &send).await;
        drop(send);
        applied
    };
    let (applied, ()) =
        tokio::time::timeout(Duration::from_secs(60), async { tokio::join!(run, watch) })
            .await
            .unwrap();
    assert!(applied.error.is_some());
    let never = applied
        .outcome
        .steps
        .iter()
        .find(|s| s.id.contains("never"));
    assert_eq!(never.unwrap().state, StepState::NotRun);
    drop(session);
    let left = std::fs::read_dir(fixture.base.path()).unwrap().count();
    assert_eq!(left, 0, "the run's directory is gone");

    // The next run starts from what was made.
    let next = Fixture {
        cancel: CancellationToken::new(),
        ..fixture
    };
    let planned = next
        .open(tf, "{}")
        .await
        .unwrap()
        .plan(false)
        .await
        .unwrap();
    let first = planned.plan.modules[0]
        .steps
        .iter()
        .find(|s| s.resource.key == "terraform_data.first");
    assert_eq!(first.unwrap().planned, StepPlan::NoOp);
}

#[tokio::test]
async fn a_mistake_in_the_stack_is_its_error() {
    let fixture = Fixture::new(tofu_or_skip!());
    let tf = "resource \"terraform_data\" \"x\" {\n  input = local.gone\n}\n";
    let session = fixture.open(tf, "{}").await.unwrap();
    let error = session.plan(false).await.unwrap_err().to_string();
    assert!(
        error.contains("main.tf line 2") && error.contains("gone"),
        "{error}"
    );
}

/// A saved plan is refused once the state has moved on, whoever approved it.
#[tokio::test]
async fn a_plan_made_stale_is_not_applied() {
    let fixture = Fixture::new(tofu_or_skip!());
    let tf =
        |input: &str| format!("resource \"terraform_data\" \"x\" {{\n  input = \"{input}\"\n}}\n");
    let session = fixture.open(&tf("one"), "{}").await.unwrap();
    let planned = session.plan(false).await.unwrap();
    fixture.run(&tf("two"), "{}").await;
    let states = fixture.states();
    let (applied, _) = apply(&session, &planned).await;
    assert!(applied.error.is_some());
    assert_eq!(fixture.states(), states);
}
