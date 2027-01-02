//! The example plugin of the Go SDK, as its author would run it: a program of its
//! own beside a real server.

use crate::common::ONE_PHASE;
use buckle_api::{HostRolloutState, RolloutState, RolloutSummary, UnitDetail};
use buckle_core::plan::RevisionId;
use buckle_integration::plugin::{Breaks, Notes, Plugin};
use buckle_integration::{Fleet, WAIT, World, eventually, plugin, rollout_host};
use buckle_proto::v3;
use buckle_server::plugin_kit::{Access, Finding, Outcome, Program, Running, Suite};
use rstest::rstest;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// The program in `package` of the Go SDK. `None` where there is no Go,
/// unless `BUCKLE_TEST_GO` says that there has to be.
fn built(package: &str) -> Option<PathBuf> {
    let sdk = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sdk/go");
    let binary = Path::new(env!("CARGO_TARGET_TMPDIR")).join(package.replace('/', "-"));
    let binary = binary.with_extension(std::env::consts::EXE_EXTENSION);
    let built = std::process::Command::new("go")
        .args(["build", "-o"])
        .arg(&binary)
        .arg(format!("./{package}"))
        .current_dir(sdk)
        .status();
    match built {
        Ok(status) => assert!(status.success(), "{package} does not build"),
        Err(e) if std::env::var_os("BUCKLE_TEST_GO").is_none() => {
            eprintln!("skipped, since Go can't be run: {e}");
            return None;
        }
        Err(e) => panic!("Go can't be run: {e}"),
    }
    Some(binary)
}

fn fleet(at: &Path, text: &str, units: &[&str]) -> Fleet {
    let base = Fleet::with_phases("", ONE_PHASE);
    let target = format!(
        "secrets:\n  pin: {{ file: pin }}\nfleet:\n{}  targets:\n    notes: {{ driver: folder, served_by: 'plugin.issuer == \"ci\" && plugin.subject == \"folder-1\"', spec: {{ path: {} }} }}\n",
        plugin::issuer(),
        at.display()
    );
    let yaml = base.yaml().replacen("fleet:\n", &target, 1);
    units.iter().fold(base.buckle_yaml(yaml), |fleet, unit| {
        let spec = format!("spec: {{ files: {{ motd: \"{text}\" }} }}\n");
        fleet
            .repo_file(&format!("folder/{unit}/unit.yaml"), spec)
            .repo_file(&format!("folder/{unit}/who.j2"), "{{ target.id }}")
    })
}

