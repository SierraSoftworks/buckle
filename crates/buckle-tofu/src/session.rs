//! One run of one stack.

use crate::apply::Tracker;
use crate::backend::{self, Backend, StateStore};
use crate::diagnostics::{Diagnostic, Line};
use crate::encryption;
use crate::exec::{self, End, Exit, Invocation};
use crate::outputs;
use crate::plan::{Shown, TofuPlan};
use crate::tofu::Tofu;
use crate::workdir::WorkDir;
use buckle_core::engine::{ApplyEvent, LoadedStack, ModuleOutcome, StackInputs};
use buckle_core::plan::{Plan, RevisionId};
use buckle_core::secrets::redact::Redactor;
use buckle_core::secrets::sinks::{ApiSink, ProcessEnvSink, Sink};
use buckle_core::secrets::{InstallKey, Rendered, Secret, SecretStore, Sensitive};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const LOCK_FILE: &str = ".terraform.lock.hcl";
const PLAN_FILE: &str = "buckle.tfplan";
/// Where OpenTofu leaves a state its backend refused.
const UNSAVED: &str = "errored.tfstate";

/// How long a command that only reads or moves state may take.
const SHORT: Duration = Duration::from_secs(5 * 60);

/// What a run needs beside the stack.
pub struct Settings {
    pub tofu: Tofu,
    /// Every secret the run was given, for scrubbing.
    pub secrets: Arc<SecretStore>,
    /// What state and plans are encrypted with.
    pub state_key: Secret,
    pub state: Arc<dyn StateStore>,
    /// Where the run's private directory is made: one every user may enter.
    pub base: PathBuf,
    /// Interrupts OpenTofu, which then finishes what is in flight and saves
    /// its state.
    pub cancel: CancellationToken,
}

/// A stack's plan, with the file OpenTofu applies it from.
pub struct Planned {
    pub plan: Plan,
    tofu: TofuPlan,
    /// Hides what the plan marks as sensitive, too.
    redactor: Redactor,
}

impl std::fmt::Debug for Planned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Planned").field("plan", &self.plan).finish()
    }
}

impl Planned {
    pub fn changes(&self) -> usize {
        self.plan.modules.iter().map(|m| m.changes()).sum()
    }
}

/// How an apply ended.
#[derive(Debug)]
pub struct Applied {
    pub outcome: ModuleOutcome,
    pub error: Option<buckle_core::Error>,
    /// What the stack publishes, once all of it applied: its outputs, and
    /// the values of the sensitive ones.
    pub outputs: Option<SecretStore>,
    /// See [`Session::resources`].
    pub resources: Option<Vec<String>>,
}

/// One run: the stack's files in a private directory, OpenTofu's backend,
/// and its environment. Dropping it removes the directory.
pub struct Session {
    settings: Settings,
    /// The stack's name; `None` for a session that only moves state.
    stack: Option<String>,
    revision: RevisionId,
    timeouts: buckle_core::model::StackTimeouts,
    dir: WorkDir,
    root: PathBuf,
    /// Holds secrets.
    env: BTreeMap<String, String>,
    redactor: Redactor,
    fingerprints: InstallKey,
    _backend: Backend,
}

impl Session {
    /// Prepares a run of `stack`: copies its files, and has OpenTofu fetch
    /// the providers its lock file names.
    pub async fn open(
        settings: Settings,
        stack: &LoadedStack,
        revision: RevisionId,
        inputs: &StackInputs,
    ) -> buckle_core::Result<Session> {
        let name = &stack.config.name;
        let root = PathBuf::from(stack.config.path().to_string());
        let mut session = Self::prepare(settings, root.clone(), revision).await?;
        session.stack = Some(name.clone());
        session.timeouts = stack.config.timeouts.clone();
        session
            .env
            .extend(inputs.env.iter().map(|(k, v)| (k.clone(), reveal(v))));
        session.env.extend(
            inputs
                .vars
                .iter()
                .map(|(k, v)| (format!("TF_VAR_{k}"), reveal(v))),
        );
        session.dir.copy(&*stack.source, &stack.tree).await?;
        let locked = stack.tree.contains(&root.join(LOCK_FILE));
        session.start(locked).await?;
        Ok(session)
    }

