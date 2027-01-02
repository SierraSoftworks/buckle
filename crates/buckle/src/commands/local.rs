//! `buckle plan|apply|health|facts|validate`: the engine against a local
//! configuration directory, with the real host behind it.
//!
//! Without `--config`, `plan`, `health` and `status` ask the Buckle agent
//! running on this host instead ([`super::via_agent`]).
//!
//! Exit codes: `plan` returns 0 when nothing would change and 2 when it would
//! (so CI can detect drift); the others return 0 on success and 1 on failure.
//! Errors propagate as human errors and exit 1.

use super::via_agent;
use crate::render;
use buckle_core::engine::{ApplyEvent, Engine, Inputs, Revision};
use buckle_core::facts::Facts;
use buckle_core::health::HealthScope;
use buckle_core::model::{ClusterKind, RemovalPolicy};
use buckle_core::plan::RevisionId;
use buckle_core::secrets::providers::{EnvProvider, FileProvider};
use buckle_core::secrets::{InstallKey, Resolver, SecretStore};
use buckle_core::selectors::{HostContext, HostIdentity, Labels};
use buckle_core::state::{FileStateStore, StateStore};
use buckle_core::system::{RealSystem, System};
use buckle_core::task::{Cx, EmptySource, Mode};
use clap::Args;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum OutputFormat {
    Text,
    Json,
}

/// Arguments shared by the local commands.
#[derive(Args, Debug, Clone)]
pub struct LocalArgs {
    /// The configuration directory (containing buckle.yaml). Without it,
    /// `plan`, `apply` and `health` ask the Buckle agent running on this
    /// host, which runs them against the revision its server assigned
    /// (`apply` only ever re-applies the one the host is on).
    #[arg(short, long, env = "BUCKLE_CONFIG", value_name = "DIR")]
    pub config: Option<PathBuf>,

    /// Host identity to plan as; defaults to the hostname.
    #[arg(long, requires = "config")]
    pub host_id: Option<String>,

    /// Labels for this host, as comma-separated key=value pairs. Values are
    /// typed like YAML scalars: `canary=true` is a boolean, `rack=3` a number,
    /// `rack="3"` a string.
    #[arg(long, value_parser = parse_labels, default_value = "", requires = "config")]
    pub labels: BTreeMap<String, String>,

    /// Restrict to tasks matching this filt-rs selector, e.g. 'task.tags contains "network"'.
    #[arg(long)]
    pub select: Option<String>,

    /// Where the agent keeps its state (resources, shadows, facts cache).
    #[arg(long, env = "BUCKLE_STATE_DIR", default_value = default_state_dir())]
    pub state_dir: PathBuf,

    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    pub output: OutputFormat,

    /// Use these facts (a JSON file) instead of collecting them; for authoring and tests.
    #[arg(long, value_name = "FILE", requires = "config")]
    pub facts: Option<PathBuf>,
}

impl LocalArgs {
    /// The configuration directory, for a command that only runs against one.
    fn config_dir(&self, command: &str) -> buckle_core::Result<&Path> {
        self.config.as_deref().ok_or_else(|| {
            buckle_core::error::user(
                format!("`buckle {command}` needs a configuration directory."),
                &["Pass --config DIR (the directory containing buckle.yaml)."],
            )
        })
    }
}

fn default_state_dir() -> &'static str {
    if cfg!(windows) {
        r"C:\ProgramData\buckle"
    } else {
        "/var/lib/buckle"
    }
}

pub fn parse_labels(s: &str) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    for pair in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (k, v) = pair
            .split_once('=')
            .ok_or_else(|| format!("label '{pair}' must be key=value"))?;
        out.insert(k.trim().to_owned(), v.trim().to_owned());
    }
    Ok(out)
}

#[derive(Args, Debug, Clone)]
pub struct PlanArgs {
    #[command(flatten)]
    pub local: LocalArgs,
    #[command(flatten)]
    pub agent: via_agent::RunArgs,
}

#[derive(Args, Debug, Clone)]
pub struct ApplyArgs {
    #[command(flatten)]
    pub local: LocalArgs,
    /// Apply without confirming removals of packages, users or groups.
    #[arg(short = 'y', long)]
    pub yes: bool,
    /// A health check that may fail in this run, as `buckle health` names it
    /// (`UNIT/CHECK`).
    #[arg(long = "waive")]
    pub waive_checks: Vec<String>,
    /// Do not reboot when the run asks for it (`system.reboot`); say so instead.
    #[arg(long)]
    pub no_reboot: bool,
    #[command(flatten)]
    pub agent: via_agent::ApplyRunArgs,
}

#[derive(Args, Debug, Clone)]
pub struct StatusArgs {
    /// The configuration directory. Accepted so that `status` takes the same
    /// flags as `plan` and `apply`; with it the report comes from the state
    /// directory, never from the agent.
    #[arg(short, long, env = "BUCKLE_CONFIG", value_name = "DIR")]
    pub config: Option<PathBuf>,

    /// Read the last run from this state directory instead of asking the
    /// agent. The default on a host with no agent set up, where it is
    /// /var/lib/buckle (C:\ProgramData\buckle on Windows).
    #[arg(long, env = "BUCKLE_STATE_DIR", value_name = "DIR")]
    pub state_dir: Option<PathBuf>,

    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    pub output: OutputFormat,