async fn says(path: PathBuf, wanted: Option<&str>) {
    eventually(
        &format!("{} is {wanted:?}", path.display()),
        WAIT,
        async || {
            let found = std::fs::read_to_string(&path).ok();
            let same = found.as_deref() == wanted;
            same.then_some(()).ok_or(format!("{found:?}"))
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_go_example_keeps_its_folders() {
    let Some(program) = built("examples/folder") else {
        return;
    };
    let disk = tempfile::tempdir().expect("a folder");
    let at = |path: &str| disk.path().join(path);
    let world = World::start(Fleet::with_phases("", ONE_PHASE)).await;
    world.write_secret("pin", "hunter2-of-the-door");
    let text = "pin {{ secrets.pin }}";
    let first = fleet(disk.path(), text, &["hall", "attic"]);
    let first = world.publish(&first).await;
    assert!(first.validation_errors.is_empty(), "{first:?}");
    let mut plugin = world.plugin_program("folder-1", &program);
    says(at("hall/motd"), Some("pin hunter2-of-the-door")).await;
    says(at("attic/who"), Some("notes")).await;
    let done = |d: &buckle_api::RolloutDetail| {
        let mut rows = d.phases.iter().flat_map(|p| &p.hosts);
        d.summary.state == RolloutState::Completed
            && rows.all(|r| r.state == HostRolloutState::Healthy)
    };
    let id = world.rollout_for(&world.source_revision()).await.summary.id;
    world.wait_rollout(&id, "it succeeds", done).await;

    // Drift is found and, once asked for, put back.
    std::fs::write(at("hall/motd"), "scribbled").expect("written");
    let check = serde_json::json!({});
    world
        .api()
        .post_ok("/api/v1/targets/notes/drift", check)
        .await;
    eventually("the drift shows", WAIT, async || {
        let unit: UnitDetail = world.api().get("/api/v1/units/folder/hall").await;
        (unit.drifted == 1).then_some(()).ok_or(format!("{unit:?}"))
    })
    .await;
    let repair = serde_json::json!({ "units": ["folder/hall"], "target": "notes" });
    let started = world.api().post_ok("/api/v1/repairs", repair).await;
    let started: RolloutSummary = serde_json::from_str(&started).expect("a rollout");
    let asked = world
        .wait_rollout(&started.id, "it asks", |d| {
            rollout_host(d, "notes").is_some_and(|r| r.needs_approval)
        })
        .await;
    world.approve(&started.id, &asked.phases[0].name).await;
    says(at("hall/motd"), Some("pin hunter2-of-the-door")).await;
    world.wait_rollout(&started.id, "it succeeds", done).await;

    // It comes back by itself, from a lost connection and from its own end.
    world.cut();
    world.reconnect();
    world
        .publish(&fleet(disk.path(), "two", &["hall", "attic"]))
        .await;
    says(at("hall/motd"), Some("two")).await;
    plugin.kill().await.expect("it ends");
    let revision = world
        .publish(&fleet(disk.path(), "two", &["hall"]))
        .await
        .id;
    let _plugin = world.plugin_program("folder-1", &program);
    says(at("attic/motd"), None).await;
    let id = world.rollout_for(&revision).await.summary.id;
    world.wait_rollout(&id, "it succeeds", done).await;
    assert!(at("hall/motd").exists());
    assert!(!world.journal().contains("hunter2"), "a secret was shown");
    world.shutdown().await;
}

/// The plugin that has nothing but the protocol, tried as `buckle plugin test`
/// tries one.
struct Tried(Arc<Notes>);

impl Program for Tried {
    fn start(&self, access: &Access) -> std::io::Result<Box<dyn Running>> {
        Ok(Box::new(Plugin::under_test(access, self.0.clone())))
    }
}

async fn tried(program: &dyn Program, config: &Path, then: &Path, patience: u64) -> Outcome {
    let (_stop, mut stopped) = tokio::sync::mpsc::unbounded_channel();
    let state = tempfile::tempdir().expect("a folder");
    let load = |dir: &Path, name| {
        let revision = buckle_core::engine::loader::load_dir(dir, RevisionId::new(name));
        Arc::new(revision.expect("it loads"))
    };
    let suite = Suite {
        revision: load(config, "test"),
        then: Some(load(then, "then")),
        remove_existing: false,
        secrets: Default::default(),
        patience: Duration::from_secs(patience),
        state_dir: state.path().to_owned(),
    };
    let outcome = suite.run(program, &|_| {}, &mut stopped).await;
    outcome.expect("it can be tried")
}

/// A repository with the units `one`, `two`, which needs it, and so on.
fn repository<const N: usize>(fleet: &str, driver: &str, specs: [&str; N]) -> tempfile::TempDir {
    let config = tempfile::tempdir().expect("a folder");
    std::fs::write(config.path().join("buckle.yaml"), fleet).expect("written");
    let mut needs = String::new();
    for (name, spec) in ["one", "two", "three"].iter().zip(specs) {
        let folder = config.path().join(driver).join(name);
        std::fs::create_dir_all(&folder).expect("made");
        let unit = format!("needs: [{needs}]\nspec: {spec}\n");
        std::fs::write(folder.join("unit.yaml"), unit).expect("written");
        needs = format!("{driver}/{name}");
    }
    config
}

/// What goes wrong is said of the promise that it breaks.
#[rstest]
#[case::nothing(None, None)]
#[case::plans_differ(Some(Breaks::PlansDiffer), Some("a second plan is the same"))]
#[case::alike(Some(Breaks::DigestsOfUnitsAreAlike), Some("a plan of its own"))]
#[case::whatever(Some(Breaks::AppliesWhatever), Some("the plan that was approved"))]
#[case::forgets(Some(Breaks::Forgets), Some("until the server has it"))]
#[case::state(
    Some(Breaks::LosesStateSilently),
    Some("state the server did not take")
)]
#[case::half(Some(Breaks::LeavesHalf), Some("nothing is left to do"))]
#[case::drift(Some(Breaks::NeverLooksForDrift), Some("looks for drift"))]
#[case::dropped(Some(Breaks::LeavesDropped), Some("leave nothing behind"))]
#[case::blind(Some(Breaks::SeesNoDrift), Some("the change as drift"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_that_breaks_a_promise_is_found_out(
    #[case] breaks: Option<Breaks>,
    #[case] found: Option<&str>,
) {
    let fleet = "version: 3\nfleet: { targets: { pad: { driver: notes, served_by: 'plugin.host == \"a\"' } } }\n";
    let config = repository(fleet, "notes", ["{ text: of one }", "{ text: of two }"]);
    let then = repository(fleet, "notes", ["{ text: of one }", "{ text: other }"]);
    let traits = v3::Traits {
        state: true,
        ..Default::default()
    };
    let notes = Arc::new(Notes {
        breaks,
        traits,
        ..Default::default()
    });
    let outcome = tried(&Tried(notes.clone()), config.path(), then.path(), 3).await;
    let wrong: Vec<&Finding> = outcome
        .findings
        .iter()
        .filter(|f| f.problem.is_some())
        .collect();
    assert!(notes.texts.lock().expect("lock").is_empty(), "left behind");
    assert!(outcome.left.is_empty(), "{:?}", outcome.left);
    match found {
        None => assert!(wrong.is_empty(), "{wrong:#?}"),
        Some(found) => {
            assert_eq!(wrong.len(), 1, "{wrong:#?}");
            assert!(wrong[0].what.contains(found), "{wrong:#?}");
        }
    }
}