    /// A session with no stack in it, to import or export state. It needs
    /// neither the stack's files nor its providers.
    pub async fn state_only(settings: Settings) -> buckle_core::Result<Session> {
        let session =
            Self::prepare(settings, PathBuf::from("state"), RevisionId::new("state")).await?;
        session.start(false).await?;
        Ok(session)
    }

    async fn prepare(
        settings: Settings,
        root: PathBuf,
        revision: RevisionId,
    ) -> buckle_core::Result<Session> {
        let mut env = BTreeMap::new();
        env.insert(
            "TF_ENCRYPTION".to_owned(),
            encryption::config(&settings.state_key)?,
        );
        let backend = Backend::start(settings.state.clone()).await?;
        env.extend(backend.env());
        let dir = WorkDir::create(&settings.base)?;
        dir.write(&root.join(backend::FILE), backend::CONTENT.as_bytes())?;
        let mut known = (*settings.secrets).clone();
        known.insert(settings.state_key.clone());
        Ok(Session {
            stack: None,
            revision,
            timeouts: Default::default(),
            root: dir.repo().join(root),
            dir,
            env,
            redactor: Redactor::new(&known),
            fingerprints: encryption::fingerprint_key(&settings.state_key),
            settings,
            _backend: backend,
        })
    }

    /// `tofu init`. With a lock file, only the providers it names are taken.
    async fn start(&self, locked: bool) -> buckle_core::Result<()> {
        self.dir.hand_over()?;
        let mut args = vec!["init", "-json", "-input=false"];
        if locked {
            args.push("-lockfile=readonly");
        }
        let (exit, errors, _) = self.diagnosed(&args, self.timeouts.plan).await?;
        self.check("init", &exit, &errors, self.timeouts.plan)
            .map_err(|e| {
                buckle_core::error::wrap_user(
                    e,
                    "OpenTofu could not prepare the stack.",
                    &[
                        "If it is a provider's checksum, run `tofu providers lock` in the stack's directory with a `-platform` for each host of its runner, and commit the lock file.",
                    ],
                )
            })
    }

    /// Plans the stack: what applying its configuration now would change.
    /// With `destroy`, what removing all of it would.
    pub async fn plan(&self, destroy: bool) -> buckle_core::Result<Planned> {
        let stack = self.stack()?;
        let out = format!("-out={PLAN_FILE}");
        let mut args = vec!["plan", "-json", "-input=false", "-lock=false", &out];
        if destroy {
            args.push("-destroy");
        }
        let limit = self.timeouts.plan;
        let (exit, errors, warnings) = self.diagnosed(&args, limit).await?;
        self.check("plan", &exit, &errors, limit)?;

        let json = self.print(&["show", "-json", PLAN_FILE]).await?;
        let tofu = TofuPlan::parse(&json).ok_or_else(|| self.unreadable("plan"))?;
        let mut known = (*self.settings.secrets).clone();
        known.insert(self.settings.state_key.clone());
        let redactor = Redactor::new(&tofu.sensitive_values(&known, &self.fingerprints));
        let module = tofu.module_plan(
            stack,
            &Shown {
                declared: &self.redactor,
                redactor: &redactor,
                key: &self.fingerprints,
            },
        );
        let mut plan = Plan::new(
            self.revision.clone(),
            stack,
            vec![module],
            Vec::new(),
            Vec::new(),
        );
        plan.warnings = warnings.iter().map(|d| d.line(&redactor)).collect();
        plan.warnings.extend(tofu.drift_warnings());
        plan.warnings.dedup();
        Ok(Planned {
            plan,
            tofu,
            redactor,
        })
    }