    #[command(flatten)]
    pub agent: via_agent::AgentArgs,
}

#[derive(Args, Debug, Clone)]
pub struct HealthArgs {
    #[command(flatten)]
    pub local: LocalArgs,
    /// Only this unit, by its path (`host/web`) or its id. Repeatable.
    #[arg(long = "unit", alias = "module")]
    pub modules: Vec<String>,
    #[command(flatten)]
    pub agent: via_agent::RunArgs,
}

#[derive(Args, Debug, Clone)]
pub struct FactsArgs {
    /// Only these providers.
    #[arg(long = "provider")]
    pub providers: Vec<String>,
}

#[derive(Args, Debug, Clone)]
pub struct ValidateArgs {
    /// The configuration directory (containing buckle.yaml).
    #[arg(short, long, env = "BUCKLE_CONFIG", value_name = "DIR")]
    pub config: PathBuf,
    /// Facts files to validate selectors and templates against.
    #[arg(long = "facts", value_name = "FILE")]
    pub facts: Vec<PathBuf>,
    /// Labels applied to every --facts host, as comma-separated key=value
    /// pairs (typed like `plan --labels`).
    #[arg(long, value_parser = parse_labels, default_value = "")]
    pub labels: BTreeMap<String, String>,
}

impl std::ops::Deref for PlanArgs {
    type Target = LocalArgs;
    fn deref(&self) -> &LocalArgs {
        &self.local
    }
}

/// The revision label for a local directory.
const WORKING_TREE: &str = "working-tree";

/// A label value: `true`, `42` and `1.5` become typed JSON, a quoted value
/// stays the string inside the quotes, everything else is a string (the same
/// rule as [`buckle_core::selectors::label_value`]).
fn label_value(raw: &str) -> serde_json::Value {
    buckle_core::selectors::label_value(raw)
}

fn load_facts_file(path: &Path) -> buckle_core::Result<Facts> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        buckle_core::error::wrap_user(
            e,
            format!("The facts file {} could not be read.", path.display()),
            &["Pass a JSON file with the facts tree, e.g. one from fixtures/facts/."],
        )
    })?;
    let tree: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
        buckle_core::error::wrap_user(
            e,
            format!("The facts file {} is not valid JSON.", path.display()),
            &["The file must contain one JSON object: the facts tree mounted at target.facts."],
        )
    })?;
    if !tree.is_object() {
        return Err(buckle_core::error::user(
            format!(
                "The facts file {} must contain a JSON object.",
                path.display()
            ),
            &["Each top-level key is a fact provider, e.g. {\"os\": {\"family\": \"debian\"}}."],
        ));
    }
    Ok(Facts {
        tree,
        collected_at: Default::default(),
        stale: Default::default(),
    })
}

fn load_revision(config: &Path) -> buckle_core::Result<Arc<Revision>> {
    let revision = buckle_core::engine::loader::load_dir(config, RevisionId::new(WORKING_TREE))?;
    buckle_core::engine::validate(&revision)?.into_result()?;
    Ok(Arc::new(revision))
}

/// The real host, keeping Buckle's files under `state_dir` when the command
/// has one (otherwise `BUCKLE_STATE_DIR` or `/var/lib/buckle`).
fn real_system(state_dir: Option<&Path>) -> buckle_core::Result<Arc<dyn System>> {
    let mut system = RealSystem::new().with_http(Arc::new(crate::http::ReqwestClient::new()));
    if let Some(dir) = state_dir {
        system = system.with_state_dir(dir);
    }
    Ok(Arc::new(system))
}

/// The install key fingerprints secrets. When the state directory is not
/// writable (planning as an unprivileged user), fall back to a throwaway key
/// so plans still work; fingerprints then differ between runs.
fn install_key(state_dir: &Path) -> InstallKey {
    match InstallKey::load_or_create(&state_dir.join("install.key")) {
        Ok(key) => key,
        Err(err) => {
            tracing::warn!(
                error = %err.description(),
                "using a temporary install key; secret fingerprints will not be stable"
            );
            InstallKey::generate()
        }
    }
}

/// Everything the local commands share: the engine inputs for this host,
/// built from a validated revision.
struct Local {
    inputs: Inputs,
}

impl Local {
    async fn load(args: &LocalArgs, command: &str) -> buckle_core::Result<Self> {
        let revision = load_revision(args.config_dir(command)?)?;
        let system = real_system(Some(&args.state_dir))?;
        let host = HostIdentity {
            id: args.host_id.clone().unwrap_or_else(|| system.hostname()),
            labels: args
                .labels
                .iter()
                .map(|(k, v)| (k.clone(), label_value(v)))
                .collect::<Labels>(),
        };
        let store = Arc::new(FileStateStore::new(args.state_dir.join("state.cbor")));
        let cached_facts = store.load()?.facts;
        let secrets = Resolver::new(install_key(&args.state_dir))
            .with_provider(EnvProvider)
            .with_provider(FileProvider::default())
            .resolve_all(&revision.fleet.secrets)
            .await?;
        let select = match &args.select {
            Some(text) => Some(buckle_core::selectors::task_selector(text)?),
            None => None,
        };
        // Planning may write validator candidates under `<state_dir>/tmp`
        // and nowhere else (the same scratch directory the agent uses).
        let mut inputs = Inputs::new(revision.clone(), host, system, Arc::new(secrets), store)
            .with_select(select)
            .with_facts(cached_facts)
            .with_scratch_dir(args.state_dir.join("tmp"));
        if let Some(path) = &args.facts {
            inputs = inputs.with_frozen_facts(load_facts_file(path)?);
        }
        Ok(Self { inputs })
    }
}

