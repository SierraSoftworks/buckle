//! `buckle plugin test`: whether a plugin keeps the promises that the server
//! relies on.

use buckle_core::error::wrap_system;
use buckle_core::model::SecretRef;
use buckle_core::plan::RevisionId;
use buckle_server::plugin_kit::{Access, Finding, Program, Running, Suite};
use std::collections::BTreeMap;
use std::fs::File;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

#[derive(clap::Args, Debug)]
pub struct PluginArgs {
    #[command(subcommand)]
    command: PluginCommand,
}

#[derive(clap::Subcommand, Debug)]
enum PluginCommand {
    /// Run a plugin against a test server that checks what a real one relies on:
    /// that planning changes nothing, that only an approved plan is applied, that
    /// no result is lost, and more. It makes the units of a test repository on the
    /// system that the repository names, kills the plugin while it applies one,
    /// and removes them all again. Don't point it at a system that is in use.
    Test(TestArgs),
}

#[derive(clap::Args, Debug)]
struct TestArgs {
    /// The configuration directory (containing buckle.yaml) with the targets and
    /// units to try. A secret with an `env` source has the value of that variable
    /// where it is set; every other is made up.
    #[arg(short, long, value_name = "DIR")]
    config: PathBuf,
    /// The same directory after a change, to try whether units are changed as
    /// well as they are made.
    #[arg(long, value_name = "DIR")]
    then: Option<PathBuf>,
    /// Remove units of the test repository that are on the system before it
    /// starts, or take them over. Without this, nothing is done where there are
    /// any.
    #[arg(long)]
    remove_existing: bool,
    /// How many seconds the plugin may take for one answer.
    #[arg(long, value_name = "SECONDS", default_value_t = 30)]
    timeout: u64,
    /// Show what the plugin logs, also where nothing is wrong.
    #[arg(long)]
    log: bool,
    /// The plugin's program and its arguments. It finds the server in the
    /// variables that the SDKs read: BUCKLE_SERVER, BUCKLE_TOKEN, BUCKLE_NAME and
    /// BUCKLE_STATE_DIR.
    #[arg(required = true, trailing_var_arg = true, value_name = "PROGRAM")]
    program: Vec<String>,
}

pub async fn run(args: PluginArgs) -> buckle_core::Result<i32> {
    match args.command {
        PluginCommand::Test(args) => test(args).await,
    }
}

/// A program of its own, with all that it starts.
struct Started {
    program: Vec<String>,
    log: PathBuf,
}

struct Group(Child);