    /// Applies `planned`, exactly as planned: OpenTofu refuses it if the
    /// state has moved on. `events` gets each step's progress as it happens.
    pub async fn apply(&self, planned: &Planned, events: &mpsc::Sender<ApplyEvent>) -> Applied {
        let empty = buckle_core::plan::ModulePlan {
            module: self.stack.clone().unwrap_or_default(),
            needs: Vec::new(),
            steps: Vec::new(),
            handlers: Vec::new(),
            provides_facts: Vec::new(),
        };
        let module = planned.plan.modules.first().unwrap_or(&empty);
        let mut tracker = Tracker::new(module, &planned.tofu, &planned.redactor);
        let _ = events.send(tracker.start()).await;
        let limit = self.timeouts.apply;
        let args = ["apply", "-json", "-input=false", "-lock=false", PLAN_FILE];
        // The events are only a view of the run: a reader that has gone, or
        // cannot keep up, does not hold OpenTofu back.
        let (send, mut receive) = mpsc::unbounded_channel();
        let forward = async {
            while let Some(event) = receive.recv().await {
                let _ = events.send(event).await;
            }
        };
        let run = async {
            let result = self
                .tofu(&args, limit, &mut |line| {
                    if let Some(event) = tracker.line(line) {
                        let _ = send.send(event);
                    }
                })
                .await;
            drop(send);
            result
        };
        let (result, ()) = tokio::join!(run, forward);
        let mut failed = match result {
            Ok(exit) => self.check("apply", &exit, &[], limit).err(),
            Err(e) => Some(e),
        };
        if let Err(e) = self.rescue().await {
            failed = Some(e);
        }
        let mut outputs = None;
        if failed.is_none() {
            match self.outputs().await {
                Ok(published) => outputs = Some(published),
                Err(e) => failed = Some(e),
            }
        }
        let resources = self.resources().await;
        let (rest, outcome, error) = tracker.end(failed);
        for event in rest {
            let _ = events.send(event).await;
        }
        Applied {
            outcome,
            error,
            outputs,
            resources,
        }
    }

    /// The outputs in the state, as of the last apply.
    pub async fn outputs(&self) -> buckle_core::Result<SecretStore> {
        let json = self.print(&["output", "-json"]).await?;
        outputs::parse(self.stack()?, &json, &self.redactor, &self.fingerprints)
            .ok_or_else(|| self.unreadable("outputs"))
    }

    /// The addresses of the resources in the state, less data sources;
    /// `None` when OpenTofu does not say. They are for people to read, so
    /// nothing fails for want of them.
    pub async fn resources(&self) -> Option<Vec<String>> {
        match self.print(&["state", "list"]).await {
            Ok(listed) => Some(
                listed
                    .lines()
                    .filter(|a| !a.is_empty() && !is_data(a))
                    .map(|a| self.redactor.redact(a).into_inner())
                    .collect(),
            ),
            Err(error) => {
                tracing::warn!(error = %error.description(), "the stack's resources could not be listed");
                None
            }
        }
    }

    /// The decrypted state, for an operator who asked for it.
    pub async fn pull(&self) -> buckle_core::Result<Sensitive<String>> {
        let state = self.print(&["state", "pull"]).await?;
        Ok(ApiSink.receive(state))
    }

    /// Takes over a state kept elsewhere (Terraform Cloud's, a local file):
    /// OpenTofu checks it, encrypts it and saves it as the stack's own.
    pub async fn push(&self, state: &[u8]) -> buckle_core::Result<()> {
        const FILE: &str = "import.tfstate";
        let path = self.root.join(FILE);
        self.dir
            .write(path.strip_prefix(self.dir.repo()).unwrap_or(&path), state)?;
        self.dir.hand_over()?;
        self.print(&["state", "push", "-lock=false", FILE])
            .await
            .map(|_| ())
    }

    fn stack(&self) -> buckle_core::Result<&str> {
        self.stack.as_deref().ok_or_else(|| {
            buckle_core::error::system(
                "This run only moves state, and has no stack to plan.",
                &["Please report this."],
            )
        })
    }

    /// Saves the state OpenTofu wrote to a file because its backend turned
    /// it down.
    async fn rescue(&self) -> buckle_core::Result<()> {
        let Ok(state) = tokio::fs::read(self.root.join(UNSAVED)).await else {
            return Ok(());
        };
        let encrypted = serde_json::from_slice::<serde_json::Value>(&state)
            .is_ok_and(|v| v.get("encrypted_data").is_some());
        if encrypted {
            self.settings.state.write(state).await?;
            tracing::warn!("a state OpenTofu could not save at first was saved afterwards");
            return Ok(());
        }
        Err(buckle_core::error::system(
            "OpenTofu could not save the stack's state.",
            &[
                "Compare the stack with what exists before applying it again: the last apply's changes are not recorded.",
            ],
        ))
    }

    /// Runs a command for what it prints.
    async fn print(&self, args: &[&str]) -> buckle_core::Result<String> {
        let mut out = String::new();
        let exit = self
            .tofu(args, SHORT, &mut |line| {
                out.push_str(line);
                out.push('\n');
            })
            .await?;
        self.check(args[0], &exit, &[], SHORT)?;
        Ok(out)
    }