pub async fn plan(args: PlanArgs) -> buckle_core::Result<i32> {
    if args.local.config.is_none() {
        let select = args.local.select.clone();
        let (out, notes) = (&mut std::io::stdout(), &mut std::io::stderr());
        return via_agent::plan(&args.agent, select, args.local.output, out, notes).await;
    }
    plan_to(args, &mut std::io::stdout()).await
}

pub(crate) async fn plan_to(args: PlanArgs, out: &mut dyn Write) -> buckle_core::Result<i32> {
    let local = Local::load(&args.local, "plan").await?;
    let (plan, facts) = Engine::plan(&local.inputs).await?;
    match args.output {
        OutputFormat::Text => {
            let _ = out
                .write_all(render::render_plan(&plan, WORKING_TREE, Some(&facts.tree)).as_bytes());
        }
        OutputFormat::Json => {
            let _ = writeln!(
                out,
                "{}",
                serde_json::to_string_pretty(&plan).unwrap_or_default()
            );
        }
    }
    Ok(plan.exit_code())
}

/// Whether a Buckle agent enrolled with a server keeps its state in
/// `state_dir` (it holds the per-host token the server issued).
fn agent_enrolled(state_dir: &Path) -> bool {
    state_dir.join("token").is_file()
}

pub async fn apply(args: ApplyArgs) -> buckle_core::Result<i32> {
    if args.local.config.is_none() {
        use std::io::IsTerminal;
        let asked = via_agent::ApplyRequest {
            select: args.local.select.clone(),
            waive: args.waive_checks.clone(),
            reboot: !args.no_reboot,
            interactive: std::io::stdout().is_terminal(),
        };
        let (out, notes) = (&mut std::io::stdout(), &mut std::io::stderr());
        return via_agent::apply(&args.agent, asked, out, notes).await;
    }
    let config = args.local.config_dir("apply")?;
    if agent_enrolled(&args.local.state_dir) {
        eprintln!(
            "warning: {} belongs to a Buckle agent enrolled with a server. Applying {} here changes what that agent manages: it reports the difference as drift and may put it back.",
            args.local.state_dir.display(),
            config.display()
        );
    }
    let mut local = Local::load(&args.local, "apply").await?;
    let waived = local.inputs.revision.waivers(&args.waive_checks)?;
    local.inputs = local.inputs.with_waived_checks(waived);
    let (plan, facts) = Engine::plan(&local.inputs).await?;
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    let _ = out.write_all(render::render_plan(&plan, WORKING_TREE, Some(&facts.tree)).as_bytes());
    drop(out);
    if plan.is_empty() {
        println!("{}", render::nothing_applied(plan.failed()));
        return Ok(plan.exit_code());
    }
    let cautionary: Vec<String> = plan
        .removals
        .iter()
        .filter(|r| r.caution && r.policy == RemovalPolicy::Cleanup)
        .map(|r| r.resource.to_string())
        .collect();
    if !cautionary.is_empty() && !args.yes {
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() {
            return Err(buckle_core::error::user(
                format!(
                    "This plan removes packages, users or groups ({}) and no terminal is attached to confirm it.",
                    cautionary.join(", ")
                ),
                &[
                    "Re-run with --yes to confirm the removals, or change the configuration so that they are not needed.",
                ],
            ));
        }
        print!(
            "This plan removes packages, users or groups ({}). Proceed? [y/N] ",
            cautionary.join(", ")
        );
        let _ = std::io::stdout().flush();
        let mut answer = String::new();
        let _ = std::io::stdin().read_line(&mut answer);
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            println!("aborted");
            return Ok(1);
        }
    }

    // The engine takes the state lock itself; say so when that means waiting
    // (for the agent's own run, or another `buckle apply`).
    if FileStateStore::new(args.local.state_dir.join("state.cbor"))
        .try_lock()?
        .is_none()
    {
        println!("waiting for another Buckle run on this host to finish…");
    }
    println!();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<ApplyEvent>(256);
    let interactive = {
        use std::io::IsTerminal;
        std::io::stdout().is_terminal()
    };
    let printer = tokio::spawn(async move {
        let mut live = render::LiveRenderer::new(interactive);
        while let Some(event) = rx.recv().await {
            print!("{}", live.event(&event));
            let _ = std::io::stdout().flush();
        }
        let mut rest = String::new();
        live.close(&mut rest);
        print!("{rest}");
    });
    let outcome = Engine::apply(&local.inputs, &plan, tx).await;
    let _ = printer.await;
    let outcome = outcome?;
    println!();
    print!("{}", render::render_outcome(&outcome));
    if let Some(report) = &outcome.health
        && !report.results.is_empty()
    {
        println!();
        print!(
            "{}",
            render::render_health(report, &local.inputs.waived_checks)
        );
    }
    if let Some(reboot) = &outcome.reboot {
        println!();
        let by = reboot.requested_by.join(", ");
        if args.no_reboot {
            println!("a reboot is needed ({by}); not rebooting (--no-reboot)");
        } else {
            println!("rebooting in {}s ({by})", reboot.delay.as_secs());
            let _ = std::io::stdout().flush();
            tokio::time::sleep(reboot.delay).await;
            buckle_core::reboot::reboot(local.inputs.system.as_ref()).await?;
        }
    }
    Ok(if outcome.succeeded { 0 } else { 1 })
}

