//! Terraform stacks, with the OpenTofu `BUCKLE_TOFU` names (run
//! `scripts/opentofu.sh`); skipped without one.

use crate::common::{self, ONE_PHASE};
use buckle_agent::local::client::Client;
use buckle_agent::local::{Event, PlainState, Request};
use buckle_api::{HostRolloutState, RolloutState};
use buckle_integration::{AgentView, Fleet, World, eventually, rollout_host};
use rstest::rstest;

/// Whether there is an OpenTofu for the agents to find.
fn opentofu() -> bool {
    let found = std::env::var_os("BUCKLE_TOFU").is_some();
    if !found {
        eprintln!("BUCKLE_TOFU is not set; skipping (run scripts/opentofu.sh)");
    }
    found
}

/// A fleet whose stack `dns` runs on `pi-1` only, and has something to make:
/// nothing applies it until someone approves.
fn fleet() -> Fleet {
    let base = Fleet::with_phases("", ONE_PHASE);
    let yaml = base
        .yaml()
        .replacen(
            "rollout:\n",
            "secrets:\n  state_key: { file: state_key }\nrollout:\n",
            1,
        )
        .replacen(
            "fleet:\n",
            "fleet:\n  targets:\n    home: { driver: terraform, served_by: 'plugin.host == \"pi-1\"' }\n  state: { key: state_key }\n",
            1,
        );
    common::app_module(base.buckle_yaml(yaml), 1)
        .repo_file("terraform/dns/unit.yaml", "")
        .repo_file(
            "terraform/dns/main.tf",
            "resource \"terraform_data\" \"record\" {}\n",
        )
}

/// What the stack makes, and what it says of it.
const RECORD: &str = r#"
variable "address" { type = string }
resource "terraform_data" "record" { input = var.address }
output "name" { value = "app.${terraform_data.record.output}" }
output "token" {
  value     = "hunter2-${terraform_data.record.output}"
  sensitive = true
}
"#;

/// [`fleet`] with a stack that applies, for `address`, and a module on
/// `pi-2` that writes what it publishes.
fn reading(address: &str) -> Fleet {
    let stack = format!("removal: purge\nvars: {{ address: {address} }}\n");
    fleet()
        .repo_file("terraform/dns/unit.yaml", stack)
        .repo_file("terraform/dns/main.tf", RECORD)
        .module(
            "reader",
            "when: 'target.id == \"pi-2\"'\nspec:\n  tasks:\n    - file.template: { src: reader.conf.j2, dest: /etc/reader.conf, mode: \"0600\" }\n",
        )
        .file(
            "reader",
            "reader.conf.j2",
            "{{ units['terraform/dns'].outputs.name }} {{ units['terraform/dns'].outputs.token }}\n",
        )
}

/// Waits for the plan of `stack:dns` to ask, and approves it alone.
async fn approve_stack(world: &World, revision: &str) -> String {
    let id = world.rollout_for(revision).await.summary.id;
    let detail = world
        .wait_rollout(&id, "the stack's plan asks", |d| {
            // One planned before its turn is a preview, and planned again.
            rollout_host(d, "stack:dns").is_some_and(|h| {
                h.state == HostRolloutState::Planned && h.plan_digest.is_some() && !h.preview
            })
        })
        .await;
    let digest = rollout_host(&detail, "stack:dns")
        .unwrap()
        .plan_digest
        .clone();
    world
        .api()
        .post_ok(
            &format!("/api/v1/rollouts/{id}/approve"),
            serde_json::json!({
                "phase": "fleet", "target": "stack:dns", "plan_digests": [digest],
            }),
        )
        .await;
    id
}

/// What Terraform Cloud would hand out for the stack.
fn state(token: &str) -> PlainState {
    let json = serde_json::json!({
        "version": 4, "terraform_version": "1.9.0", "serial": 7, "lineage": "elsewhere",
        "outputs": { "token": { "value": token, "type": "string", "sensitive": true } },
        "resources": [], "check_results": null,
    });
    PlainState(json.to_string().into_bytes())
}

async fn move_state(
    agent: &AgentView,
    import: Option<PlainState>,
    replace: bool,
) -> Result<Option<String>, String> {
    let mut client = eventually("the agent's socket", buckle_integration::WAIT, async || {
        Client::connect(&agent.socket())
            .await
            .map_err(|e| e.to_string())
    })
    .await;
    let request = Request::StackState {
        stack: "dns".into(),
        import,
        replace,
    };
    let mut events = client.run(request, false).await.expect("accepted");
    let mut state = None;
    loop {
        match events.next().await.expect("event").expect("a last event") {
            Event::StackState(got) => state = Some(String::from_utf8(got.0).expect("text")),
            Event::Done { error: None, .. } => return Ok(state),
            Event::Done { error: Some(e), .. } => return Err(e.message),
            _ => {}
        }
    }
}

/// Lets OpenTofu, which runs as a user of its own, reach its directory on
/// `runner`. Returns the directory everything of the world is in.
fn open_up(runner: &AgentView) -> std::path::PathBuf {
    let root = runner
        .state_dir
        .ancestors()
        .find(|d| d.parent() == Some(std::env::temp_dir().as_path()))
        .expect("the world is in a temporary directory");
    for dir in [Some(root), runner.state_dir.parent()]
        .into_iter()
        .flatten()
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o711)).expect("chmod");
    }
    root.to_owned()
}

