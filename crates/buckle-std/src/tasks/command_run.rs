//! `command.run`: the escape hatch, kept plannable by idempotency guards.

use super::hostkit::{self, StringOrArgv};
use async_trait::async_trait;
use buckle_core::plan::{Diff, Planned};
use buckle_core::secrets::sinks::ProcessEnvSink;
use buckle_core::secrets::{Rendered, SecretField};
use buckle_core::state::ResourceRecord;
use buckle_core::system::{Command, Output};
use buckle_core::task::{Applied, Artefact, ClusterCredentials, CredentialRequest, Cx, Task};
use buckle_core::{Platforms, Result, error};
use schemars::JsonSchema;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;
use tracing::instrument;

/// Runs a command, guarded so that it only runs when something needs doing.
///
/// ```yaml
/// - command.run:
///     run: ["nomad", "node", "eligibility", "-enable", "-self"]   # argv, or a string run with `sh -c`
///     unless: "nomad node status -self -json | grep -q '\"SchedulingEligibility\": \"eligible\"'"
///     creates: /var/lib/app/initialised     # skip when this path exists
///     only_if: ["test", "-d", "/srv/data"]  # skip unless this exits 0
///     changed_when: "output_contains:created"   # always | never | output_contains:<text> | exit:<code>
///     env:
///       API_TOKEN: "{{ secrets.api_token }}"  # secrets go through the process-environment sink
///     cwd: /srv/app
///     user: deploy                           # run as this account (runuser on Linux, sudo -u on macOS)
///     timeout: 2m
///     remove: ["rm", "-f", "/var/lib/app/initialised"]   # cleanup when the task leaves the config
///     capture: redacted                      # redacted (default) | always | never
///     identity:                              # a cluster credential in the environment
///       cluster: home-nomad                  # an entry of fleet.targets
///       purpose: drain                       # read | deploy | drain (default)
///       env: NOMAD_TOKEN                     # the variable it is passed in (default)
/// ```
///
/// ```yaml
/// - command.run:
///     run: ["vault", "write", "-field=token", "auth/jwt/login", "role=host", "jwt=@/dev/stdin"]
///     identity:
///       audience: vault                      # a fleet.identities entry, instead of `cluster`
///       env: BUCKLE_IDENTITY                 # the variable the token is passed in (default)
/// ```
///
/// **Planning.** `creates` existing, `unless` exiting 0 or `only_if` exiting
/// non-zero all make the plan a no-op. The `unless` and `only_if` probes run in
/// plan mode too, so they must be read-only. A command with none of `creates`,
/// `unless`, `only_if` or `changed_when` is planned as `always runs: <command>`
/// so the author sees the smell; the plan of such a task is never a no-op.
///
/// **Applying.** The command runs and fails the task on a non-zero exit (except
/// when `changed_when: exit:<code>` names that code). `changed_when` decides
/// whether the run counts as a change for handlers: `always` (the default),
/// `never`, `output_contains:<text>` (stdout or stderr) or `exit:<code>`.
///
/// **Secrets.** An `env` value that references `secrets.` is rendered with the
/// real value and handed to the process through the environment sink; it is
/// never rendered into the plan, the logs or the state. When any env value is
/// secret, the command's output is not captured (nor shown in errors) unless
/// `capture: always` is set. By default (`capture: redacted`) stdout and stderr
/// are recorded on the task's tracing span, truncated to 4 KiB each; `never`
/// records nothing.
///
/// **Running as a user.** With `user`, the command, its probes and its cleanup
/// run as that account: through `runuser -u USER --` on Linux (util-linux; the
/// step is blocked while it is missing) and `sudo -u USER` on macOS. The
/// account's `HOME`, `USER` and `SHELL` are set as a login would set them; the
/// task's `env` is passed through. Windows does not support it.
///
/// **Removal.** With `remove`, the cleanup command runs when the task leaves
/// the configuration (in the same `cwd`, as the same `user`, with the
/// non-secret `env`). Without it the removal is reported as "no cleanup
/// defined".
///
/// **Cluster identity.** With `identity`, the agent asks the server for a
/// Buckle-issued identity for the cluster target and `purpose`, exchanges it
/// the way the cluster takes it (a Nomad ACL token through the `buckle` auth
/// method at `api`, else `NOMAD_ADDR`, else `http://127.0.0.1:4646`; the JWT
/// itself for Kubernetes) and passes it to the command and its probes in
/// `env`. It is treated as a secret: never planned, logged or stored, and
/// output is not captured unless `capture: always`. `drain` is granted to the
/// cluster's `nodes` only, `read` and `deploy` to its `executors`. The
/// cleanup command does not receive it. Local runs have no server to ask, so
/// the task fails there.
///
/// **Other identities.** With `identity.audience` in place of `cluster`, the
/// agent asks for a token for that `fleet.identities` entry and passes the
/// JWT itself in `env` (`BUCKLE_IDENTITY` by default), for the command to
/// log in to whatever verifies it (a secrets store's JWT auth). The server
/// issues it to the hosts the entry's `hosts` selects. It carries the host's
/// verified tags and reserved labels, and is handled as the cluster
/// credential is.
///
/// **Resource identity.** The resource is keyed by its rendered command, so editing the
/// command or a var inside it re-keys it (a removal plus an addition). Give a
/// templated command, or one with `remove`, a stable task `id`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    /// The command: an argv list, or a string run with `sh -c`.
    pub run: StringOrArgv,
    /// Skip when this path exists.
    #[serde(default)]
    pub creates: Option<PathBuf>,
    /// A probe that exits 0 when nothing needs doing. Runs in plan mode too.
    #[serde(default)]
    pub unless: Option<StringOrArgv>,
    /// A probe that must exit 0 for the command to run.
    #[serde(default)]
    pub only_if: Option<StringOrArgv>,
    /// `always`, `never`, `output_contains:<text>` or `exit:<code>`.
    #[serde(default)]
    #[schemars(with = "Option<String>")]
    pub changed_when: Option<ChangedWhen>,
    /// Environment variables; values may be templates and may reference secrets
    /// (they are rendered for real and handed over through the environment sink).
    #[serde(default)]
    pub env: BTreeMap<String, SecretField>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    /// Run the command, its probes and its cleanup as this user instead of the agent's account.
    #[serde(default)]
    pub user: Option<String>,
    /// How long the command may run, e.g. `30s` or `5m`.
    #[serde(default, with = "humantime_serde")]
    #[schemars(with = "Option<String>")]
    pub timeout: Option<Duration>,
    /// A cleanup command run when the task is removed from the configuration.
    #[serde(default)]
    pub remove: Option<StringOrArgv>,
    /// Whether output is recorded on the task's span.
    #[serde(default)]
    pub capture: Capture,
    /// A cluster credential, or a token for another audience, passed to the
    /// command and its probes.
    #[serde(default, deserialize_with = "Identity::one_subject")]
    pub identity: Option<Identity>,
}