/// The last run recorded on this host, and its full outcome when kept.
pub(crate) struct LastRun {
    pub run: Option<buckle_core::state::RunRecord>,
    pub outcome: Option<buckle_core::engine::ApplyOutcome>,
}

impl LastRun {
    /// 1 when the run did not succeed.
    pub fn exit_code(&self) -> i32 {
        let succeeded = match (&self.outcome, &self.run) {
            (Some(outcome), _) => outcome.succeeded,
            (None, Some(run)) => run.outcome == buckle_core::state::RunOutcome::Succeeded,
            (None, None) => true,
        };
        if succeeded { 0 } else { 1 }
    }

    /// The run as text; `nothing` when there is none.
    pub fn render(&self, out: &mut dyn Write, nothing: &str) {
        match &self.run {
            Some(run) => {
                let _ = writeln!(
                    out,
                    "last run  revision {} · finished {} · {}",
                    run.revision,
                    run.finished_at.format("%Y-%m-%d %H:%M:%S UTC"),
                    serde_json::to_value(run.outcome)
                        .ok()
                        .and_then(|v| v.as_str().map(|s| s.replace('_', " ")))
                        .unwrap_or_default()
                );
            }
            None if self.outcome.is_none() => {
                let _ = writeln!(out, "{nothing}");
                return;
            }
            None => {}
        }
        match &self.outcome {
            Some(outcome) => {
                let _ = writeln!(out);
                let _ = out.write_all(render::render_outcome(outcome).as_bytes());
            }
            None => {
                if let Some(error) = self.run.as_ref().and_then(|r| r.error.as_ref()) {
                    let _ = writeln!(out, "error: {error}");
                }
                let _ = writeln!(
                    out,
                    "(no step detail was kept for this run; the next apply keeps it)"
                );
            }
        }
    }
}

/// The agent's socket when `status` should ask the agent: one is set up on
/// this host and the caller named no directory to read instead.
fn status_agent(args: &StatusArgs) -> buckle_core::Result<Option<PathBuf>> {
    if args.config.is_some() || args.state_dir.is_some() || !cfg!(unix) {
        return Ok(None);
    }
    args.agent.find()
}

pub async fn status(args: StatusArgs) -> buckle_core::Result<i32> {
    match status_agent(&args)? {
        Some(socket) => via_agent::status(&socket, args.output, &mut std::io::stdout()).await,
        None => status_to(args, &mut std::io::stdout()),
    }
}

/// Prints the report of the last apply on this host (by `buckle apply` or
/// the agent) from the state directory. Exits 1 when that run did not
/// succeed.
pub(crate) fn status_to(args: StatusArgs, out: &mut dyn Write) -> buckle_core::Result<i32> {
    let state_dir = args
        .state_dir
        .unwrap_or_else(|| PathBuf::from(default_state_dir()));
    let store = FileStateStore::new(state_dir.join("state.cbor"));
    let mut state = store.load()?;
    let last = LastRun {
        run: state.runs.pop(),
        outcome: store.load_last_run()?,
    };
    if args.output == OutputFormat::Json {
        let _ = writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(
                &serde_json::json!({ "run": last.run, "outcome": last.outcome })
            )
            .unwrap_or_default()
        );
    } else {
        last.render(
            out,
            &format!("no run is recorded in {}", state_dir.display()),
        );
    }
    Ok(last.exit_code())
}

pub async fn health(args: HealthArgs) -> buckle_core::Result<i32> {
    if args.local.config.is_none() {
        if args.local.select.is_some() {
            return Err(buckle_core::error::user(
                "--select only applies to `buckle health` with a configuration directory.",
                &["Pass --unit NAME to check some of the agent's units, or add --config DIR."],
            ));
        }
        let (out, notes) = (&mut std::io::stdout(), &mut std::io::stderr());
        let modules = args.modules.clone();
        return via_agent::health(&args.agent, modules, args.local.output, out, notes).await;
    }
    health_to(args, &mut std::io::stdout()).await
}

pub(crate) async fn health_to(args: HealthArgs, out: &mut dyn Write) -> buckle_core::Result<i32> {
    let local = Local::load(&args.local, "health").await?;
    let modules = (!args.modules.is_empty()).then_some(args.modules.as_slice());
    let report = Engine::health(&local.inputs, HealthScope::Manual, modules).await?;
    match args.local.output {
        OutputFormat::Text => {
            let _ = out.write_all(render::render_health(&report, &[]).as_bytes());
        }
        OutputFormat::Json => {
            let _ = writeln!(
                out,
                "{}",
                serde_json::to_string_pretty(&report).unwrap_or_default()
            );
        }
    }
    Ok(if report.healthy(&[]) { 0 } else { 1 })
}