/// Whether a file under `dir` holds `text`.
fn anywhere(dir: &std::path::Path, text: &str) -> bool {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            let path = e.path();
            path.is_dir() && anywhere(&path, text)
                || std::fs::read(&path)
                    .is_ok_and(|b| b.windows(text.len()).any(|w| w == text.as_bytes()))
        })
}

/// Its rollout has something for the hosts too, or for the stack alone.
#[rstest]
#[case::hosts_change(0, "does not let this host")]
#[case::hosts_are_left_alone(1, "has no stack dns")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stacks_state_moves_in_and_out_through_its_runner_and_is_kept_encrypted(
    #[case] before: u32,
    #[case] refusal: &str,
) {
    if !opentofu() {
        return;
    }
    let mut world = World::start(common::app(ONE_PHASE, before)).await;
    world.write_secret("state_key", "a passphrase that is long enough");
    for id in ["pi-1", "pi-2"] {
        world.spawn(common::host(id).local_socket());
    }
    let first = world.source_revision();
    world.converge(&first, &["pi-1", "pi-2"]).await;
    let (runner, other) = (world.agent("pi-1"), world.agent("pi-2"));
    let root = open_up(&runner);
    let revision = world.publish(&fleet()).await.id;
    let rollout = world.rollout_for(&revision).await.summary.id;
    world
        .wait_rollout(&rollout, "the stack's plan", |d| {
            rollout_host(d, "stack:dns").is_some_and(|h| h.state == HostRolloutState::Planned)
        })
        .await;

    let none = move_state(&runner, None, false).await.unwrap_err();
    assert!(none.contains("no state yet"), "{none}");
    let refused = move_state(&other, Some(state("t")), false)
        .await
        .unwrap_err();
    assert!(refused.contains(refusal), "{refused}");

    move_state(&runner, Some(state("first-value")), false)
        .await
        .expect("imported");
    let pulled = move_state(&runner, None, false).await.unwrap().unwrap();
    assert!(pulled.contains("first-value"));

    let again = move_state(&runner, Some(state("second-value")), false).await;
    assert!(again.unwrap_err().contains("already has a state"));
    move_state(&runner, Some(state("second-value")), true)
        .await
        .expect("replaced");
    let pulled = move_state(&runner, None, false).await.unwrap().unwrap();
    assert!(pulled.contains("second-value"));

    // On no disk, the server's or the runner's, in plain.
    for value in ["first-value", "second-value"] {
        assert!(!anywhere(&root, value), "{value} is on a disk");
    }
    world.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rollout_applies_a_stack_then_what_reads_it_and_destroys_it_once_removed() {
    if !opentofu() {
        return;
    }
    let mut world = World::start(common::app(ONE_PHASE, 1)).await;
    world.write_secret("state_key", "a passphrase that is long enough");
    for id in ["pi-1", "pi-2"] {
        world.spawn(common::host(id));
    }
    let first = world.source_revision();
    world.converge(&first, &["pi-1", "pi-2"]).await;
    let root = open_up(&world.agent("pi-1"));

    let added = world.publish(&reading("one.example")).await.id;
    let id = approve_stack(&world, &added).await;
    world
        .wait_rollout(&id, "completed", |d| {
            d.summary.state == RolloutState::Completed
        })
        .await;
    let reader = world.agent("pi-2");
    assert_eq!(
        reader.file("/etc/reader.conf").as_deref(),
        Some("app.one.example hunter2-one.example\n")
    );

    let stack: buckle_api::StackDetail = world.api().get("/api/v1/stacks/dns").await;
    assert_eq!(stack.addresses, ["terraform_data.record"]);
    assert_eq!((stack.states.len(), stack.summary.lock), (1, None));
    assert_eq!(stack.summary.applied_revision, Some(added));
    assert!(stack.outputs.iter().all(|o| !o.readers.is_empty()));

    // An update deletes nothing, so it does not ask in this phase; what reads
    // from the stack follows it.
    let changed = world.publish(&reading("two.example")).await.id;
    let id = world.rollout_for(&changed).await.summary.id;
    world
        .wait_rollout(&id, "completed", |d| {
            d.summary.state == RolloutState::Completed
        })
        .await;
    assert_eq!(
        reader.file("/etc/reader.conf").as_deref(),
        Some("app.two.example hunter2-two.example\n")
    );

    let removed = world.publish(&common::app(ONE_PHASE, 2)).await.id;
    let id = approve_stack(&world, &removed).await;
    let done = world
        .wait_rollout(&id, "completed", |d| {
            d.summary.state == RolloutState::Completed
        })
        .await;
    assert_eq!(
        rollout_host(&done, "stack:dns").map(|h| h.state),
        Some(HostRolloutState::Healthy)
    );
    eventually(
        "the stack to be forgotten",
        buckle_integration::WAIT,
        async || {
            let gone = world
                .api()
                .try_get::<serde_json::Value>("/api/v1/hosts/stack:dns")
                .await
                .is_none();
            gone.then_some(()).ok_or("it is still there".to_owned())
        },
    )
    .await;
    assert!(
        !anywhere(&root.join("data"), "hunter2-two.example"),
        "in plain on the server"
    );
    world.shutdown().await;
}