/// A Buckle-issued identity for the command (`identity`): a credential for
/// `cluster`, or a token for `audience`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    /// The cluster target, as `fleet.targets` names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster: Option<String>,
    /// Instead of `cluster`: an entry of `fleet.identities`, whose token is
    /// passed as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience: Option<String>,
    /// What a cluster credential may do; the cluster's binding rules map it to permissions.
    #[serde(default)]
    pub purpose: Purpose,
    /// The environment variable it is passed in: `NOMAD_TOKEN` for a
    /// cluster credential and `BUCKLE_IDENTITY` for an audience, unless set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    /// `nomad` (default) or `kubernetes`.
    #[serde(default = "Identity::default_kind")]
    #[schemars(with = "String")]
    pub kind: buckle_core::model::ClusterKind,
    /// The cluster API the credential is exchanged at; the local default when unset.
    #[serde(default)]
    pub api: Option<String>,
}

impl Identity {
    /// Parses `identity`, which names a `cluster` or an `audience`, not both.
    fn one_subject<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> std::result::Result<Option<Self>, D::Error> {
        let identity = Option::<Self>::deserialize(d)?;
        match &identity {
            Some(i) if i.cluster.is_some() == i.audience.is_some() => Err(
                serde::de::Error::custom("`identity` names either a `cluster` or an `audience`"),
            ),
            _ => Ok(identity),
        }
    }

    /// What the identity is for: the cluster target, or the audience's name.
    fn subject(&self) -> &str {
        self.cluster
            .as_deref()
            .or(self.audience.as_deref())
            .unwrap_or_default()
    }

    /// The environment variable the command receives it in.
    fn env(&self) -> String {
        match (&self.env, &self.audience) {
            (Some(env), _) => env.clone(),
            (None, Some(_)) => "BUCKLE_IDENTITY".into(),
            (None, None) => "NOMAD_TOKEN".into(),
        }
    }

    fn default_kind() -> buckle_core::model::ClusterKind {
        buckle_core::model::ClusterKind::Nomad
    }
}

/// What a cluster credential may be used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Purpose {
    /// Reading the cluster.
    Read,
    /// Changing what runs in it.
    Deploy,
    /// Draining (and marking ineligible) this host's own node.
    #[default]
    Drain,
}

impl Purpose {
    fn as_str(self) -> &'static str {
        match self {
            Purpose::Read => "read",
            Purpose::Deploy => "deploy",
            Purpose::Drain => "drain",
        }
    }
}

/// How stdout and stderr are recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Capture {
    /// Record output unless the environment carried a secret.
    #[default]
    Redacted,
    /// Record output even if the environment carried a secret.
    Always,
    /// Record nothing.
    Never,
}

/// When a successful run counts as a change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangedWhen {
    Always,
    Never,
    OutputContains(String),
    Exit(i32),
}

impl TryFrom<String> for ChangedWhen {
    type Error = String;

    fn try_from(value: String) -> std::result::Result<Self, String> {
        let value = value.trim();
        match value {
            "always" => Ok(Self::Always),
            "never" => Ok(Self::Never),
            _ => {
                if let Some(text) = value.strip_prefix("output_contains:") {
                    Ok(Self::OutputContains(text.to_owned()))
                } else if let Some(code) = value.strip_prefix("exit:") {
                    code.trim()
                        .parse()
                        .map(Self::Exit)
                        .map_err(|_| format!("'{code}' is not an exit code; use e.g. `exit:2`"))
                } else {
                    Err(format!(
                        "'{value}' is not a valid changed_when; use always, never, output_contains:<text> or exit:<code>"
                    ))
                }
            }
        }
    }
}

impl From<ChangedWhen> for String {
    fn from(value: ChangedWhen) -> Self {
        match value {
            ChangedWhen::Always => "always".into(),
            ChangedWhen::Never => "never".into(),
            ChangedWhen::OutputContains(t) => format!("output_contains:{t}"),
            ChangedWhen::Exit(c) => format!("exit:{c}"),
        }
    }
}

impl Serialize for ChangedWhen {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&String::from(self.clone()))
    }
}

impl<'de> Deserialize<'de> for ChangedWhen {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let raw = String::deserialize(d)?;
        Self::try_from(raw).map_err(serde::de::Error::custom)
    }
}

pub struct CommandRun;
buckle_core::register_task!(CommandRun);

/// What removal needs to run the cleanup later; stored in the record's artefacts.
#[derive(Debug, Serialize, Deserialize)]
struct Cleanup {
    remove: StringOrArgv,
    cwd: Option<PathBuf>,
    #[serde(default)]
    user: Option<String>,
    /// Only the env values that were plain strings; secrets are never persisted.
    env: BTreeMap<String, String>,
}

const CLEANUP_PREFIX: &str = "command.run cleanup: ";
const OUTPUT_CAPTURE_LIMIT: usize = 4096;
const RUNUSER_HINT: &str =
    "it is part of util-linux and is needed to run a command as another user";

/// Wraps `command` so that it runs as `user`: `runuser -u USER -- …` on Linux,
/// `sudo -u USER …` on macOS. The wrapper keeps the cwd, timeout and
/// environment (secret-bearing values included) of the command it wraps.
fn as_user(platform: buckle_core::Platform, user: &str, command: Command) -> Result<Command> {
    super::user_group::valid_name(user)?;
    let mut wrapper = match platform {
        buckle_core::Platform::Linux => Command::new("runuser").args(["-u", user, "--"]),
        buckle_core::Platform::MacOs => Command::new("sudo").args(["-u", user]),
        buckle_core::Platform::Windows => {
            return Err(error::user(
                "`user` is not supported for command.run on Windows.",
                &[
                    "Remove the `user` field, or restrict the task with `when` to Linux and macOS hosts.",
                ],
            ));
        }
    };
    wrapper.args.push(command.program);
    wrapper.args.extend(command.args);
    wrapper.env = command.env;
    wrapper.clear_env = command.clear_env;
    wrapper.cwd = command.cwd;
    wrapper.stdin = command.stdin;
    wrapper.timeout = command.timeout;
    wrapper.sensitive_env = command.sensitive_env;
    Ok(wrapper)
}

/// The program `as_user` needs on this platform, if any.
fn user_wrapper_tool(platform: buckle_core::Platform) -> Option<&'static str> {
    match platform {
        buckle_core::Platform::Linux => Some("runuser"),
        buckle_core::Platform::MacOs => Some("sudo"),
        buckle_core::Platform::Windows => None,
    }
}