    /// Runs a command that reports in `-json`, keeping its errors and
    /// warnings.
    async fn diagnosed(
        &self,
        args: &[&str],
        limit: Duration,
    ) -> buckle_core::Result<(Exit, Vec<Diagnostic>, Vec<Diagnostic>)> {
        let found = Mutex::new(Vec::new());
        let exit = self
            .tofu(args, limit, &mut |line| {
                if let Some(d) = Line::parse(line).and_then(|l| l.diagnostic) {
                    found.lock().unwrap_or_else(|e| e.into_inner()).push(d);
                }
            })
            .await?;
        let (errors, warnings) = found
            .into_inner()
            .unwrap_or_else(|e| e.into_inner())
            .into_iter()
            .partition(Diagnostic::is_error);
        Ok((exit, errors, warnings))
    }

    async fn tofu(
        &self,
        args: &[&str],
        timeout: Duration,
        on_line: &mut (dyn FnMut(&str) + Send),
    ) -> buckle_core::Result<Exit> {
        exec::run(
            Invocation {
                program: &self.settings.tofu.path,
                args,
                dir: &self.root,
                home: self.dir.home(),
                env: &self.env,
                user: self.dir.user(),
                timeout,
                cancel: &self.settings.cancel,
            },
            on_line,
        )
        .await
    }

    /// Why a command failed, if it did: its first error, else what it wrote
    /// to stderr.
    fn check(
        &self,
        command: &str,
        exit: &Exit,
        errors: &[Diagnostic],
        limit: Duration,
    ) -> buckle_core::Result<()> {
        let stderr = self.redactor.redact(exit.stderr.trim()).into_inner();
        let why = match exit.end {
            End::Success => return Ok(()),
            End::Cancelled => {
                return Err(buckle_core::error::user(
                    format!("`tofu {command}` was interrupted."),
                    &["OpenTofu saved what it had done; plan the stack again to go on."],
                ));
            }
            End::TimedOut(_) => {
                return Err(buckle_core::error::user(
                    format!(
                        "`tofu {command}` was interrupted after {} seconds.",
                        limit.as_secs()
                    ),
                    &["Raise the stack's `timeouts` if it needs longer."],
                ));
            }
            End::Failed => format!("`tofu {command}` failed."),
        };
        if let Some(d) = errors.first() {
            return Err(d.error(&self.redactor));
        }
        let advice =
            &["Check the stack's .tf files, and that the host reaches the provider's API."];
        Err(if stderr.is_empty() {
            buckle_core::error::user(why, advice)
        } else {
            buckle_core::error::wrap_user(stderr, why, advice)
        })
    }

    fn unreadable(&self, what: &str) -> buckle_core::Error {
        buckle_core::error::system(
            format!(
                "OpenTofu {} printed a {what} that Buckle cannot read.",
                self.settings.tofu.version
            ),
            &["Please report this, with the version."],
        )
    }
}

/// Whether an address is a data source's: `data.` begins what follows its
/// modules, whose keys (`module.site["a.b"]`) may hold anything.
fn is_data(address: &str) -> bool {
    let mut rest = address;
    while let Some(module) = rest.strip_prefix("module.") {
        let mut quoted = false;
        let mut escaped = false;
        let end = module.find(|c: char| {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                quoted = !quoted;
            } else if c == '.' && !quoted {
                return true;
            }
            false
        });
        match end {
            Some(end) => rest = &module[end + 1..],
            None => return false,
        }
    }
    rest.starts_with("data.")
}

/// The text of a value that goes into OpenTofu's environment.
fn reveal(value: &Rendered) -> String {
    match value {
        Rendered::Plain(text) => text.clone(),
        Rendered::Sensitive(text) => text.expose(ProcessEnvSink.witness()).clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case("cloudflare_dns_record.cname", false)]
    #[case("data.cloudflare_zone.main", true)]
    #[case(r#"module.site["data.example.com"].null_resource.data"#, false)]
    #[case(r#"module.site["a.b"].module.c.data.http.ip"#, true)]
    #[case(r#"module.site["a\".b"].data.http.ip"#, true)]
    fn data_sources_are_told_from_resources(#[case] address: &str, #[case] data: bool) {
        assert_eq!(is_data(address), data);
    }
}