impl Running for Group {
    fn ended(&mut self) -> Option<String> {
        let status = self.0.try_wait().ok().flatten();
        status.map(|status| status.to_string())
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        // What it started, such as the program that `go run` built, goes too.
        #[cfg(unix)]
        {
            use nix::sys::signal::{Signal, killpg};
            let _ = killpg(
                nix::unistd::Pid::from_raw(self.0.id() as i32),
                Signal::SIGKILL,
            );
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Program for Started {
    fn start(&self, access: &Access) -> std::io::Result<Box<dyn Running>> {
        let log = File::options().create(true).append(true).open(&self.log)?;
        let mut command = Command::new(&self.program[0]);
        // What the shell has for another server is not for this one.
        let others = std::env::vars_os().map(|(name, _)| name);
        for name in others.filter(|name| name.to_string_lossy().starts_with("BUCKLE_")) {
            command.env_remove(name);
        }
        command
            .args(&self.program[1..])
            .envs(access.environment())
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        Ok(Box::new(Group(command.spawn()?)))
    }

    fn log(&self) -> String {
        let log = std::fs::read(&self.log).unwrap_or_default();
        String::from_utf8_lossy(&log).into_owned()
    }
}

/// Prints a line where anybody still reads: what comes after it, such as removing
/// what was made, has to be done all the same.
macro_rules! out {
    ($($what:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), $($what)*);
    }};
}

fn say(finding: &Finding) {
    let what = finding.what;
    match (&finding.problem, &finding.skipped) {
        (Some(problem), _) => out!("✗ {what}\n    {}", problem.replace('\n', "\n    ")),
        (_, Some(why)) => out!("- {what}: not tried, since {why}"),
        _ => out!("✓ {what}"),
    }
}

async fn test(args: TestArgs) -> buckle_core::Result<i32> {
    let dir = tempfile::tempdir().map_err(no_scratch)?;
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&state_dir).map_err(no_scratch)?;
    let load = |dir, name| buckle_core::engine::loader::load_dir(dir, RevisionId::new(name));
    let revision = load(&args.config, "test")?;
    let then = args.then.as_ref().map(|dir| load(dir, "then"));
    let then = then.transpose()?;
    let mut secrets = BTreeMap::new();
    let declared = revision.fleet.secrets.iter();
    for (name, secret) in declared.chain(then.iter().flat_map(|r| &r.fleet.secrets)) {
        if let SecretRef::Env { env } = &secret.source
            && let Ok(value) = std::env::var(env)
        {
            secrets.insert(name.clone(), value);
        }
    }
    let program = Started {
        program: args.program,
        log: dir.path().join("log"),
    };
    let suite = Suite {
        revision: Arc::new(revision),
        then: then.map(Arc::new),
        remove_existing: args.remove_existing,
        secrets,
        patience: Duration::from_secs(args.timeout.max(1)),
        state_dir,
    };
    let outcome = suite.run(&program, &say, &mut signals()).await?;
    let findings = outcome.findings;
    let wrong = findings.iter().filter(|f| f.problem.is_some()).count();
    let log = program.log();
    if (wrong > 0 || args.log) && !log.is_empty() {
        let lines: Vec<&str> = log.lines().collect();
        let from = match args.log {
            true => 0,
            false => lines.len().saturating_sub(40),
        };
        out!("\nWhat the plugin logged:\n{}", lines[from..].join("\n"));
    }
    if !outcome.left.is_empty() {
        out!(
            "\nStill on the system, for you to remove: {}.",
            outcome.left.join(", ")
        );
    }
    if !outcome.unsure.is_empty() {
        out!(
            "\nLook whether anything of {} is still on the system. The plugin was killed while it made it, before it had saved a state of it. A driver that then looks for it by name, and saves what it finds, leaves nothing behind.",
            outcome.unsure.join(", ")
        );
    }
    match wrong {
        _ if outcome.stopped => out!("\nStopped before everything was tried."),
        0 => out!(
            "\nThe plugin keeps its promises. What no server can see was not tried: whether the system is as the plans said, and how the plugin signs in."
        ),
        _ => out!("\nNot all is well yet: see what is marked with ✗."),
    }
    let well = wrong == 0 && !outcome.stopped && outcome.left.is_empty();
    Ok(i32::from(!well))
}

/// Waits for a signal to end, also that the terminal was closed.
async fn requested() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut gone) = signal(SignalKind::hangup()) {
            tokio::select! {
                _ = super::shutdown_requested() => {}
                _ = gone.recv() => {}
            }
            return;
        }
    }
    super::shutdown_requested().await;
}

/// Something for each time that somebody wants it to end.
fn signals() -> tokio::sync::mpsc::UnboundedReceiver<()> {
    let (tell, told) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        for again in [false, true] {
            requested().await;
            match again {
                false => out!(
                    "\nStopping. What was made is removed first; stop it again to leave it there."
                ),
                true => out!("\nStopping at once."),
            }
            let _ = tell.send(());
        }
        // Whoever reads this has to see that nothing more will come.
        std::future::pending::<()>().await;
    });
    told
}

fn no_scratch(e: std::io::Error) -> buckle_core::Error {
    wrap_system(
        e,
        "No directory for the plugin's state could be made.",
        &["Check that the system's directory for temporary files can be written to."],
    )
}