/// Whether the plan of this task is "always runs": no guard says when it is done.
pub fn always_runs(spec: &Spec) -> bool {
    spec.creates.is_none()
        && spec.unless.is_none()
        && spec.only_if.is_none()
        && spec.changed_when.is_none()
}

impl CommandRun {
    /// Builds the process for `argv` with the spec's cwd, timeout and environment,
    /// before any `user` wrapper. Secret env values are rendered for real and
    /// injected through the sink.
    fn build(
        &self,
        cx: &Cx,
        spec: &Spec,
        argv: &StringOrArgv,
        credential: Option<&SecretString>,
    ) -> Result<Command> {
        let mut command = argv.to_command(cx.platform())?;
        command.cwd = spec.cwd.clone();
        command.timeout = spec.timeout;
        for (name, field) in &spec.env {
            field.inject_env(&mut command, name.clone(), &cx.templater, &cx.host)?;
        }
        if let (Some(identity), Some(credential)) = (&spec.identity, credential) {
            ProcessEnvSink.inject_credential(&mut command, identity.env(), credential);
        }
        Ok(command)
    }

    /// Checks that the host can obtain the spec's `identity`.
    fn credential_source<'a>(
        cx: &'a Cx,
        identity: &Identity,
    ) -> Result<&'a std::sync::Arc<dyn ClusterCredentials>> {
        cx.clusters.as_ref().ok_or_else(|| {
            error::user(
                format!(
                    "command.run asks for a credential for {}, which only an enrolled agent can obtain.",
                    identity.subject()
                ),
                &["Run it through the Buckle server, or remove `identity` for local runs."],
            )
        })
    }

    /// The spec's cluster credential, when it asks for one.
    async fn credential(&self, cx: &Cx, spec: &Spec) -> Result<Option<SecretString>> {
        let Some(identity) = &spec.identity else {
            return Ok(None);
        };
        let request = CredentialRequest {
            target: identity.subject().to_owned(),
            purpose: match identity.audience {
                Some(_) => "audience".to_owned(),
                None => identity.purpose.as_str().to_owned(),
            },
            kind: identity.kind,
            api: identity.api.clone(),
        };
        Self::credential_source(cx, identity)?
            .credential(&request)
            .await
            .map(Some)
    }

    /// Applies the spec's `user` to a built command.
    fn wrap(&self, cx: &Cx, spec: &Spec, command: Command) -> Result<Command> {
        match &spec.user {
            Some(user) => as_user(cx.platform(), user, command),
            None => Ok(command),
        }
    }

    /// Evaluates `creates`, `unless` and `only_if`; `Some(reason)` means skip.
    async fn skip_reason(
        &self,
        cx: &Cx,
        spec: &Spec,
        credential: Option<&SecretString>,
    ) -> Result<Option<String>> {
        if let Some(path) = &spec.creates
            && cx.system.stat(path).await?.is_some()
        {
            return Ok(Some(format!("{} exists", path.display())));
        }
        if let Some(unless) = &spec.unless {
            let out = self
                .probe(cx, spec, self.build(cx, spec, unless, credential)?)
                .await?;
            if out.success() {
                return Ok(Some(format!("`{}` succeeded", unless.display())));
            }
        }
        if let Some(only_if) = &spec.only_if {
            let out = self
                .probe(cx, spec, self.build(cx, spec, only_if, credential)?)
                .await?;
            if !out.success() {
                return Ok(Some(format!("`{}` did not succeed", only_if.display())));
            }
        }
        Ok(None)
    }

    /// Runs an `unless` / `only_if` probe ([`hostkit::probe_with`]), as the
    /// task's user.
    async fn probe(&self, cx: &Cx, spec: &Spec, command: Command) -> Result<Output> {
        hostkit::probe_with(cx, command, |c| self.wrap(cx, spec, c)).await
    }

    fn changed(spec: &Spec, out: &Output) -> bool {
        match &spec.changed_when {
            None | Some(ChangedWhen::Always) => true,
            Some(ChangedWhen::Never) => false,
            Some(ChangedWhen::OutputContains(text)) => {
                out.stdout_str().contains(text) || out.stderr_str().contains(text)
            }
            Some(ChangedWhen::Exit(code)) => out.code == Some(*code),
        }
    }

    /// Whether `capture` lets the command's output be recorded (and shown
    /// on the step while it runs).
    fn captures(spec: &Spec, command: &Command) -> bool {
        match spec.capture {
            Capture::Never => false,
            Capture::Redacted => !command.sensitive_env,
            Capture::Always => true,
        }
    }

    /// Records the exit code and, when `capture` allows, the output on the
    /// span. Output always goes through the secret scrubber first: a command
    /// may print a secret it read from a file, not only from its environment.
    fn record_output(cx: &Cx, spec: &Spec, command: &Command, out: &Output) {
        let allowed = Self::captures(spec, command);
        let span = tracing::Span::current();
        if let Some(code) = out.code {
            span.record("exit_code", code);
        }
        if allowed {
            let redactor = buckle_core::secrets::redact::Redactor::new(&cx.secrets);
            span.record(
                "stdout",
                hostkit::clip(
                    redactor.redact_bytes(&out.stdout).get().trim(),
                    OUTPUT_CAPTURE_LIMIT,
                ),
            );
            span.record(
                "stderr",
                hostkit::clip(
                    redactor.redact_bytes(&out.stderr).get().trim(),
                    OUTPUT_CAPTURE_LIMIT,
                ),
            );
        }
    }
}

#[async_trait]
impl Task for CommandRun {
    type Spec = Spec;
    const KIND: &'static str = "command.run";
    const PLATFORMS: Platforms = Platforms::ALL;
    const DESCRIPTION: &'static str = "Run a command, made idempotent with creates, unless, only_if and changed_when; secrets reach it through the environment.";

    fn key(spec: &Spec) -> String {
        hostkit::clip(&spec.run.display(), 120)
    }

    fn always_runs(spec: &Spec) -> bool {
        always_runs(spec)
    }

    fn describe(spec: &Spec) -> String {
        if always_runs(spec) {
            format!("always runs: {}", hostkit::clip(&spec.run.display(), 120))
        } else {
            format!("run: {}", hostkit::clip(&spec.run.display(), 120))
        }
    }