pub async fn facts(args: FactsArgs) -> buckle_core::Result<i32> {
    facts_to(args, &mut std::io::stdout()).await
}

pub(crate) async fn facts_to(args: FactsArgs, out: &mut dyn Write) -> buckle_core::Result<i32> {
    buckle_std::ensure_linked();
    let system = real_system(None)?;
    let cx = Cx {
        mode: Mode::Plan,
        host: Arc::new(HostContext::new(HostIdentity {
            id: system.hostname(),
            labels: Labels::new(),
        })),
        system,
        templater: Arc::new(buckle_core::template::Templater::new()),
        source: Arc::new(EmptySource),
        module: "facts".into(),
        secrets: Arc::new(SecretStore::new()),
        waived_checks: Arc::new(Vec::new()),
        previous: None,
        clusters: None,
        progress: Default::default(),
    };
    for provider in &args.providers {
        if !buckle_core::facts::registry().contains_key(provider.as_str()) {
            return Err(buckle_core::error::user(
                format!("'{provider}' is not a fact provider this Buckle knows about."),
                &["Run `buckle catalog` to list the available providers."],
            ));
        }
    }
    let only = (!args.providers.is_empty()).then_some(args.providers.as_slice());
    let mut facts = Facts::new();
    let errors = buckle_core::facts::collect(&cx, &mut facts, only, true).await;
    for error in &errors {
        eprintln!(
            "warning: fact provider '{}' failed: {}",
            error.provider, error.message
        );
    }
    let _ = writeln!(
        out,
        "{}",
        serde_json::to_string_pretty(&facts.tree).unwrap_or_default()
    );
    Ok(0)
}

pub async fn validate(args: ValidateArgs) -> buckle_core::Result<i32> {
    validate_to(args, &mut std::io::stdout()).await
}