/// A program of its own, which is killed when it is dropped.
struct Spawned(PathBuf, PathBuf);

struct Killed(std::process::Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Running for Killed {
    fn ended(&mut self) -> Option<String> {
        let status = self.0.try_wait().ok().flatten();
        status.map(|status| status.to_string())
    }
}

impl Program for Spawned {
    fn start(&self, access: &Access) -> std::io::Result<Box<dyn Running>> {
        let mut command = std::process::Command::new(&self.0);
        let command = command
            .envs(access.environment())
            .env("FOLDER_PATH", &self.1);
        Ok(Box::new(Killed(command.spawn()?)))
    }
}

#[rstest]
#[case::without_state("examples/folder", "folder")]
#[case::with_state("internal/stateful", "stateful")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_go_sdk_keeps_the_promises(#[case] package: &str, #[case] driver: &str) {
    let Some(program) = built(package) else {
        return;
    };
    let disk = tempfile::tempdir().expect("a folder");
    let (spec, units, then) = match driver {
        "folder" => (
            format!("{{ path: {} }}", disk.path().display()),
            ["{ files: { motd: one } }", "{ files: { a: '1', b: '2' } }"],
            ["{ files: { motd: '1' } }", "{ files: { a: '1', c: '2' } }"],
        ),
        _ => (
            "{}".into(),
            ["{ text: one }", "{ text: two }"],
            ["{ text: one }", "{ text: 2nd }"],
        ),
    };
    let fleet = format!(
        "version: 3\nfleet: {{ targets: {{ disk: {{ driver: {driver}, served_by: 'true', spec: {spec} }} }} }}\n"
    );
    let config = repository(&fleet, driver, units);
    let then = repository(&fleet, driver, then);
    let program = Spawned(program, disk.path().to_owned());
    let outcome = tried(&program, config.path(), then.path(), 20).await;
    let wrong: Vec<&Finding> = outcome
        .findings
        .iter()
        .filter(|f| f.problem.is_some())
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
    let left = std::fs::read_dir(disk.path()).expect("a folder").count();
    assert_eq!(left, 0, "something was left behind");
}

/// Units that the test did not make are not touched, and a program that ends is
/// not waited for. Whatever was made before it was stopped is removed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_test_of_a_plugin_leaves_what_it_found() {
    let fleet = "version: 3\nfleet: { targets: { pad: { driver: notes, served_by: 'plugin.host == \"a\"' } } }\n";
    let config = repository(fleet, "notes", ["{ text: of one }"]);
    let notes = Arc::new(Notes::default());
    let problem = |outcome: &Outcome| {
        let last = outcome.findings.last().expect("a finding");
        last.problem.clone().unwrap_or_default()
    };
    let text = |of: &str| {
        let mut texts = notes.texts.lock().expect("lock");
        texts.insert("notes/one".into(), of.to_owned());
    };
    text("of somebody");
    let program = Tried(notes.clone());
    let outcome = tried(&program, config.path(), config.path(), 3).await;
    assert!(
        problem(&outcome).contains("--remove-existing"),
        "{outcome:?}"
    );
    let kept = notes.texts.lock().expect("lock").remove("notes/one");
    assert_eq!(kept.as_deref(), Some("of somebody"));

    struct Ends;
    impl Running for Ends {
        fn ended(&mut self) -> Option<String> {
            Some("exit status: 7".into())
        }
    }
    impl Program for Ends {
        fn start(&self, _: &Access) -> std::io::Result<Box<dyn Running>> {
            Ok(Box::new(Ends))
        }
    }
    let began = std::time::Instant::now();
    let outcome = tried(&Ends, config.path(), config.path(), 60).await;
    assert!(problem(&outcome).contains("exit status: 7"), "{outcome:?}");
    assert!(began.elapsed() < Duration::from_secs(20));

    let (stop, mut stopped) = tokio::sync::mpsc::unbounded_channel();
    let state = tempfile::tempdir().expect("a folder");
    let revision = buckle_core::engine::loader::load_dir(config.path(), RevisionId::new("test"));
    let suite = Suite {
        revision: Arc::new(revision.expect("it loads")),
        then: None,
        remove_existing: false,
        secrets: Default::default(),
        patience: Duration::from_secs(3),
        state_dir: state.path().to_owned(),
    };
    let applied = |finding: &Finding| {
        if finding.what.contains("It applies plans") {
            assert!(!notes.texts.lock().expect("lock").is_empty());
            stop.send(()).expect("it listens");
        }
    };
    let outcome = suite.run(&program, &applied, &mut stopped).await;
    let outcome = outcome.expect("it can be tried");
    assert!(outcome.stopped && outcome.left.is_empty(), "{outcome:?}");
    assert!(notes.texts.lock().expect("lock").is_empty());
}