    #[instrument(name = "task.command.run.plan", skip_all, fields(command = %hostkit::clip(&spec.run.display(), 200)))]
    async fn plan(&self, cx: &Cx, spec: &Spec) -> Result<Planned> {
        // Validate the command (and the user wrapper) up front so a typo is a
        // plan error, not an apply surprise.
        self.wrap(cx, spec, self.build(cx, spec, &spec.run, None)?)?;
        if let Some(identity) = &spec.identity {
            Self::credential_source(cx, identity)?;
        }
        if spec.user.is_some()
            && let Some(tool) = user_wrapper_tool(cx.platform())
            && let Some(blocked) = hostkit::missing_tool(cx, tool, RUNUSER_HINT).await?
        {
            return Ok(blocked);
        }
        // Only the probes need the credential while planning.
        let credential = if spec.unless.is_some() || spec.only_if.is_some() {
            self.credential(cx, spec).await?
        } else {
            None
        };
        if self
            .skip_reason(cx, spec, credential.as_ref())
            .await?
            .is_some()
        {
            return Ok(Planned::NoOp);
        }
        let summary = if always_runs(spec) {
            format!("always runs: {}", hostkit::clip(&spec.run.display(), 200))
        } else {
            format!("run: {}", hostkit::clip(&spec.run.display(), 200))
        };
        Ok(Planned::change(Diff::Opaque { summary }))
    }

    #[instrument(
        name = "task.command.run.apply",
        skip_all,
        fields(
            command = %hostkit::clip(&spec.run.display(), 200),
            exit_code = tracing::field::Empty,
            stdout = tracing::field::Empty,
            stderr = tracing::field::Empty,
        )
    )]
    async fn apply(&self, cx: &Cx, spec: &Spec, _planned: &Planned) -> Result<Applied> {
        if spec.user.is_some()
            && let Some(tool) = user_wrapper_tool(cx.platform())
        {
            hostkit::require_tool(cx, tool, RUNUSER_HINT).await?;
        }
        let credential = self.credential(cx, spec).await?;
        if let Some(reason) = self.skip_reason(cx, spec, credential.as_ref()).await? {
            return Ok(Applied::unchanged(format!("skipped: {reason}")));
        }
        let command = self.wrap(
            cx,
            spec,
            self.build(cx, spec, &spec.run, credential.as_ref())?,
        )?;
        let line = command.display_line();
        let sensitive = command.sensitive_env;
        // What it prints shows on the step as it runs, when `capture` would
        // record it.
        let out = hostkit::run_showing(cx, command.clone(), Self::captures(spec, &command)).await?;
        Self::record_output(cx, spec, &command, &out);
        let tolerated =
            matches!(spec.changed_when, Some(ChangedWhen::Exit(code)) if out.code == Some(code));
        if !out.success() && !tolerated {
            return Err(hostkit::command_failed(
                cx,
                "The command",
                &hostkit::clip(&line, 300),
                &out,
                sensitive && spec.capture != Capture::Always,
            ));
        }
        let code = out
            .code
            .map(|c| c.to_string())
            .unwrap_or_else(|| "?".into());
        let changed = Self::changed(spec, &out);
        let summary = format!("ran `{}` (exit {code})", hostkit::clip(&line, 200));
        let mut applied = if changed {
            Applied::changed(summary)
        } else {
            Applied::unchanged(summary)
        };
        if let Some(remove) = &spec.remove {
            let cleanup = Cleanup {
                remove: remove.clone(),
                cwd: spec.cwd.clone(),
                user: spec.user.clone(),
                env: spec
                    .env
                    .iter()
                    .filter(|(_, field)| !field.references_secrets())
                    .filter_map(|(k, field)| match field.resolve(&cx.templater, &cx.host) {
                        Ok(Rendered::Plain(text)) => Some((k.clone(), text)),
                        _ => None,
                    })
                    .collect(),
            };
            let json = serde_json::to_string(&cleanup).map_err(|e| {
                error::wrap_system(
                    e,
                    "Could not record the cleanup command.",
                    &["This is a bug in Buckle; please report it."],
                )
            })?;
            applied = applied.with_artefact(Artefact::Other {
                description: format!("{CLEANUP_PREFIX}{json}"),
            });
        }
        Ok(applied)
    }

    fn describe_removal(&self, record: &ResourceRecord) -> String {
        match cleanup_of(record) {
            Some(cleanup) => format!("run `{}`", hostkit::clip(&cleanup.remove.display(), 120)),
            None => format!("no cleanup defined for {}", record.key.key),
        }
    }

    async fn remove(&self, cx: &Cx, record: &ResourceRecord) -> Result<Applied> {
        let Some(cleanup) = cleanup_of(record) else {
            return Ok(Applied::skipped("no cleanup defined"));
        };
        let mut command = cleanup.remove.to_command(cx.platform())?;
        command.cwd = cleanup.cwd.clone();
        command.env.extend(cleanup.env.clone());
        if let Some(user) = &cleanup.user {
            if let Some(tool) = user_wrapper_tool(cx.platform()) {
                hostkit::require_tool(cx, tool, RUNUSER_HINT).await?;
            }
            command = as_user(cx.platform(), user, command)?;
        }
        let line = command.display_line();
        hostkit::run_checked(cx, command, "The cleanup command").await?;
        Ok(Applied::changed(format!(
            "ran cleanup `{}`",
            hostkit::clip(&line, 200)
        )))
    }
}