pub(crate) async fn validate_to(
    args: ValidateArgs,
    out: &mut dyn Write,
) -> buckle_core::Result<i32> {
    buckle_std::ensure_linked();
    let loaded = buckle_core::engine::loader::load_dir(&args.config, RevisionId::new(WORKING_TREE));
    let revision = match loaded {
        Ok(revision) => revision,
        // What is wrong with the files is what the command reports, one
        // problem a line like the rest, for editors and CI to read.
        Err(e) if e.is(buckle_core::error::Kind::User) => {
            for problem in buckle_core::engine::loader::problems(&e) {
                let _ = writeln!(out, "error: {problem}");
            }
            let _ = writeln!(out, "\n{}", e.advice().join("\n"));
            return Ok(1);
        }
        Err(e) => return Err(e),
    };
    let mut report = buckle_core::engine::validate(&revision)?;
    let labels: Labels = args
        .labels
        .iter()
        .map(|(k, v)| (k.clone(), label_value(v)))
        .collect();
    let mut summaries = Vec::new();
    if report.is_ok() {
        for path in &args.facts {
            let facts = load_facts_file(path)?;
            let host = HostIdentity {
                id: path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "validate".into()),
                labels: labels.clone(),
            };
            let (mut with_facts, summary) =
                buckle_core::engine::validate_host(&revision, &host, &facts).await?;
            if let Some(summary) = summary {
                summaries.push((path.clone(), summary));
            }
            for issue in with_facts
                .errors
                .iter_mut()
                .chain(with_facts.warnings.iter_mut())
            {
                issue.location = format!("{} ({})", issue.location, path.display());
            }
            report.merge(with_facts);
        }
    }
    let _ = write!(out, "{report}");
    for (path, s) in &summaries {
        let list = |v: &[String]| {
            if v.is_empty() {
                "none".to_owned()
            } else {
                v.join(", ")
            }
        };
        let _ = writeln!(
            out,
            "host {} ({}): groups {}; selected {}",
            s.host,
            path.display(),
            list(&s.groups),
            list(&s.selected)
        );
        if !s.conditional.is_empty() {
            let _ = writeln!(
                out,
                "  decided on the host after a provider applies: {}",
                s.conditional.join(", ")
            );
        }
        for i in &s.indeterminate {
            let _ = writeln!(out, "  indeterminate: {} ({})", i.module, i.reason);
        }
    }
    let units = revision.modules.len() + revision.workloads.len() + revision.stacks.len();
    let _ = writeln!(
        out,
        "{units} unit{} in {}: {} error{}, {} warning{}",
        if units == 1 { "" } else { "s" },
        args.config.display(),
        report.errors.len(),
        if report.errors.len() == 1 { "" } else { "s" },
        report.warnings.len(),
        if report.warnings.len() == 1 { "" } else { "s" },
    );
    let outside = revision
        .workloads
        .iter()
        .filter_map(|w| match w.config.kind {
            ClusterKind::Outside(driver) => Some(driver.as_str()),
            _ => None,
        });
    let outside: BTreeSet<&str> = outside.collect();
    if !outside.is_empty() {
        let drivers: Vec<&str> = outside.into_iter().collect();
        let _ = writeln!(
            out,
            "The `spec` of each unit under {}/ was not checked: the server does that, with the schema of the plugin.",
            drivers.join("/, ")
        );
    }
    Ok(if report.is_ok() { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use buckle_core::plan::{Diff, Plan, Planned};
    use buckle_core::task::{Applied, Task};
    use rstest::rstest;
    use serde::{Deserialize, Serialize};

    /// A read-only test kind: plans a create when the path is missing.
    #[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
    struct Spec {
        path: String,
    }

    struct CliTestFile;

    #[async_trait]
    impl Task for CliTestFile {
        type Spec = Spec;
        const KIND: &'static str = "cli.test_file";
        fn key(spec: &Spec) -> String {
            spec.path.clone()
        }
        async fn plan(&self, cx: &Cx, spec: &Spec) -> buckle_core::Result<Planned> {
            Ok(match cx.system.stat(Path::new(&spec.path)).await? {
                Some(_) => Planned::NoOp,
                None => Planned::change(Diff::Create {
                    summary: format!("create {}", spec.path),
                    preview: None,
                }),
            })
        }
        async fn apply(&self, _cx: &Cx, spec: &Spec, _p: &Planned) -> buckle_core::Result<Applied> {
            Ok(Applied::changed(format!("created {}", spec.path)))
        }
    }

    buckle_core::register_task!(CliTestFile);

    fn fixtures() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures")
    }

    /// Writes a small configuration tree using the test kind.
    fn write_config(dir: &Path, task_kind: &str) {
        std::fs::write(
            dir.join("buckle.yaml"),
            "version: 3\nfleet:\n  groups:\n    home: 'target.labels.site == \"home\"'\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("host/alpha")).unwrap();
        std::fs::create_dir_all(dir.join("host/beta")).unwrap();
        std::fs::write(
            dir.join("host/alpha/unit.yaml"),
            format!(
                "spec:\n  tasks:\n    - {task_kind}: {{ path: '{}/alpha-{{{{ target.facts.arch }}}}.txt' }}\n",
                dir.display()
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("host/beta/unit.yaml"),
            format!(
                "needs: [host/alpha]\nwhen: 'target.facts.os.family == \"debian\"'\nspec:\n  tasks:\n    - {task_kind}: {{ path: '{}/beta.txt' }}\n",
                dir.display()
            ),
        )
        .unwrap();
    }

    fn local_args(dir: &Path, output: OutputFormat) -> LocalArgs {
        LocalArgs {
            config: Some(dir.to_path_buf()),
            host_id: Some("test-host".into()),
            labels: parse_labels("site=home,canary=true").unwrap(),
            select: None,
            state_dir: dir.join("state"),
            output,
            facts: Some(fixtures().join("facts/debian-arm64.json")),
        }
    }

    #[rstest]
    #[case("", &[])]
    #[case("a=1", &[("a", "1")])]
    #[case("a=1, b = two", &[("a", "1"), ("b", "two")])]
    fn labels_parse_as_key_value_pairs(#[case] input: &str, #[case] expected: &[(&str, &str)]) {
        let parsed = parse_labels(input).unwrap();
        let expected: BTreeMap<String, String> = expected
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        assert_eq!(parsed, expected);
    }

    #[test]
    fn labels_without_equals_are_rejected() {
        assert!(parse_labels("oops").is_err());
    }

    #[rstest]
    #[case("true", serde_json::json!(true))]
    #[case("42", serde_json::json!(42))]
    #[case("worker", serde_json::json!("worker"))]
    #[case("1.5", serde_json::json!(1.5))]
    fn label_values_are_typed_scalars(#[case] raw: &str, #[case] expected: serde_json::Value) {
        assert_eq!(label_value(raw), expected);
    }

    #[tokio::test]
    async fn plan_text_lists_modules_and_the_summary_line() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), "cli.test_file");
        let mut out = Vec::new();
        let code = plan_to(
            PlanArgs {
                local: local_args(dir.path(), OutputFormat::Text),
                agent: Default::default(),
            },
            &mut out,
        )
        .await
        .unwrap_or_else(|e| panic!("{}", e.message()));
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 2, "a plan with changes exits 2:\n{text}");
        assert!(text.contains("host  test-host"), "{text}");
        assert!(
            text.contains("facts  os=debian/bookworm arch=aarch64"),
            "{text}"
        );
        assert!(
            text.contains("selected  alpha beta    (2 of 2 units)"),
            "{text}"
        );
        assert!(text.contains("\nalpha\n"), "{text}");
        assert!(text.contains("beta    needs: alpha"), "{text}");
        assert!(text.contains("alpha-aarch64.txt"), "{text}");
        assert!(
            text.contains(
                "summary  2 units changed · 2 changes · 0 removals · 0 deferred · plan digest "
            ),
            "{text}"
        );
    }

    #[tokio::test]
    async fn plan_json_parses_as_a_plan() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), "cli.test_file");
        let mut out = Vec::new();
        let code = plan_to(
            PlanArgs {
                local: local_args(dir.path(), OutputFormat::Json),
                agent: Default::default(),
            },
            &mut out,
        )
        .await
        .unwrap_or_else(|e| panic!("{}", e.message()));
        assert_eq!(code, 2);
        let plan: Plan = serde_json::from_slice(&out).expect("valid plan JSON");
        let names: Vec<&str> = plan.modules.iter().map(|m| m.module.as_str()).collect();
        assert_eq!(names, vec!["alpha", "beta"]);
        assert_eq!(plan.host, "test-host");
        assert_eq!(plan.changes(), 2);
    }

    #[tokio::test]
    async fn plan_exits_zero_when_nothing_would_change() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), "cli.test_file");
        std::fs::write(dir.path().join("alpha-aarch64.txt"), "").unwrap();
        std::fs::write(dir.path().join("beta.txt"), "").unwrap();
        let mut out = Vec::new();
        let code = plan_to(
            PlanArgs {
                local: local_args(dir.path(), OutputFormat::Text),
                agent: Default::default(),
            },
            &mut out,
        )
        .await
        .unwrap();
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&out));
    }

    /// A unit that could not be planned is not "nothing would change".
    #[tokio::test]
    async fn a_unit_that_cannot_be_planned_fails_the_plan() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), "cli.test_file");
        std::fs::write(dir.path().join("alpha-aarch64.txt"), "").unwrap();
        std::fs::write(
            dir.path().join("host/beta/unit.yaml"),
            "vars: { at: '{{ target.labels.rack | upper }}' }\nspec:\n  tasks:\n    - cli.test_file: { path: '{{ vars.at }}' }\n",
        )
        .unwrap();
        let mut out = Vec::new();
        let code = plan_to(
            PlanArgs {
                local: local_args(dir.path(), OutputFormat::Text),
                agent: Default::default(),
            },
            &mut out,
        )
        .await
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("beta  could not be planned"), "{text}");
    }

    #[tokio::test]
    async fn a_selector_over_a_name_that_does_not_exist_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), "cli.test_file");
        let mut local = local_args(dir.path(), OutputFormat::Text);
        local.select = Some("module.name == \"alpha\"".into());
        let args = PlanArgs {
            local,
            agent: Default::default(),
        };
        let err = plan_to(args, &mut Vec::new()).await.unwrap_err();
        assert!(err.message().contains("module.name"), "{}", err.message());
    }

    #[tokio::test]
    async fn validate_reports_unknown_kinds_and_passes_good_configs() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), "no.such_kind");
        let mut out = Vec::new();
        let code = validate_to(
            ValidateArgs {
                config: dir.path().to_path_buf(),
                facts: vec![],
                labels: BTreeMap::new(),
            },
            &mut out,
        )
        .await
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("no.such_kind"), "{text}");
        assert!(
            text.contains("host/alpha/unit.yaml spec.tasks[0]"),
            "{text}"
        );

        let good = tempfile::tempdir().unwrap();
        write_config(good.path(), "cli.test_file");
        let mut out = Vec::new();
        let code = validate_to(
            ValidateArgs {
                config: good.path().to_path_buf(),
                facts: vec![
                    fixtures().join("facts/debian-arm64.json"),
                    fixtures().join("facts/ubuntu-amd64.json"),
                ],
                labels: BTreeMap::new(),
            },
            &mut out,
        )
        .await
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("0 errors"), "{text}");
    }

    #[tokio::test]
    async fn validate_says_what_only_the_server_can_check() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "version: 3\nfleet:\n  targets:\n    pad: { driver: notes, served_by: 'plugin.host == \"pi\"' }\n";
        std::fs::write(dir.path().join("buckle.yaml"), yaml).unwrap();
        std::fs::create_dir_all(dir.path().join("notes/hello")).unwrap();
        std::fs::write(
            dir.path().join("notes/hello/unit.yaml"),
            "spec: { anything: 1 }\n",
        )
        .unwrap();
        let args = ValidateArgs {
            config: dir.path().to_path_buf(),
            facts: Vec::new(),
            labels: BTreeMap::new(),
        };
        let mut out = Vec::new();
        let code = validate_to(args, &mut out).await.unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("under notes/ was not checked"), "{text}");
    }

    #[tokio::test]
    async fn validate_applies_labels_to_every_fixture_and_reports_groups() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("buckle.yaml"),
            "version: 3\nfleet:\n  groups:\n    canary: 'target.labels.canary == true'\n    rack3: 'target.labels.rack == 3'\n    named: 'target.labels.name == \"3\"'\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("host/canaried")).unwrap();
        std::fs::write(
            dir.path().join("host/canaried/unit.yaml"),
            "when: 'target.groups contains \"canary\"'\n",
        )
        .unwrap();
        let mut out = Vec::new();
        let code = validate_to(
            ValidateArgs {
                config: dir.path().to_path_buf(),
                facts: vec![
                    fixtures().join("facts/debian-arm64.json"),
                    fixtures().join("facts/ubuntu-amd64.json"),
                ],
                labels: parse_labels("canary=true,rack=3,name=\"3\"").unwrap(),
            },
            &mut out,
        )
        .await
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert_eq!(
            text.matches("groups canary, rack3, named; selected canaried")
                .count(),
            2,
            "labels apply to every fixture, typed: {text}"
        );
    }

    #[tokio::test]
    async fn plan_refuses_an_invalid_selector_and_a_missing_facts_file() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), "cli.test_file");
        let mut args = local_args(dir.path(), OutputFormat::Text);
        args.select = Some("target.labels.role ==".into());
        let err = plan_to(
            PlanArgs {
                local: args,
                agent: Default::default(),
            },
            &mut Vec::new(),
        )
        .await
        .unwrap_err();
        assert!(err.is(buckle_core::error::Kind::User));
        assert!(err.message().contains("selector"), "{}", err.message());

        let mut args = local_args(dir.path(), OutputFormat::Text);
        args.facts = Some(dir.path().join("missing.json"));
        let err = plan_to(
            PlanArgs {
                local: args,
                agent: Default::default(),
            },
            &mut Vec::new(),
        )
        .await
        .unwrap_err();
        assert!(err.is(buckle_core::error::Kind::User));
    }

    /// Plans the shipped sample configuration with the standard library's kinds.
    /// `sysctl.param` probes the host with the `sysctl` binary, so this only
    /// runs where that exists.
    #[tokio::test]
    #[ignore = "needs the `sysctl` binary on PATH (sysctl.param probes the live value)"]
    async fn plan_renders_the_minimal_fixture() {
        let dir = tempfile::tempdir().unwrap();
        let mut args = local_args(&fixtures().join("config/minimal"), OutputFormat::Text);
        args.state_dir = dir.path().join("state");
        let mut out = Vec::new();
        let code = plan_to(
            PlanArgs {
                local: args,
                agent: Default::default(),
            },
            &mut out,
        )
        .await
        .unwrap_or_else(|e| panic!("{}", e.message()));
        let text = String::from_utf8(out).unwrap();
        assert!(code == 0 || code == 2, "{text}");
        assert!(text.contains("\nmotd\n"), "{text}");
        assert!(text.contains("sysctl    needs: motd"), "{text}");
        assert!(text.contains("summary  "), "{text}");
    }

    #[test]
    fn a_state_directory_holding_a_host_token_belongs_to_an_enrolled_agent() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!agent_enrolled(dir.path()));
        std::fs::write(dir.path().join("token"), "host-token").unwrap();
        assert!(agent_enrolled(dir.path()));
    }

    fn status_args(dir: &Path) -> StatusArgs {
        StatusArgs {
            config: None,
            state_dir: Some(dir.to_path_buf()),
            output: OutputFormat::Text,
            agent: Default::default(),
        }
    }

    #[test]
    fn status_without_a_recorded_run_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        assert_eq!(status_to(status_args(dir.path()), &mut out).unwrap(), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("no run is recorded"), "{text}");
    }

    #[test]
    fn status_prints_the_last_runs_report_from_the_state_store() {
        use buckle_core::engine::{
            ApplyOutcome, ModuleOutcome, ModuleStatus, StepOutcome, StepState,
        };
        let dir = tempfile::tempdir().unwrap();
        let store = FileStateStore::new(dir.path().join("state.cbor"));
        let mut state = buckle_core::state::State::default();
        state.push_run(
            buckle_core::state::RunRecord {
                revision: RevisionId::new("working-tree"),
                plan_digest: buckle_core::Digest::of(b"p"),
                started_at: chrono::Utc::now(),
                finished_at: chrono::Utc::now(),
                outcome: buckle_core::state::RunOutcome::Failed,
                changes: 0,
                removals: 0,
                failed_module: Some("swap".into()),
                rolled_back_modules: vec![],
                error: Some("module 'swap': mkswap failed".into()),
            },
            50,
        );
        store.save(&state).unwrap();
        let failed = StepOutcome {
            id: "command.run[mkswap /swap]".into(),
            kind: "command.run".into(),
            name: None,
            summary: "run `mkswap /swap`".into(),
            state: StepState::Failed,
            result: None,
            output: None,
            started_at: None,
            finished_at: None,
            duration_ms: Some(30),
            error_detail: Some(
                buckle_core::error::ErrorReport::user("mkswap failed")
                    .with_causes(["exit status 1"])
                    .with_advice(["Check the size of /swap."]),
            ),
        };
        store
            .save_last_run(&ApplyOutcome {
                plan_digest: buckle_core::Digest::of(b"p"),
                succeeded: false,
                changes: 0,
                removals: 0,
                duration_ms: 30,
                module_results: vec![ModuleOutcome {
                    steps: vec![failed],
                    ..ModuleOutcome::new("swap", ModuleStatus::Failed)
                }],
                failed_module: Some("swap".into()),
                rolled_back_modules: vec![],
                not_started: vec![],
                health: None,
                error: Some("module 'swap': mkswap failed".into()),
                error_detail: None,
                removals_run: vec![],
                started_at: None,
                finished_at: None,
                reboot: None,
                cut: false,
            })
            .unwrap();
        let mut out = Vec::new();
        assert_eq!(status_to(status_args(dir.path()), &mut out).unwrap(), 1);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.starts_with("last run  revision working-tree"),
            "{text}"
        );
        assert!(text.contains("· failed"), "{text}");
        assert!(text.contains("swap  FAILED"), "{text}");
        assert!(text.contains("  ✗ command.run[mkswap /swap]"), "{text}");
        assert!(text.contains("      caused by: exit status 1\n      to fix:\n        • Check the size of /swap.\n"), "{text}");
    }
}
