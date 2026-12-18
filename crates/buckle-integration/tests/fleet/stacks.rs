//! Terraform stacks, with the OpenTofu `BUCKLE_TOFU` names (run
//! `scripts/opentofu.sh`); skipped without one.

use crate::common::{self, ONE_PHASE};
use buckle_agent::local::client::Client;
use buckle_agent::local::{Event, PlainState, Request};
use buckle_integration::{AgentView, Fleet, World, eventually};
use std::path::PathBuf;

fn opentofu() -> Option<PathBuf> {
    let path = std::env::var_os("BUCKLE_TOFU").map(PathBuf::from);
    if path.is_none() {
        eprintln!("BUCKLE_TOFU is not set; skipping (run scripts/opentofu.sh)");
    }
    path
}

/// A fleet whose stack `dns` runs on `pi-1` only.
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
            "fleet:\n  runners:\n    home: { hosts: 'host.id == \"pi-1\"' }\n  stacks: { state_key: state_key }\n",
            1,
        );
    common::app_module(base.buckle_yaml(yaml), 1)
        .repo_file("stacks/dns/stack.yaml", "name: dns\nrunner: home\n")
        .repo_file("stacks/dns/main.tf", "locals {}\n")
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stacks_state_moves_in_and_out_through_its_runner_and_is_kept_encrypted() {
    let Some(tofu) = opentofu() else { return };
    let mut world = World::start(fleet()).await;
    world.write_secret("state_key", "a passphrase that is long enough");
    let revision = world.source_revision();
    for id in ["pi-1", "pi-2"] {
        world.spawn(common::host(id).opentofu(&tofu));
    }
    world.converge(&revision, &["pi-1", "pi-2"]).await;
    let (runner, other) = (world.agent("pi-1"), world.agent("pi-2"));
    // OpenTofu runs as a user of its own, who has to reach its directory.
    let root = runner
        .state_dir
        .ancestors()
        .find(|d| d.parent() == Some(std::env::temp_dir().as_path()));
    for dir in [root, runner.state_dir.parent()].into_iter().flatten() {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o711)).expect("chmod");
    }

    let none = move_state(&runner, None, false).await.unwrap_err();
    assert!(none.contains("no state yet"), "{none}");
    let refused = move_state(&other, Some(state("t")), false)
        .await
        .unwrap_err();
    assert!(refused.contains("does not let this host"), "{refused}");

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
    let everything = root.expect("the world is in a temporary directory");
    for value in ["first-value", "second-value"] {
        assert!(!anywhere(everything, value), "{value} is on a disk");
    }
    world.shutdown().await;
}