fn cleanup_of(record: &ResourceRecord) -> Option<Cleanup> {
    record.artefacts.iter().find_map(|a| match a {
        Artefact::Other { description } => description
            .strip_prefix(CLEANUP_PREFIX)
            .and_then(|json| serde_json::from_str(json).ok()),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::hostkit::testkit::*;
    use buckle_core::system::FilePerms;
    use buckle_core::testing::{FakeSystem, MemorySource, ok_output};
    use rstest::rstest;
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    fn s(extra: serde_json::Value) -> Spec {
        let mut raw = json!({"run": ["do-thing", "--now"]});
        raw.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        spec(raw)
    }

    fn fail(code: i32) -> impl Fn(&Command) -> Output + Send + Sync + 'static {
        move |_| Output {
            code: Some(code),
            stdout: vec![],
            stderr: b"nope".to_vec(),
            timed_out: false,
        }
    }

    /// (guard spec, initial host, expected plan class)
    #[rstest]
    #[case::unguarded_always_runs(json!({}), FakeSystem::new(), Class::Change)]
    #[case::creates_missing(json!({"creates": "/var/done"}), FakeSystem::new(), Class::Change)]
    #[case::creates_exists(json!({"creates": "/var/done"}), FakeSystem::new().with_file("/var/done", "", FilePerms::default()), Class::NoOp)]
    #[case::unless_succeeds(json!({"unless": ["probe"]}), FakeSystem::new().on_command_ok("probe", &[], ""), Class::NoOp)]
    #[case::unless_fails(json!({"unless": ["probe"]}), FakeSystem::new().on_command("probe", &[], fail(1)), Class::Change)]
    #[case::only_if_succeeds(json!({"only_if": ["cond"]}), FakeSystem::new().on_command_ok("cond", &[], ""), Class::Change)]
    #[case::only_if_fails(json!({"only_if": ["cond"]}), FakeSystem::new().on_command("cond", &[], fail(1)), Class::NoOp)]
    #[case::unless_string_runs_in_a_shell(json!({"unless": "test -f /x"}), FakeSystem::new().on_command_ok("sh", &["-c", "test -f /x"], ""), Class::NoOp)]
    #[case::creates_wins_before_probes_run(json!({"creates": "/var/done", "unless": ["unscripted"]}), FakeSystem::new().with_file("/var/done", "", FilePerms::default()), Class::NoOp)]
    #[case::only_if_blocks_even_when_unless_fails(
        json!({"unless": ["probe"], "only_if": ["cond"]}),
        FakeSystem::new().on_command("probe", &[], fail(1)).on_command("cond", &[], fail(1)),
        Class::NoOp
    )]
    #[tokio::test]
    async fn plan_matrix(
        #[case] guards: serde_json::Value,
        #[case] sys: FakeSystem,
        #[case] expected: Class,
    ) {
        for mode in [
            buckle_core::task::Mode::Plan,
            buckle_core::task::Mode::Apply,
        ] {
            let c = buckle_core::testing::CxBuilder::new(sys.clone())
                .mode(mode)
                .build();
            assert_eq!(
                plan_class(&CommandRun, &c, &s(guards.clone())).await,
                expected,
                "{mode:?}"
            );
        }
        assert!(
            sys.command_lines()
                .iter()
                .all(|l| !l.starts_with("do-thing")),
            "plan never runs the command"
        );
    }

    #[tokio::test]
    async fn unguarded_commands_are_flagged_as_always_running() {
        let sys = FakeSystem::new();
        let planned = CommandRun.plan(&cx(&sys), &s(json!({}))).await.unwrap();
        assert!(
            diff(&planned)
                .summary()
                .starts_with("always runs: do-thing --now"),
            "{planned:?}"
        );
        assert!(always_runs(&s(json!({}))));
        assert!(!always_runs(&s(json!({"creates": "/x"}))));
        assert!(!always_runs(&s(json!({"changed_when": "never"}))));
        assert!(!always_runs(&s(json!({"unless": ["probe"]}))));
        assert!(!always_runs(&s(json!({"only_if": ["cond"]}))));
        let guarded = CommandRun
            .plan(&cx(&sys), &s(json!({"creates": "/x"})))
            .await
            .unwrap();
        assert!(!diff(&guarded).summary().starts_with("always runs"));
    }

    #[rstest]
    #[case::default_is_changed(json!({}), "hello", 0, true)]
    #[case::always(json!({"changed_when": "always"}), "hello", 0, true)]
    #[case::never(json!({"changed_when": "never"}), "hello", 0, false)]
    #[case::output_contains_hit(json!({"changed_when": "output_contains:created 3"}), "created 3 rows", 0, true)]
    #[case::output_contains_miss(json!({"changed_when": "output_contains:created"}), "nothing to do", 0, false)]
    #[case::exit_code_hit(json!({"changed_when": "exit:2"}), "", 2, true)]
    #[case::exit_code_zero_is_unchanged(json!({"changed_when": "exit:2"}), "", 0, false)]
    #[tokio::test]
    async fn changed_when_decides_the_result(
        #[case] extra: serde_json::Value,
        #[case] stdout: &str,
        #[case] code: i32,
        #[case] changed: bool,
    ) {
        let out = stdout.to_owned();
        let sys = FakeSystem::new().on_command("do-thing", &[], move |_| Output {
            code: Some(code),
            stdout: out.clone().into_bytes(),
            stderr: vec![],
            timed_out: false,
        });
        let applied = CommandRun
            .apply(&cx(&sys), &s(extra), &Planned::NoOp)
            .await
            .unwrap();
        assert_eq!(applied.changed, changed, "{}", applied.summary);
    }

    #[tokio::test]
    async fn failures_are_user_errors_with_stderr() {
        let sys = FakeSystem::new().on_command("do-thing", &[], fail(3));
        let err = CommandRun
            .apply(&cx(&sys), &s(json!({})), &Planned::NoOp)
            .await
            .unwrap_err();
        assert!(err.is(buckle_core::error::Kind::User));
        assert!(
            err.description().contains("status 3") && err.description().contains("nope"),
            "{}",
            err.description()
        );
    }

    #[tokio::test]
    async fn guards_are_rechecked_at_apply_time() {
        let sys = FakeSystem::new()
            .with_file("/var/done", "", FilePerms::default())
            .on_command_ok("do-thing", &[], "");
        let applied = CommandRun
            .apply(
                &cx(&sys),
                &s(json!({"creates": "/var/done"})),
                &Planned::NoOp,
            )
            .await
            .unwrap();
        assert!(!applied.changed && applied.summary.starts_with("skipped"));
        assert!(sys.command_lines().is_empty());
    }

    #[tokio::test]
    async fn creates_makes_the_second_plan_a_noop() {
        let sys = FakeSystem::new();
        let writer = sys.clone();
        let sys = sys.on_command("do-thing", &[], move |_| {
            // The command's side effect, as seen by `creates`.
            // Clones share state, so this is the command's side effect on the host.
            let _ = writer
                .clone()
                .with_file("/var/done", "", FilePerms::default());
            ok_output("done")
        });
        let c = cx(&sys);
        let spec = s(json!({"creates": "/var/done"}));
        apply(&CommandRun, &c, &spec).await;
        assert_eq!(plan_class(&CommandRun, &c, &spec).await, Class::NoOp);
    }

    #[tokio::test]
    async fn shell_strings_run_through_sh_with_cwd_env_and_timeout() {
        let sys = FakeSystem::new().on_command_ok("sh", &["-c"], "");
        let spec = s(
            json!({"run": "echo $GREETING", "env": {"GREETING": "hi"}, "cwd": "/srv", "timeout": "30s"}),
        );
        apply(&CommandRun, &cx(&sys), &spec).await;
        let ran = &sys.commands_run()[0];
        assert_eq!(
            (ran.program.as_str(), ran.args.as_slice()),
            ("sh", &["-c".to_string(), "echo $GREETING".to_string()][..])
        );
        assert_eq!(ran.env.get("GREETING").map(String::as_str), Some("hi"));
        assert_eq!(ran.cwd.as_deref(), Some(std::path::Path::new("/srv")));
        assert_eq!(ran.timeout, Some(Duration::from_secs(30)));
    }

    fn secret_cx(sys: &FakeSystem) -> Cx {
        cx_secrets(sys, MemorySource::new(), secrets("api", "s3cr3t-value"))
    }

    #[tokio::test]
    async fn secret_env_values_reach_the_process_but_not_plans_results_or_args() {
        const SECRET: &str = "s3cr3t-value";
        let sys = FakeSystem::new().on_command("do-thing", &[], |_| Output {
            code: Some(0),
            stdout: format!("echoed {SECRET}").into_bytes(),
            stderr: vec![],
            timed_out: false,
        });
        let c = secret_cx(&sys);
        let spec = s(
            json!({"env": {"API_TOKEN": "{{ secrets.api }}", "MODE": "fast"}, "remove": ["undo"]}),
        );
        let planned = CommandRun.plan(&c, &spec).await.unwrap();
        let applied = CommandRun.apply(&c, &spec, &planned).await.unwrap();

        let ran = &sys.commands_run()[0];
        assert_eq!(ran.env.get("API_TOKEN").map(String::as_str), Some(SECRET));
        assert!(ran.sensitive_env);
        assert!(!ran.display_line().contains(SECRET) && !format!("{ran:?}").contains(SECRET));
        let everything = serialised(&planned, &applied);
        assert!(!everything.contains(SECRET), "{everything}");
        // The persisted cleanup never carries env values that were secret.
        assert!(
            applied
                .artefacts
                .iter()
                .all(|a| !format!("{a:?}").contains(SECRET)
                    && !format!("{a:?}").contains("API_TOKEN"))
        );
    }

    #[tokio::test]
    async fn failing_commands_with_secret_env_do_not_echo_their_output() {
        let sys = FakeSystem::new().on_command("do-thing", &[], |_| Output {
            code: Some(1),
            stdout: b"token=s3cr3t-value".to_vec(),
            stderr: b"bad s3cr3t-value".to_vec(),
            timed_out: false,
        });
        let spec = s(json!({"env": {"API_TOKEN": "{{ secrets.api }}"}}));
        let err = CommandRun
            .apply(&secret_cx(&sys), &spec, &Planned::NoOp)
            .await
            .unwrap_err();
        assert!(!err.message().contains("s3cr3t-value"), "{}", err.message());
    }

    #[tokio::test]
    async fn plain_templated_env_values_are_rendered_without_taint() {
        use buckle_core::selectors::{HostContext, HostIdentity, Vars};
        let mut vars = Vars::new();
        vars.insert("region".into(), json!("eu"));
        let host = HostContext::new(HostIdentity {
            id: "h".into(),
            ..Default::default()
        })
        .with_vars(vars);
        let sys = FakeSystem::new().on_command_ok("do-thing", &[], "");
        let c = buckle_core::testing::CxBuilder::new(sys.clone())
            .host(host)
            .build();
        apply(
            &CommandRun,
            &c,
            &s(json!({"env": {"REGION": "{{ vars.region }}"}})),
        )
        .await;
        let ran = &sys.commands_run()[0];
        assert_eq!(ran.env.get("REGION").map(String::as_str), Some("eu"));
        assert!(!ran.sensitive_env);
    }

    #[tokio::test]
    async fn removal_runs_the_cleanup_or_reports_none_defined() {
        let sys = FakeSystem::new()
            .on_command_ok("do-thing", &[], "")
            .on_command_ok("undo", &[], "");
        let c = cx(&sys);
        let with = s(json!({"remove": ["undo", "--all"], "cwd": "/srv", "env": {"MODE": "fast"}}));
        let rec = record("command.run", "k", &apply(&CommandRun, &c, &with).await);
        assert_eq!(CommandRun.describe_removal(&rec), "run `undo --all`");
        let out = CommandRun.remove(&c, &rec).await.unwrap();
        assert!(out.changed);
        let undo = sys
            .commands_run()
            .into_iter()
            .find(|c| c.program == "undo")
            .unwrap();
        assert_eq!(undo.cwd.as_deref(), Some(std::path::Path::new("/srv")));
        assert_eq!(undo.env.get("MODE").map(String::as_str), Some("fast"));

        let without = s(json!({}));
        let rec = record("command.run", "k", &apply(&CommandRun, &c, &without).await);
        let out = CommandRun.remove(&c, &rec).await.unwrap();
        assert!(!out.changed && out.summary.contains("no cleanup defined"));
        assert!(
            CommandRun
                .describe_removal(&rec)
                .contains("no cleanup defined")
        );
    }

    #[tokio::test]
    async fn user_wraps_the_command_its_probes_and_its_cleanup_on_linux() {
        let sys = FakeSystem::new()
            .with_program("runuser")
            .with_program("probe")
            .on_command("runuser", &["-u", "pi", "--", "probe"], fail(1))
            .on_command_ok("runuser", &["-u", "pi", "--", "do-thing"], "")
            .on_command_ok("runuser", &["-u", "pi", "--", "undo"], "");
        let c = cx(&sys);
        let spec = s(json!({
            "user": "pi", "unless": ["probe"], "cwd": "/home/pi", "env": {"MODE": "fast"}, "remove": ["undo"]
        }));
        assert_eq!(plan_class(&CommandRun, &c, &spec).await, Class::Change);
        let rec = record("command.run", "k", &apply(&CommandRun, &c, &spec).await);
        CommandRun.remove(&c, &rec).await.unwrap();

        let lines = sys.command_lines();
        assert!(
            lines.iter().all(|l| l.starts_with("runuser -u pi -- ")),
            "every process is wrapped: {lines:?}"
        );
        assert!(lines.iter().any(|l| l.ends_with("probe")));
        assert!(lines.iter().any(|l| l.ends_with("do-thing --now")));
        assert!(lines.iter().any(|l| l.ends_with("undo")));
        let ran = sys
            .commands_run()
            .into_iter()
            .find(|c| c.args.last().map(String::as_str) == Some("--now"))
            .unwrap();
        assert_eq!(ran.cwd.as_deref(), Some(std::path::Path::new("/home/pi")));
        assert_eq!(ran.env.get("MODE").map(String::as_str), Some("fast"));
    }

    #[tokio::test]
    async fn user_is_blocked_without_runuser_and_uses_sudo_on_macos() {
        let sys = FakeSystem::new();
        let spec = s(json!({"user": "pi"}));
        assert_eq!(
            plan_class(&CommandRun, &cx(&sys), &spec).await,
            Class::Blocked
        );
        assert!(
            CommandRun
                .apply(&cx(&sys), &spec, &Planned::NoOp)
                .await
                .is_err()
        );

        let mac = FakeSystem::new()
            .with_platform(buckle_core::Platform::MacOs)
            .with_program("sudo")
            .on_command_ok("sudo", &["-u", "pi", "do-thing"], "");
        apply(&CommandRun, &cx(&mac), &spec).await;
        assert_eq!(mac.command_lines(), vec!["sudo -u pi do-thing --now"]);
    }

    #[rstest]
    #[case::windows(buckle_core::Platform::Windows, "pi")]
    #[case::bad_name(buckle_core::Platform::Linux, "-rf")]
    #[tokio::test]
    async fn unusable_users_are_user_errors(
        #[case] platform: buckle_core::Platform,
        #[case] user: &str,
    ) {
        let sys = FakeSystem::new()
            .with_platform(platform)
            .with_program("runuser");
        let err = CommandRun
            .plan(&cx(&sys), &s(json!({"user": user})))
            .await
            .unwrap_err();
        assert!(err.is(buckle_core::error::Kind::User), "{err:?}");
    }

    #[rstest]
    #[case::bad_changed_when(json!({"run": ["x"], "changed_when": "sometimes"}))]
    #[case::bad_exit(json!({"run": ["x"], "changed_when": "exit:abc"}))]
    #[case::bad_timeout(json!({"run": ["x"], "timeout": "soon"}))]
    #[case::bad_purpose(json!({"run": ["x"], "identity": {"cluster": "c", "purpose": "admin"}}))]
    #[case::identity_without_cluster(json!({"run": ["x"], "identity": {}}))]
    #[case::identity_for_both(json!({"run": ["x"], "identity": {"cluster": "c", "audience": "vault"}}))]
    fn invalid_specs_fail_to_parse(#[case] raw: serde_json::Value) {
        assert!(serde_json::from_value::<Spec>(raw).is_err());
    }

    #[tokio::test]
    async fn empty_commands_are_rejected_at_plan_time() {
        let sys = FakeSystem::new();
        assert!(
            CommandRun
                .plan(&cx(&sys), &s(json!({"run": []})))
                .await
                .is_err()
        );
        assert!(
            CommandRun
                .plan(&cx(&sys), &s(json!({"run": "  "})))
                .await
                .is_err()
        );
    }

    /// Captures span fields recorded by the tasks.
    #[derive(Clone, Default)]
    struct FieldLog(Arc<Mutex<Vec<(String, String)>>>);

    struct Visit<'a>(&'a FieldLog);
    impl tracing::field::Visit for Visit<'_> {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.0
                .0
                .lock()
                .unwrap()
                .push((field.name().to_owned(), value.to_owned()));
        }
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0
                .0
                .lock()
                .unwrap()
                .push((field.name().to_owned(), format!("{value:?}")));
        }
    }

    impl<S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>>
        tracing_subscriber::Layer<S> for FieldLog
    {
        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            _id: &tracing::Id,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            attrs.record(&mut Visit(self));
        }
        fn on_record(
            &self,
            _id: &tracing::Id,
            values: &tracing::span::Record<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            values.record(&mut Visit(self));
        }
    }

    async fn captured(spec: Spec, sys: FakeSystem, c: Cx) -> Vec<(String, String)> {
        use tracing_subscriber::layer::SubscriberExt;
        let log = FieldLog::default();
        let subscriber = tracing_subscriber::registry().with(log.clone());
        let _guard = tracing::subscriber::set_default(subscriber);
        let _ = sys;
        CommandRun.apply(&c, &spec, &Planned::NoOp).await.unwrap();
        log.0.lock().unwrap().clone()
    }

    #[rstest]
    #[case::redacted_captures_plain_runs(json!({}), false, true)]
    #[case::never_captures_nothing(json!({"capture": "never"}), false, false)]
    #[case::redacted_skips_secret_runs(json!({"env": {"T": "{{ secrets.api }}"}}), true, false)]
    #[case::always_captures_secret_runs(json!({"env": {"T": "{{ secrets.api }}"}, "capture": "always"}), true, true)]
    #[tokio::test]
    async fn output_capture_follows_the_policy(
        #[case] extra: serde_json::Value,
        #[case] with_secrets: bool,
        #[case] expect_output: bool,
    ) {
        let sys = FakeSystem::new().on_command_ok("do-thing", &[], "visible output");
        let c = if with_secrets {
            secret_cx(&sys)
        } else {
            cx(&sys)
        };
        let fields = captured(s(extra), sys, c).await;
        let stdout = fields
            .iter()
            .find(|(k, _)| k == "stdout")
            .map(|(_, v)| v.clone());
        assert_eq!(
            stdout.as_deref() == Some("visible output"),
            expect_output,
            "{fields:?}"
        );
        assert!(fields.iter().any(|(k, v)| k == "exit_code" && v == "0"));
    }

    /// What the command prints shows on the step while it runs, where
    /// `capture` would record it.
    #[rstest]
    #[case::redacted_shows_plain_runs(json!({}), false, true)]
    #[case::never_shows_nothing(json!({"capture": "never"}), false, false)]
    #[case::redacted_hides_secret_runs(json!({"env": {"T": "{{ secrets.api }}"}}), true, false)]
    #[case::always_shows_secret_runs(json!({"env": {"T": "{{ secrets.api }}"}, "capture": "always"}), true, true)]
    #[tokio::test]
    async fn output_streams_to_the_step_as_capture_allows(
        #[case] extra: serde_json::Value,
        #[case] with_secrets: bool,
        #[case] expect_lines: bool,
    ) {
        let sys = FakeSystem::new().on_command_ok("do-thing", &[], "Reading lists\nSetting up x\n");
        let mut c = if with_secrets {
            secret_cx(&sys)
        } else {
            cx(&sys)
        };
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        c.progress = buckle_core::task::Progress::new({
            let seen = seen.clone();
            move |line| seen.lock().unwrap().push(line.to_owned())
        });
        CommandRun
            .apply(&c, &s(extra), &Planned::NoOp)
            .await
            .unwrap();
        let seen = seen.lock().unwrap().clone();
        if expect_lines {
            assert_eq!(seen, vec!["Reading lists", "Setting up x"]);
        } else {
            assert!(seen.is_empty(), "{seen:?}");
        }
    }

    #[tokio::test]
    async fn failure_messages_never_quote_a_known_secret() {
        // The command reads the secret itself (not via env) and prints it.
        let sys = FakeSystem::new().on_command_fail(
            "deploy",
            &[],
            1,
            "auth failed for token tok-123-secret",
        );
        let c = crate::tasks::hostkit::testkit::cx_secrets(
            &sys,
            buckle_core::testing::MemorySource::new(),
            crate::tasks::hostkit::testkit::secrets("api", "tok-123-secret"),
        );
        let s: Spec =
            serde_json::from_value(json!({"run": ["deploy"], "capture": "always"})).unwrap();
        let err = CommandRun.apply(&c, &s, &Planned::NoOp).await.unwrap_err();
        let text = format!("{} {:?}", err.description(), err);
        assert!(!text.contains("tok-123-secret"), "{text}");
        assert!(text.contains("secret:api@"), "{text}");
    }

    #[tokio::test]
    async fn a_probe_whose_program_is_missing_exits_127_instead_of_failing_the_plan() {
        let sys = FakeSystem::new();
        let c = cx(&sys);
        let unless: Spec = serde_json::from_value(
            json!({"run": ["install-nomad"], "unless": ["nomad", "version"]}),
        )
        .unwrap();
        assert_eq!(
            plan_class(&CommandRun, &c, &unless).await,
            Class::Change,
            "not installed yet: run"
        );
        let only_if: Spec =
            serde_json::from_value(json!({"run": ["x"], "only_if": ["/usr/local/bin/missing"]}))
                .unwrap();
        assert_eq!(
            plan_class(&CommandRun, &c, &only_if).await,
            Class::NoOp,
            "127 is not success"
        );
    }

    /// Issues `acl-secret` for every request, recording each, or refuses.
    #[derive(Debug, Default)]
    struct Clusters {
        requests: Mutex<Vec<CredentialRequest>>,
        refuse: bool,
    }

    #[async_trait]
    impl ClusterCredentials for Clusters {
        async fn credential(&self, request: &CredentialRequest) -> Result<SecretString> {
            self.requests.lock().unwrap().push(request.clone());
            if self.refuse {
                return Err(error::user(
                    "the server did not issue an identity for c",
                    &[],
                ));
            }
            Ok("acl-secret".into())
        }
    }

    fn cluster_cx(sys: &FakeSystem, clusters: &Arc<Clusters>, mode: buckle_core::task::Mode) -> Cx {
        buckle_core::testing::CxBuilder::new(sys.clone())
            .mode(mode)
            .clusters(clusters.clone())
            .build()
    }

    fn drain(extra: serde_json::Value) -> Spec {
        let mut raw = json!({
            "run": ["nomad", "node", "drain", "-self", "-enable", "-yes"],
            "identity": {"cluster": "home-nomad"},
        });
        raw.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        spec(raw)
    }

    #[tokio::test]
    async fn a_cluster_identity_reaches_the_command_and_its_probes_but_never_the_plan() {
        let sys = FakeSystem::new()
            .on_command("probe", &[], fail(1))
            .on_command_ok("nomad", &["node", "drain"], "");
        let clusters = Arc::new(Clusters::default());
        let spec = drain(json!({"unless": ["probe"]}));
        let planned = CommandRun
            .plan(
                &cluster_cx(&sys, &clusters, buckle_core::task::Mode::Plan),
                &spec,
            )
            .await
            .unwrap();
        let applied = CommandRun
            .apply(
                &cluster_cx(&sys, &clusters, buckle_core::task::Mode::Apply),
                &spec,
                &planned,
            )
            .await
            .unwrap();

        let ran = sys.commands_run();
        assert_eq!(ran.len(), 3, "probe at plan, probe and drain at apply");
        for c in &ran {
            assert_eq!(
                c.env.get("NOMAD_TOKEN").map(String::as_str),
                Some("acl-secret")
            );
            assert!(c.sensitive_env && !c.display_line().contains("acl-secret"));
        }
        assert!(!serialised(&planned, &applied).contains("acl-secret"));
        let requests = clusters.requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "one credential per pass");
        assert_eq!(
            (
                requests[0].target.as_str(),
                requests[0].purpose.as_str(),
                requests[0].kind
            ),
            (
                "home-nomad",
                "drain",
                buckle_core::model::ClusterKind::Nomad
            )
        );
    }

    #[tokio::test]
    async fn an_audience_identity_is_passed_to_the_command_as_issued() {
        let sys = FakeSystem::new().on_command_ok("vault-login", &[], "");
        let clusters = Arc::new(Clusters::default());
        let spec = spec(json!({
            "run": ["vault-login"],
            "changed_when": "never",
            "identity": {"audience": "vault"},
        }));
        let planned = CommandRun
            .plan(
                &cluster_cx(&sys, &clusters, buckle_core::task::Mode::Plan),
                &spec,
            )
            .await
            .unwrap();
        CommandRun
            .apply(
                &cluster_cx(&sys, &clusters, buckle_core::task::Mode::Apply),
                &spec,
                &planned,
            )
            .await
            .unwrap();
        let ran = sys.commands_run();
        assert_eq!(
            ran[0].env.get("BUCKLE_IDENTITY").map(String::as_str),
            Some("acl-secret")
        );
        let requests = clusters.requests.lock().unwrap();
        assert_eq!(
            (requests[0].target.as_str(), requests[0].purpose.as_str()),
            ("vault", "audience")
        );
    }

    #[tokio::test]
    async fn a_plan_without_probes_asks_for_no_credential() {
        let clusters = Arc::new(Clusters::default());
        let c = cluster_cx(&FakeSystem::new(), &clusters, buckle_core::task::Mode::Plan);
        let spec = drain(
            json!({"identity": {"cluster": "k", "kind": "kubernetes", "purpose": "read", "env": "KUBE_TOKEN"}}),
        );
        assert_eq!(plan_class(&CommandRun, &c, &spec).await, Class::Change);
        assert!(clusters.requests.lock().unwrap().is_empty());
    }

    #[rstest]
    #[case::local_run(None, "only an enrolled agent")]
    #[case::refused(Some(Clusters { refuse: true, ..Default::default() }), "did not issue")]
    #[tokio::test]
    async fn a_credential_that_cannot_be_had_fails_the_task(
        #[case] clusters: Option<Clusters>,
        #[case] reason: &str,
    ) {
        let sys = FakeSystem::new();
        let mut builder = buckle_core::testing::CxBuilder::new(sys.clone());
        if let Some(c) = clusters {
            builder = builder.clusters(Arc::new(c));
        }
        let err = CommandRun
            .apply(&builder.build(), &drain(json!({})), &Planned::NoOp)
            .await
            .unwrap_err();
        assert!(err.is(buckle_core::error::Kind::User), "{err:?}");
        assert!(err.message().contains(reason), "{}", err.message());
        assert!(sys.commands_run().is_empty(), "the command never runs");
    }
}
