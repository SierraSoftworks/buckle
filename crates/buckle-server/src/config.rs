//! `server.yaml`. String values may reference environment variables with
//! `${{ env.NAME }}`; an unset variable is a start-up error.

use buckle_core::error::HumanizableResult;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    pub listen: ListenConfig,
    #[serde(default = "ServerConfig::default_data_dir")]
    pub data_dir: PathBuf,
    pub source: SourceConfig,
    #[serde(default)]
    pub agents: AgentsConfig,
    #[serde(default)]
    pub web: WebConfig,
    #[serde(default)]
    pub secrets: SecretsConfig,
    #[serde(default)]
    pub telemetry: TelemetryConfig,
    #[serde(default)]
    pub identity: IdentityConfig,
    #[serde(default)]
    pub notifications: NotificationsConfig,
    #[serde(default)]
    pub stacks: StacksConfig,
}

impl ServerConfig {
    fn default_data_dir() -> PathBuf {
        PathBuf::from("/data")
    }

    /// Loads, interpolates `${{ env.NAME }}` in string values, and validates.
    pub fn load(path: &Path) -> buckle_core::Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            buckle_core::error::wrap_user(
                e,
                format!(
                    "Could not read the server configuration at {}.",
                    path.display()
                ),
                &["Pass --config with the path to server.yaml."],
            )
        })?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> buckle_core::Result<Self> {
        let mut value: serde_yaml::Value = serde_yaml::from_str(text).to_human_error()?;
        let used = std::cell::RefCell::new(std::collections::BTreeSet::new());
        interpolate_env(&mut value, &|name| {
            used.borrow_mut().insert(name.to_owned());
            std::env::var(name).ok()
        })?;
        let mut config: ServerConfig = serde_yaml::from_value(value).to_human_error()?;
        // Whatever server.yaml reads from the environment is the server's
        // own configuration; fleet secrets may not read it back out.
        config.secrets.reserved_env = used.into_inner();
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> buckle_core::Result<()> {
        if let Some(env) = &self.web.environment {
            if env.name.trim().is_empty() {
                return Err(buckle_core::error::user(
                    "`web.environment.name` is empty, so the UI would show a blank tag.",
                    &[
                        "Set it to the deployment's name, e.g. Production, or remove web.environment.",
                    ],
                ));
            }
            if let Some(colour) = &env.colour
                && env.rgb().is_none()
            {
                return Err(buckle_core::error::user(
                    format!("`web.environment.colour` ('{colour}') is not a hex colour."),
                    &["Use #rgb or #rrggbb, e.g. \"#c62828\", or remove it for the neutral tag."],
                ));
            }
        }
        if let Some(git) = &self.source.git
            && git
                .webhook_secret
                .as_deref()
                .is_some_and(|s| s.trim().is_empty())
        {
            return Err(buckle_core::error::user(
                "`source.git.webhook_secret` is empty, so anyone could sign webhook calls.",
                &[
                    "Set it to a long random value (and the same in the webhook), or remove it to disable the webhook.",
                ],
            ));
        }
        self.notifications.validate()?;
        self.stacks.validate()?;
        if let Some(template) = &self.telemetry.trace_url_template
            && !template.contains(TRACE_ID_PLACEHOLDER)
        {
            return Err(buckle_core::error::user(
                format!(
                    "`telemetry.trace_url_template` ('{template}') has no `{TRACE_ID_PLACEHOLDER}` placeholder, so every link would open the same page."
                ),
                &[
                    "Put {trace_id} where the trace id goes, e.g. https://ui.honeycomb.io/<team>/environments/<env>/trace?trace_id={trace_id}.",
                ],
            ));
        }
        if let Some(p) = &self.agents.tailscale.provisioning {
            if p.flow == ProvisioningFlow::App && self.web.base_url.is_none() {
                return Err(buckle_core::error::user(
                    "`web.base_url` is required when `agents.tailscale.provisioning` is configured, so Tailscale can return to the server.",
                    &[
                        "Set web.base_url to the public URL operators use, and register {base_url}/api/v1/join/tailscale/callback as the OAuth app's redirect URI.",
                    ],
                ));
            }
            if let Some(p) = &self.agents.tailscale.provisioning
                && [&p.api_url, &p.login_url]
                    .iter()
                    .any(|u| url::Url::parse(u).is_err())
            {
                return Err(buckle_core::error::user(
                    "`agents.tailscale.provisioning.api_url` and `login_url` must be URLs.",
                    &["Remove them to use Tailscale's own."],
                ));
            }
            if !self.agents.auth.contains(&AgentAuth::Tailscale) {
                return Err(buckle_core::error::user(
                    "`agents.tailscale.provisioning` joins hosts to the tailnet, but `agents.auth` does not accept Tailscale.",
                    &["Add `tailscale` to agents.auth, or remove the provisioning section."],
                ));
            }
            if p.flow == ProvisioningFlow::Client
                && p.tags.is_empty()
                && self.agents.tailscale.allowed_tags.is_empty()
            {
                return Err(buckle_core::error::user(
                    "`agents.tailscale.provisioning.flow: client` mints tagged keys, but no tags are configured.",
                    &[
                        "Set provisioning.tags (or agents.tailscale.allowed_tags) to tags the OAuth client owns.",
                    ],
                ));
            }
        }
        if self.agents.join.ttl.is_zero() || self.agents.join.ttl > Duration::from_secs(3600) {
            return Err(buckle_core::error::user(
                format!(
                    "`agents.join.ttl` ({:?}) must be between 1s and 1h.",
                    self.agents.join.ttl
                ),
                &[
                    "Tailscale provisioning keys last an hour, so join commands cannot outlive that.",
                ],
            ));
        }
        if self.identity.ttl < Duration::from_secs(60)
            || self.identity.ttl > Duration::from_secs(3600)
        {
            return Err(buckle_core::error::user(
                format!(
                    "`identity.ttl` ({:?}) must be between 1m and 1h.",
                    self.identity.ttl
                ),
                &[
                    "Cluster credentials are fetched before each plan, apply or health pass, so 15m is plenty.",
                ],
            ));
        }
        if let Some(issuer) = &self.identity.issuer
            && issuer.trim().is_empty()
        {
            return Err(buckle_core::error::user(
                "`identity.issuer` is empty.",
                &[
                    "Set it to the URL clusters fetch /.well-known/openid-configuration from, or remove it.",
                ],
            ));
        }
        if self.web.oidc.is_some() && self.web.base_url.is_none() {
            return Err(buckle_core::error::user(
                "`web.base_url` is required when OIDC is configured, so the callback URL can be built.",
                &[
                    "Set web.base_url to the public URL operators use, e.g. https://buckle.example.ts.net.",
                ],
            ));
        }
        Ok(())
    }
}

/// `identity`: Buckle as the issuer of short-lived cluster credentials.
///
/// ```yaml
/// identity:
///   issuer: https://buckle.example.ts.net
///   ttl: 15m
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentityConfig {
    /// The `iss` of every token, and where clusters fetch the discovery
    /// document and JWKS (`{issuer}/.well-known/...`). Absent:
    /// `web.base_url`, or `buckle` when that is unset too (enough for Nomad
    /// with static keys; Kubernetes needs an HTTPS URL).
    #[serde(default)]
    pub issuer: Option<String>,
    /// How long an issued token lives (1m to 1h).
    #[serde(default = "IdentityConfig::default_ttl", with = "humantime_serde")]
    pub ttl: Duration,
}

impl IdentityConfig {
    fn default_ttl() -> Duration {
        Duration::from_secs(15 * 60)
    }
}

impl Default for IdentityConfig {
    fn default() -> Self {
        Self {
            issuer: None,
            ttl: Self::default_ttl(),
        }
    }
}

impl ServerConfig {
    /// The identity issuer's `iss`: `identity.issuer`, else `web.base_url`,
    /// else `buckle`.
    pub fn identity_issuer(&self) -> String {
        self.identity
            .issuer
            .clone()
            .or_else(|| self.web.base_url.clone())
            .unwrap_or_else(|| "buckle".to_owned())
    }
}

/// `notifications`: where the attention list's edges are sent.
///
/// ```yaml
/// notifications:
///   webhooks:
///     - name: automate
///       url: https://automate.example.ts.net/hooks/buckle
///       secret: "${{ env.BUCKLE_WEBHOOK_SECRET }}"
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationsConfig {
    #[serde(default)]
    pub webhooks: Vec<WebhookConfig>,
}

impl NotificationsConfig {
    fn validate(&self) -> buckle_core::Result<()> {
        let mut seen = std::collections::BTreeSet::new();
        for (i, w) in self.webhooks.iter().enumerate() {
            let name = w.name.trim();
            if name.is_empty() {
                return Err(buckle_core::error::user(
                    format!("`notifications.webhooks[{i}].name` is empty."),
                    &["Name each webhook; the name appears in logs and on the attention list."],
                ));
            }
            if !seen.insert(name) {
                return Err(buckle_core::error::user(
                    format!("Two webhooks in `notifications.webhooks` are named '{name}'."),
                    &["Give each webhook its own name."],
                ));
            }
            if !url::Url::parse(&w.url).is_ok_and(|u| matches!(u.scheme(), "http" | "https")) {
                return Err(buckle_core::error::user(
                    format!("The URL of webhook '{name}' is not an http(s) URL."),
                    &[
                        "Set `url` to where the receiver listens, e.g. https://automate.example.ts.net/hooks/buckle.",
                    ],
                ));
            }
            if w.secret.trim().is_empty() {
                return Err(buckle_core::error::user(
                    format!(
                        "The secret of webhook '{name}' is empty, so its deliveries could not be verified."
                    ),
                    &["Set `secret` to a long random value, and the same in the receiver."],
                ));
            }
        }
        Ok(())
    }
}

/// One receiver of `attention.opened` and `attention.resolved` events.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookConfig {
    pub name: String,
    pub url: String,
    /// Signs each body (`X-Hub-Signature-256`, as GitHub does).
    pub secret: String,
    /// How long one delivery attempt may take (default 10s).
    #[serde(default = "WebhookConfig::default_timeout", with = "humantime_serde")]
    pub timeout: Duration,
}

impl WebhookConfig {
    fn default_timeout() -> Duration {
        Duration::from_secs(10)
    }
}

impl std::fmt::Debug for WebhookConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookConfig")
            .field("name", &self.name)
            .field("url", &redact_url(&self.url))
            .field("secret", &"***")
            .field("timeout", &self.timeout)
            .finish()
    }
}

/// `stacks`: where the server keeps what Terraform stacks need.
///
/// ```yaml
/// stacks:
///   state:
///     store: s3
///     endpoint: https://s3.eu-central-003.backblazeb2.com
///     region: eu-central-003
///     bucket: buckle-state
///     access_key_id: "${{ env.STATE_KEY_ID }}"
///     secret_access_key: "${{ env.STATE_KEY }}"
///   identity:
///     issuer: https://identity.example.com
///     publish:
///       endpoint: https://s3.eu-central-003.backblazeb2.com
///       region: eu-central-003
///       bucket: buckle-identity
///       access_key_id: "${{ env.IDENTITY_KEY_ID }}"
///       secret_access_key: "${{ env.IDENTITY_KEY }}"
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StacksConfig {
    /// Without it the server runs no stacks: a stack's state cannot be made
    /// again, so where it goes is never a guess.
    #[serde(default)]
    pub state: Option<StateStoreConfig>,
    /// Without it no stack may declare an `identity`.
    #[serde(default)]
    pub identity: Option<StackIdentityConfig>,
}

impl StacksConfig {
    /// Where `state` and `identity.publish` stand in server.yaml.
    pub const STATE: &str = "stacks.state";
    pub const PUBLISH: &str = "stacks.identity.publish";

    fn validate(&self) -> buckle_core::Result<()> {
        if let Some(StateStoreConfig::S3(s3)) = &self.state {
            s3.validate(Self::STATE)?;
        }
        if let Some(identity) = &self.identity {
            let public = url::Url::parse(&identity.issuer).is_ok_and(|url| {
                url.scheme() == "https" && url.query().is_none() && url.fragment().is_none()
            });
            if !public {
                return Err(buckle_core::error::user(
                    format!(
                        "`stacks.identity.issuer` ('{}') is not an https URL.",
                        identity.issuer
                    ),
                    &[
                        "Set it to the public address that serves the bucket of `stacks.identity.publish`: clouds read the keys there.",
                    ],
                ));
            }
            identity.publish.validate(Self::PUBLISH)?;
        }
        Ok(())
    }
}

/// `stacks.identity`: the tokens stacks' runs sign in to a cloud with.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StackIdentityConfig {
    /// The tokens' `iss`: the public address of what `publish` holds.
    pub issuer: String,
    /// The bucket the public keys are published to.
    pub publish: S3StoreConfig,
}

/// `stacks.state`: where stacks' (encrypted) state is kept.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "store", rename_all = "lowercase", deny_unknown_fields)]
pub enum StateStoreConfig {
    /// In the server's data directory, which then holds the only copy.
    Disk {},
    /// In an S3-compatible bucket.
    S3(S3StoreConfig),
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct S3StoreConfig {
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    /// Goes before every key.
    #[serde(default)]
    pub prefix: String,
    /// Whether the bucket is in the URL's path or in its host name.
    #[serde(default = "S3StoreConfig::default_path_style")]
    pub path_style: bool,
    pub access_key_id: String,
    pub secret_access_key: String,
}

impl S3StoreConfig {
    fn default_path_style() -> bool {
        true
    }

    fn validate(&self, setting: &'static str) -> buckle_core::Result<()> {
        for (key, value) in [
            ("endpoint", &self.endpoint),
            ("region", &self.region),
            ("bucket", &self.bucket),
            ("access_key_id", &self.access_key_id),
            ("secret_access_key", &self.secret_access_key),
        ] {
            if value.trim().is_empty() {
                return Err(buckle_core::error::user(
                    format!("`{setting}.{key}` is empty."),
                    &["Set it as your S3 provider gives it."],
                ));
            }
        }
        crate::stacks::S3::new(self, setting).map(|_| ())
    }
}

impl std::fmt::Debug for S3StoreConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3StoreConfig")
            .field("endpoint", &redact_url(&self.endpoint))
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("path_style", &self.path_style)
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"***")
            .finish()
    }
}

/// Replaces `${{ env.NAME }}` inside every string scalar, recursively.
pub fn interpolate_env(
    value: &mut serde_yaml::Value,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> buckle_core::Result<()> {
    match value {
        serde_yaml::Value::String(s) => {
            if s.contains("${{") {
                *s = interpolate_str(s, lookup)?;
            }
            Ok(())
        }
        serde_yaml::Value::Sequence(items) => items
            .iter_mut()
            .try_for_each(|v| interpolate_env(v, lookup)),
        serde_yaml::Value::Mapping(map) => map
            .iter_mut()
            .try_for_each(|(_, v)| interpolate_env(v, lookup)),
        _ => Ok(()),
    }
}

fn interpolate_str(
    input: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> buckle_core::Result<String> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 3..];
        let Some(end) = after.find("}}") else {
            return Err(buckle_core::error::user(
                format!("Unterminated `${{{{` expression in configuration value '{input}'."),
                &["Close the expression with `}}`."],
            ));
        };
        let expr = after[..end].trim();
        let Some(var) = expr.strip_prefix("env.") else {
            return Err(buckle_core::error::user(
                format!("Unknown interpolation expression '{expr}'."),
                &["Only `env.VARIABLE_NAME` expressions are supported."],
            ));
        };
        let value = lookup(var).ok_or_else(|| {
            buckle_core::error::user(
                format!("The environment variable `{var}` referenced by the configuration is not set."),
                &["Set the variable in the server's environment (for example through a Nomad template stanza)."],
            )
        })?;
        out.push_str(&value);
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListenConfig {
    pub grpc: String,
    pub http: String,
    #[serde(default)]
    pub tls: TlsConfig,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TlsConfig {
    #[serde(default)]
    pub mode: TlsMode,
    #[serde(default)]
    pub cert: Option<PathBuf>,
    #[serde(default)]
    pub key: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TlsMode {
    /// Generate a certificate on first start under data_dir; agents pin its fingerprint.
    #[default]
    Auto,
    /// Use `cert` and `key`.
    Files,
    /// Plaintext; only sensible when every agent arrives over the tailnet.
    None,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceConfig {
    #[serde(default)]
    pub git: Option<GitSource>,
    /// A local directory (development, or a CI job that already checked out the repo).
    #[serde(default)]
    pub path: Option<PathBuf>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitSource {
    pub url: String,
    #[serde(default = "GitSource::default_branch")]
    pub branch: String,
    #[serde(default = "GitSource::default_poll", with = "humantime_serde")]
    pub poll: Duration,
    #[serde(default)]
    pub credentials: Option<GitCredentials>,
    #[serde(default)]
    pub webhook_secret: Option<String>,
    /// How long one fetch may take before it is interrupted (default 2m).
    #[serde(default = "GitSource::default_fetch_timeout", with = "humantime_serde")]
    pub fetch_timeout: Duration,
}

impl std::fmt::Debug for GitSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitSource")
            .field("url", &redact_url(&self.url))
            .field("branch", &self.branch)
            .field("poll", &self.poll)
            .field("fetch_timeout", &self.fetch_timeout)
            .field("credentials", &self.credentials)
            .field(
                "webhook_secret",
                &self.webhook_secret.as_ref().map(|_| "***"),
            )
            .finish()
    }
}

/// A URL with any embedded password replaced, for logs. A user name with
/// no password is replaced too, since tokens are often passed that way
/// (`https://ghp_…@github.com/…`).
pub fn redact_url(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut u) if u.password().is_some() => {
            let _ = u.set_password(Some("***"));
            u.to_string()
        }
        Ok(mut u) if !u.username().is_empty() => {
            let _ = u.set_username("***");
            u.to_string()
        }
        _ => url.to_owned(),
    }
}

impl GitSource {
    fn default_branch() -> String {
        "main".into()
    }
    fn default_poll() -> Duration {
        Duration::from_secs(30)
    }
    fn default_fetch_timeout() -> Duration {
        Duration::from_secs(120)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitCredentials {
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
}

impl std::fmt::Debug for GitCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitCredentials")
            .field("token", &self.token.as_ref().map(|_| "***"))
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "***"))
            .finish()
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentsConfig {
    #[serde(default = "AgentsConfig::default_auth")]
    pub auth: Vec<AgentAuth>,
    #[serde(default)]
    pub bootstrap_token: Option<String>,
    /// What happens to a host the server has never seen: `auto` makes it
    /// active at once, `approve` leaves it pending for an admin. Under
    /// Tailscale auth, `auto` only activates nodes that `tailscale` admits.
    #[serde(default)]
    pub registration: Registration,
    #[serde(default)]
    pub minimum_agent_version: Option<String>,
    #[serde(default)]
    pub desired_version: Option<String>,
    /// Path to the tailscaled LocalAPI socket for whois.
    #[serde(default = "AgentsConfig::default_tailscale_socket")]
    pub tailscale_socket: PathBuf,
    /// Which tailnet nodes are trusted as agents (design §02, §08).
    #[serde(default)]
    pub tailscale: TailscaleConfig,
    /// TCP proxies (a Tailscale Service host) whose connections may start
    /// with a PROXY protocol v2 header naming the agent's own address, which
    /// whois then identifies. Each entry is an ACL tag (`tag:…`, matched by
    /// whois on the proxy) or an IP address or CIDR range.
    #[serde(default)]
    pub trusted_proxies: Vec<TrustedProxy>,
    /// What a host's own command line may ask of its agent.
    #[serde(default)]
    pub local_runs: LocalRunsConfig,
    /// What the join commands generated for new hosts contain.
    #[serde(default)]
    pub join: JoinConfig,
    /// How long a host may stay disconnected in the middle of its wave
    /// before the rollout counts it as failed.
    #[serde(
        default = "AgentsConfig::default_disconnect_timeout",
        with = "humantime_serde"
    )]
    pub disconnect_timeout: Duration,
    /// How long a host may stay applying (from the Apply being sent or
    /// re-sent) without an ApplyResult before the rollout counts it as failed.
    #[serde(
        default = "AgentsConfig::default_apply_timeout",
        with = "humantime_serde"
    )]
    pub apply_timeout: Duration,
}

impl std::fmt::Debug for AgentsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentsConfig")
            .field("auth", &self.auth)
            .field(
                "bootstrap_token",
                &self.bootstrap_token.as_ref().map(|_| "***"),
            )
            .field("registration", &self.registration)
            .field("minimum_agent_version", &self.minimum_agent_version)
            .field("desired_version", &self.desired_version)
            .field("tailscale_socket", &self.tailscale_socket)
            .field("tailscale", &self.tailscale)
            .field("trusted_proxies", &self.trusted_proxies)
            .field("local_runs", &self.local_runs)
            .field("join", &self.join)
            .field("disconnect_timeout", &self.disconnect_timeout)
            .field("apply_timeout", &self.apply_timeout)
            .finish()
    }
}

impl AgentsConfig {
    fn default_disconnect_timeout() -> Duration {
        Duration::from_secs(600)
    }

    fn default_apply_timeout() -> Duration {
        Duration::from_secs(30 * 60)
    }

    fn default_auth() -> Vec<AgentAuth> {
        vec![AgentAuth::Tailscale, AgentAuth::Token]
    }
    fn default_tailscale_socket() -> PathBuf {
        PathBuf::from("/var/run/tailscale/tailscaled.sock")
    }
}

impl Default for AgentsConfig {
    fn default() -> Self {
        Self {
            auth: Self::default_auth(),
            bootstrap_token: None,
            registration: Registration::default(),
            minimum_agent_version: None,
            desired_version: None,
            tailscale_socket: Self::default_tailscale_socket(),
            tailscale: TailscaleConfig::default(),
            trusted_proxies: Vec::new(),
            local_runs: LocalRunsConfig::default(),
            join: JoinConfig::default(),
            disconnect_timeout: Self::default_disconnect_timeout(),
            apply_timeout: Self::default_apply_timeout(),
        }
    }
}

/// `agents.local_runs`: what `buckle` on a host may ask of the agent running
/// there. Planning and health checks are always allowed (they change
/// nothing); the fleet decides whether a host may be changed from its own
/// command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalRunsConfig {
    /// Whether root on a host may re-apply the revision the host is on
    /// (`buckle apply` there). `on` unless set.
    #[serde(default)]
    pub apply: Switch,
}

impl LocalRunsConfig {
    /// The policy as agents are told it.
    pub fn to_proto(self) -> buckle_proto::v1::LocalRuns {
        buckle_proto::v1::LocalRuns {
            apply_off: self.apply == Switch::Off,
        }
    }
}

/// A setting that is `on` or `off`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Switch {
    #[default]
    On,
    Off,
}

/// An `agents.trusted_proxies` entry: a proxy node's ACL tag, or the
/// addresses its connections arrive from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum TrustedProxy {
    Tag(String),
    Net(ipnet::IpNet),
}

impl TryFrom<String> for TrustedProxy {
    type Error = String;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        if s.starts_with("tag:") && s.len() > 4 {
            return Ok(Self::Tag(s));
        }
        s.parse::<ipnet::IpNet>()
            .or_else(|_| s.parse::<std::net::IpAddr>().map(ipnet::IpNet::from))
            .map(Self::Net)
            .map_err(|_| format!("`{s}` is not a `tag:…`, an IP address or a CIDR range"))
    }
}

impl From<TrustedProxy> for String {
    fn from(p: TrustedProxy) -> Self {
        match p {
            TrustedProxy::Tag(t) => t,
            TrustedProxy::Net(n) => n.to_string(),
        }
    }
}

/// `agents.tailscale`: which tailnet nodes are trusted as agents.
///
/// Every node on the tailnet can reach the gRPC listener, including nodes
/// shared in from other tailnets, so whois alone proves *who* a peer is, not
/// that it belongs to the fleet. A node is admitted when it carries one of
/// `allowed_tags` (ACL tags such as `tag:buckle`; the `tag:` prefix is
/// optional here) or is owned by one of `allowed_users` (exact login names
/// such as `ada@example.com`).
///
/// ```yaml
/// agents:
///   registration: auto
///   tailscale:
///     allowed_tags: ["tag:buckle"]
///     allowed_users: ["ops@example.com"]
/// ```
///
/// * With at least one entry, a node that matches neither list is refused,
///   whether or not it is already registered, and a matching new node is
///   registered according to `registration`.
/// * With both lists empty (the default), nothing is trusted to activate
///   itself: under `registration: auto` a new tailnet node is registered as
///   *pending* and waits for an admin, exactly as under `approve`. The server
///   warns at start-up when this is the case.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TailscaleConfig {
    #[serde(default)]
    pub allowed_tags: Vec<String>,
    #[serde(default)]
    pub allowed_users: Vec<String>,
    /// Joins new hosts to the tailnet from the Add an agent wizard.
    #[serde(default)]
    pub provisioning: Option<TailscaleProvisioning>,
}

/// `agents.tailscale.provisioning`: Tailscale OAuth credentials the server
/// uses to issue the single-use auth key a join command uses to put a new
/// host on the tailnet. The client secret stays on the server: join commands
/// carry only the key.
///
/// ```yaml
/// agents:
///   tailscale:
///     allowed_tags: ["tag:buckle"]
///     provisioning:
///       flow: app
///       client_id: "${{ env.TS_OAUTH_CLIENT_ID }}"
///       client_secret: "${{ env.TS_OAUTH_CLIENT_SECRET }}"
/// ```
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TailscaleProvisioning {
    #[serde(default)]
    pub flow: ProvisioningFlow,
    pub client_id: String,
    pub client_secret: String,
    /// The ACL tags a joined node may carry (the wizard offers them, first
    /// as the default). Absent: `allowed_tags`.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Custom node attributes (`custom:…`) Tailscale stamps on the node;
    /// each must be on the app's `allowedNodeAttributes` (`app` flow only).
    #[serde(default)]
    pub node_attributes: Vec<String>,
    /// Tailscale's API and consent screen; overridden only by tests.
    #[serde(default = "TailscaleProvisioning::default_api_url")]
    pub api_url: String,
    #[serde(default = "TailscaleProvisioning::default_login_url")]
    pub login_url: String,
}

impl std::fmt::Debug for TailscaleProvisioning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TailscaleProvisioning")
            .field("flow", &self.flow)
            .field("client_id", &self.client_id)
            .field("client_secret", &"***")
            .field("tags", &self.tags)
            .field("node_attributes", &self.node_attributes)
            .field("api_url", &self.api_url)
            .field("login_url", &self.login_url)
            .finish()
    }
}

/// How the server gets a new host's Tailscale auth key.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProvisioningFlow {
    /// An OAuth app (device provisioning, scope `auth_keys:create:once`,
    /// redirect URI `{web.base_url}/api/v1/join/tailscale/callback`): the
    /// admin creating each join command consents in Tailscale, and the node
    /// is owned by them and advertises the chosen tags (which they must own
    /// in `tagOwners`).
    #[default]
    App,
    /// An OAuth client (scope `auth_keys`, owning the tags): the server mints
    /// a tagged, pre-approved key itself, with no consent step.
    Client,
}

impl TailscaleProvisioning {
    fn default_api_url() -> String {
        "https://api.tailscale.com".into()
    }
    fn default_login_url() -> String {
        "https://login.tailscale.com".into()
    }
}

/// `agents.join`: what generated join commands point new hosts at.
///
/// ```yaml
/// agents:
///   join:
///     server_url: http://buckle.example.ts.net:7700
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JoinConfig {
    /// The gRPC URL agents dial. Absent: `web.base_url`'s host with the
    /// `listen.grpc` port (`http://` when `listen.tls.mode` is `none`).
    #[serde(default)]
    pub server_url: Option<String>,
    /// Where `install.sh` and `install.ps1` are fetched from (a directory
    /// URL). Absent: this server's own release on GitHub, or the latest
    /// release for a development build.
    #[serde(default)]
    pub install_url: Option<String>,
    /// How long a join command's keys work (default and most 1h, the life
    /// of a Tailscale provisioning key).
    #[serde(default = "JoinConfig::default_ttl", with = "humantime_serde")]
    pub ttl: Duration,
}

impl JoinConfig {
    fn default_ttl() -> Duration {
        Duration::from_secs(3600)
    }
}

impl Default for JoinConfig {
    fn default() -> Self {
        Self {
            server_url: None,
            install_url: None,
            ttl: Self::default_ttl(),
        }
    }
}

impl TailscaleConfig {
    /// Whether any node is restricted at all (some tag or user is listed).
    pub fn is_configured(&self) -> bool {
        !self.allowed_tags.is_empty() || !self.allowed_users.is_empty()
    }

    /// Whether a node with these tags and owner is admitted.
    pub fn admits(&self, tags: &[String], user: Option<&str>) -> bool {
        fn norm(t: &str) -> &str {
            t.strip_prefix("tag:").unwrap_or(t)
        }
        let tagged = tags
            .iter()
            .any(|t| self.allowed_tags.iter().any(|a| norm(a) == norm(t)));
        let owned = user.is_some_and(|u| self.allowed_users.iter().any(|a| a == u));
        tagged || owned
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentAuth {
    Tailscale,
    Token,
    /// An executor inside a cluster presents its workload identity token,
    /// checked against the cluster's `trust`.
    #[serde(rename = "workload_identity")]
    WorkloadIdentity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Registration {
    #[default]
    Auto,
    Approve,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebConfig {
    #[serde(default)]
    pub base_url: Option<String>,
    /// Take the client address (for `client_ip` in ACLs and sign-in rate
    /// limits) from `X-Forwarded-For`, as written by `trusted_proxy_hops`
    /// reverse proxies in front of the server.
    #[serde(default)]
    pub trust_proxy: bool,
    /// How many reverse proxies in front of the server append to
    /// `X-Forwarded-For` (default 1). The client address is the entry that
    /// many places from the right; entries further left are whatever the
    /// client sent and are never trusted.
    #[serde(default)]
    pub trusted_proxy_hops: Option<u32>,
    /// Who may read. Absent means everyone the OIDC provider authenticates (or everyone, without OIDC).
    #[serde(default)]
    pub user_acl: Option<filt_rs::Filter>,
    /// Who may approve, pause, roll back and manage hosts. Absent means
    /// nobody when `oidc` is configured, and everyone without it (sign-in
    /// is then off, for local development).
    #[serde(default)]
    pub admin_acl: Option<filt_rs::Filter>,
    /// Sign-in. Absent turns authentication off: every request is
    /// anonymous, and the ACLs see only its metadata.
    #[serde(default)]
    pub oidc: Option<OidcConfig>,
    /// A tag beside the product name in the UI (and its tab title) naming
    /// this deployment, e.g. `{ name: Production, colour: "#c62828" }`.
    #[serde(default)]
    pub environment: Option<buckle_api::Environment>,
}

impl WebConfig {
    /// What the server should warn about at start-up: settings that leave
    /// the UI more open, or more closed, than an operator may expect.
    pub fn startup_warnings(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        match (&self.oidc, &self.user_acl, &self.admin_acl) {
            (Some(_), user, admin) => {
                if user.is_none() {
                    out.push(
                        "web.oidc is configured without web.user_acl: anyone the identity provider signs in may read the fleet",
                    );
                }
                if admin.is_none() {
                    out.push(
                        "web.oidc is configured without web.admin_acl: nobody may approve, pause, roll back or manage hosts",
                    );
                }
            }
            (None, _, None) => out.push(
                "web.oidc is not configured: sign-in is off and every request may approve, pause, roll back and manage hosts",
            ),
            (None, _, Some(_)) => out.push(
                "web.oidc is not configured: sign-in is off; web.admin_acl sees only request metadata",
            ),
        }
        out
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OidcConfig {
    /// Issuer; discovery at `{endpoint}/.well-known/openid-configuration`.
    pub endpoint: String,
    pub client_id: String,
    pub client_secret: String,
    #[serde(default = "OidcConfig::default_scopes")]
    pub scopes: Vec<String>,
}

impl std::fmt::Debug for OidcConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OidcConfig")
            .field("endpoint", &self.endpoint)
            .field("client_id", &self.client_id)
            .field("client_secret", &"***")
            .field("scopes", &self.scopes)
            .finish()
    }
}

impl OidcConfig {
    fn default_scopes() -> Vec<String> {
        vec!["openid".into(), "profile".into(), "email".into()]
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretsConfig {
    #[serde(default)]
    pub providers: ProvidersConfig,
    /// Environment variables server.yaml interpolates (filled in by
    /// [`ServerConfig::parse`]); the env provider never reads them.
    #[serde(skip)]
    pub reserved_env: std::collections::BTreeSet<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvidersConfig {
    #[serde(default)]
    pub file: Option<FileProviderConfig>,
    #[serde(default)]
    pub env: Option<EnvProviderConfig>,
    /// Development only: commands the exec provider may run.
    #[serde(default)]
    pub exec: Option<ExecProviderConfig>,
}

/// `secrets.providers.env`: which of the server's environment variables
/// fleet secrets may read (`{ env: NAME }` in buckle.yaml).
///
/// Entries are exact names or prefixes ending in `*`. The server never hands
/// out [`EnvProviderConfig::ALWAYS_DENIED`], any variable server.yaml itself
/// interpolates (`${{ env.NAME }}`), or anything in `deny`; when `allow` is
/// given, only matching variables are read at all.
///
/// ```yaml
/// secrets:
///   providers:
///     env:
///       allow: ["FLEET_*"]          # optional; absent means any not denied
///       deny: [AWS_SECRET_ACCESS_KEY]
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvProviderConfig {
    #[serde(default)]
    pub allow: Option<Vec<String>>,
    #[serde(default)]
    pub deny: Vec<String>,
}

impl EnvProviderConfig {
    /// The server's own variables, denied whatever the configuration says.
    pub const ALWAYS_DENIED: &'static [&'static str] = &[
        "BUCKLE_*",
        "OIDC_CLIENT_SECRET",
        "GIT_TOKEN",
        "GIT_WEBHOOK_SECRET",
        "OTEL_EXPORTER_OTLP_HEADERS",
        "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
        "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
        "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
    ];
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileProviderConfig {
    #[serde(default)]
    pub root: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecProviderConfig {
    pub allow: Vec<String>,
}

/// `telemetry`: where traces and metrics go. The binary reads this section
/// (through [`TelemetryConfig::peek`]) before the server starts, to set up
/// OTLP export; `--otel-endpoint` and the standard `OTEL_EXPORTER_OTLP_*`
/// variables take precedence over it.
///
/// ```yaml
/// telemetry:
///   otlp_endpoint: http://otel-collector.example.internal:4317
///   otlp_headers: { x-honeycomb-team: "${{ env.HONEYCOMB_KEY }}" }
///   trace_url_template: https://ui.honeycomb.io/acme/environments/prod/trace?trace_id={trace_id}
/// ```
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelemetryConfig {
    #[serde(default)]
    pub otlp_endpoint: Option<String>,
    /// Extra OTLP headers (often an API key); values are redacted in logs.
    #[serde(default)]
    pub otlp_headers: IndexMap<String, String>,
    /// A link to one trace in the tracing UI, with `{trace_id}` where the
    /// id goes. When set, the API fills `trace_url` beside every `trace_id`
    /// it serves (rollouts and runs), and the UI links to it.
    #[serde(default)]
    pub trace_url_template: Option<String>,
}

/// The placeholder [`TelemetryConfig::trace_url_template`] substitutes.
pub const TRACE_ID_PLACEHOLDER: &str = "{trace_id}";

/// `template` with its `{trace_id}` replaced by `trace_id`, percent-encoded
/// (a W3C trace id is hex, but whatever arrives cannot break the link).
pub fn trace_url(template: &str, trace_id: &str) -> String {
    let id: String = url::form_urlencoded::byte_serialize(trace_id.as_bytes()).collect();
    template.replace(TRACE_ID_PLACEHOLDER, &id)
}

impl TelemetryConfig {
    /// The `telemetry` section of the server.yaml at `path`, interpolated,
    /// for setting up tracing before the server starts. `None` when the file
    /// or the section cannot be read; the full load reports why.
    pub fn peek(path: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(path).ok()?;
        let root: serde_yaml::Value = serde_yaml::from_str(&text).ok()?;
        let mut section = root.get("telemetry")?.clone();
        interpolate_env(&mut section, &|name| std::env::var(name).ok()).ok()?;
        serde_yaml::from_value(section).ok()
    }
}

impl std::fmt::Debug for TelemetryConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelemetryConfig")
            .field("otlp_endpoint", &self.otlp_endpoint)
            .field(
                "otlp_headers",
                &self.otlp_headers.keys().collect::<Vec<_>>(),
            )
            .field("trace_url_template", &self.trace_url_template)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    const EXAMPLE: &str = r#"
listen:
  grpc: "0.0.0.0:7700"
  http: "100.64.0.10:7701"
  tls: { mode: auto }
data_dir: /data
source:
  git:
    url: https://github.com/example/fleet-config.git
    branch: main
    poll: 30s
    credentials: { token: "${{ env.GIT_TOKEN }}" }
agents:
  auth: [tailscale, token]
  bootstrap_token: "${{ env.BUCKLE_BOOTSTRAP_TOKEN }}"
  registration: approve
  minimum_agent_version: "2.0.0"
  tailscale:
    allowed_tags: ["tag:buckle"]
    allowed_users: [ops@example.com]
web:
  base_url: https://buckle.example.ts.net
  user_acl: 'claims.email endswith "@example.com"'
  admin_acl: '"buckle-admins" in claims.groups'
  oidc:
    endpoint: https://auth.example.com
    client_id: buckle
    client_secret: "${{ env.OIDC_CLIENT_SECRET }}"
secrets:
  providers:
    file: { root: /secrets }
    env: {}
"#;

    const S3: &str = "store: s3, endpoint: 'https://s3.example.com', region: r, bucket: b, access_key_id: id, secret_access_key: '${{ env.GIT_TOKEN }}'";

    #[test]
    fn state_goes_to_a_bucket_or_the_disk_once_it_is_said_where() {
        let state = |yaml: &str| {
            with_env(&format!("{EXAMPLE}stacks: {{ state: {{ {yaml} }} }}\n"))
                .unwrap()
                .stacks
                .state
        };
        assert!(with_env(EXAMPLE).unwrap().stacks.state.is_none());
        assert!(matches!(
            state("store: disk"),
            Some(StateStoreConfig::Disk {})
        ));
        let Some(StateStoreConfig::S3(s3)) = state(S3) else {
            panic!("an S3 store");
        };
        assert!(s3.path_style);
        assert!(!format!("{s3:?}").contains(&s3.secret_access_key));
    }

    #[rstest]
    #[case::no_store("bucket: b")]
    #[case::unknown_store("store: ftp")]
    #[case::unknown_key("store: disk, bucket: b")]
    #[case::empty_bucket(&S3.replace("bucket: b", "bucket: ''"))]
    #[case::endpoint_is_no_url(&S3.replace("https://", ""))]
    fn a_state_store_that_cannot_work_is_a_start_up_error(#[case] yaml: &str) {
        assert!(with_env(&format!("{EXAMPLE}stacks: {{ state: {{ {yaml} }} }}\n")).is_err());
    }

    #[rstest]
    #[case::a_public_address("https://id.example.com/stacks", true)]
    #[case::plain_http("http://id.example.com", false)]
    #[case::a_name("buckle", false)]
    #[case::a_query("https://id.example.com/?a=b", false)]
    fn clouds_reach_the_issuer_of_stacks_tokens(#[case] issuer: &str, #[case] ok: bool) {
        let bucket = S3.replace("store: s3, ", "");
        let config = with_env(&format!(
            "{EXAMPLE}stacks: {{ identity: {{ issuer: '{issuer}', publish: {{ {bucket} }} }} }}\n"
        ));
        assert_eq!(config.is_ok(), ok, "{config:?}");
    }

    fn with_env(text: &str) -> buckle_core::Result<ServerConfig> {
        let mut value: serde_yaml::Value = serde_yaml::from_str(text).unwrap();
        let lookup = |name: &str| match name {
            "GIT_TOKEN" => Some("ghp_x".to_string()),
            "BUCKLE_BOOTSTRAP_TOKEN" => Some("boot".to_string()),
            "OIDC_CLIENT_SECRET" => Some("shh".to_string()),
            _ => None,
        };
        interpolate_env(&mut value, &lookup)?;
        let cfg: ServerConfig = serde_yaml::from_value(value).to_human_error()?;
        cfg.validate()?;
        Ok(cfg)
    }

    #[rstest]
    #[case::defaults_to_the_base_url("", Some("https://buckle.example.ts.net"))]
    #[case::explicit_issuer("identity: { issuer: https://id.example }", Some("https://id.example"))]
    #[case::longest_ttl("identity: { ttl: 1h }", Some("https://buckle.example.ts.net"))]
    #[case::ttl_too_long("identity: { ttl: 2h }", None)]
    #[case::ttl_too_short("identity: { ttl: 10s }", None)]
    #[case::empty_issuer("identity: { issuer: '' }", None)]
    fn identity_issuer_and_ttl(#[case] extra: &str, #[case] issuer: Option<&str>) {
        let cfg = with_env(&format!("{EXAMPLE}{extra}\n"));
        assert_eq!(cfg.ok().map(|c| c.identity_issuer()).as_deref(), issuer);
    }

    #[test]
    fn parses_the_documented_example_with_interpolation() {
        let cfg = with_env(EXAMPLE).expect("config parses");
        assert_eq!(
            cfg.source.git.as_ref().unwrap().poll,
            Duration::from_secs(30)
        );
        assert_eq!(
            cfg.source
                .git
                .as_ref()
                .unwrap()
                .credentials
                .as_ref()
                .unwrap()
                .token
                .as_deref(),
            Some("ghp_x")
        );
        assert_eq!(cfg.agents.bootstrap_token.as_deref(), Some("boot"));
        assert_eq!(cfg.agents.registration, Registration::Approve);
        assert_eq!(
            cfg.agents.auth,
            vec![AgentAuth::Tailscale, AgentAuth::Token]
        );
        assert!(cfg.agents.tailscale.admits(&["tag:buckle".into()], None));
        assert!(cfg.agents.tailscale.admits(&[], Some("ops@example.com")));
        assert!(!cfg.agents.tailscale.admits(&[], Some("eve@example.com")));
        assert_eq!(cfg.web.oidc.as_ref().unwrap().client_secret, "shh");
        assert!(cfg.web.admin_acl.is_some());
        assert_eq!(cfg.listen.tls.mode, TlsMode::Auto);
    }

    #[test]
    fn unset_variables_are_errors_naming_the_variable() {
        let mut value: serde_yaml::Value = serde_yaml::from_str("a: \"${{ env.NOPE }}\"").unwrap();
        let err = interpolate_env(&mut value, &|_| None).unwrap_err();
        assert!(err.description().contains("NOPE"));
    }

    #[rstest]
    #[case("plain", "plain")]
    #[case("${{ env.A }}", "1")]
    #[case("x-${{env.A}}-${{ env.B }}", "x-1-2")]
    fn interpolation_handles_multiple_expressions(#[case] input: &str, #[case] expected: &str) {
        let lookup = |n: &str| match n {
            "A" => Some("1".to_string()),
            "B" => Some("2".to_string()),
            _ => None,
        };
        assert_eq!(interpolate_str(input, &lookup).unwrap(), expected);
    }

    #[test]
    fn debug_output_redacts_secrets() {
        let cfg = with_env(EXAMPLE).unwrap();
        let dbg = format!("{cfg:?}");
        for secret in ["ghp_x", "boot", "shh"] {
            assert!(
                !dbg.contains(&format!("\"{secret}\"")),
                "{secret} leaked: {dbg}"
            );
        }
        assert_eq!(cfg.agents.disconnect_timeout, Duration::from_secs(600));
        assert_eq!(cfg.agents.apply_timeout, Duration::from_secs(1800));
        assert_eq!(
            redact_url("https://user:pw@github.com/x.git"),
            "https://user:***@github.com/x.git"
        );
        assert_eq!(
            redact_url("https://ghp_token@github.com/x.git"),
            "https://***@github.com/x.git"
        );
        assert_eq!(
            cfg.source.git.as_ref().unwrap().fetch_timeout,
            Duration::from_secs(120)
        );
    }

    #[test]
    fn interpolated_variables_are_reserved_from_the_env_provider() {
        // SAFETY: the variable is unique to this test.
        unsafe { std::env::set_var("BUCKLE_CFG_TEST_TOKEN", "boot") };
        let cfg = ServerConfig::parse(
            "listen: { grpc: \"127.0.0.1:0\", http: \"127.0.0.1:0\" }\nsource: { path: /x }\nagents: { bootstrap_token: \"${{ env.BUCKLE_CFG_TEST_TOKEN }}\" }\nsecrets: { providers: { env: { deny: [AWS_*] } } }\n",
        )
        .unwrap();
        assert!(cfg.secrets.reserved_env.contains("BUCKLE_CFG_TEST_TOKEN"));
        assert_eq!(
            cfg.secrets.providers.env.as_ref().unwrap().deny,
            vec!["AWS_*".to_string()]
        );
    }

    #[rstest]
    #[case::tag("tag:nomad-tailscale", true)]
    #[case::address("100.64.0.9", true)]
    #[case::range("172.16.0.0/12", true)]
    #[case::ipv6("fd7a:115c:a1e0::/48", true)]
    #[case::bare_name("nomad-tailscale", false)]
    #[case::empty_tag("tag:", false)]
    fn trusted_proxies_are_tags_or_addresses(#[case] entry: &str, #[case] ok: bool) {
        let yaml = EXAMPLE.replace(
            "  registration: approve\n",
            &format!("  registration: approve\n  trusted_proxies: [\"{entry}\"]\n"),
        );
        assert_eq!(with_env(&yaml).is_ok(), ok);
    }

    #[rstest]
    #[case::unset("", Some(Switch::On))]
    #[case::on("  local_runs: { apply: on }\n", Some(Switch::On))]
    #[case::off("  local_runs: { apply: off }\n", Some(Switch::Off))]
    #[case::neither("  local_runs: { apply: sometimes }\n", None)]
    fn hosts_may_apply_from_their_own_command_line_unless_turned_off(
        #[case] setting: &str,
        #[case] expected: Option<Switch>,
    ) {
        let yaml = EXAMPLE.replace(
            "  registration: approve\n",
            &format!("  registration: approve\n{setting}"),
        );
        let apply = with_env(&yaml).ok().map(|cfg| cfg.agents.local_runs.apply);
        assert_eq!(apply, expected);
        if let Some(apply) = expected {
            let told = LocalRunsConfig { apply }.to_proto();
            assert_eq!(told.apply_off, apply == Switch::Off);
        }
    }

    const PROVISIONING: &str = "  tailscale:\n    allowed_tags: [\"tag:buckle\"]\n    provisioning: { client_id: c, client_secret: shh }\n";

    #[test]
    fn tailscale_provisioning_parses_with_tailscales_endpoints() {
        let yaml = EXAMPLE.replace(
            "  tailscale:\n    allowed_tags: [\"tag:buckle\"]\n    allowed_users: [ops@example.com]\n",
            PROVISIONING,
        );
        let cfg = with_env(&yaml).unwrap();
        let p = cfg.agents.tailscale.provisioning.as_ref().unwrap();
        assert_eq!(p.api_url, "https://api.tailscale.com");
        assert_eq!(cfg.agents.join.ttl, Duration::from_secs(3600));
        assert!(!format!("{cfg:?}").contains("shh"));
    }

    #[test]
    fn the_client_flow_needs_no_callback_but_needs_tags() {
        let client = PROVISIONING.replace("{ client_id", "{ flow: client, client_id");
        let yaml = EXAMPLE
            .replace(
                "  tailscale:\n    allowed_tags: [\"tag:buckle\"]\n    allowed_users: [ops@example.com]\n",
                &client,
            )
            .replace("  base_url: https://buckle.example.ts.net\n", "");
        let yaml = yaml.split("  oidc:").next().unwrap().to_owned();
        let cfg = with_env(&yaml).unwrap();
        let p = cfg.agents.tailscale.provisioning.as_ref().unwrap();
        assert_eq!(p.flow, ProvisioningFlow::Client);

        let untagged = yaml.replace("    allowed_tags: [\"tag:buckle\"]\n", "");
        let err = with_env(&untagged).unwrap_err();
        assert!(err.description().contains("tags"), "{}", err.description());
    }

    #[rstest]
    #[case::no_base_url("  base_url: https://buckle.example.ts.net\n", "", "web.base_url")]
    #[case::no_tailscale_auth("  auth: [tailscale, token]\n", "  auth: [token]\n", "agents.auth")]
    #[case::long_ttl(
        "  registration: approve\n",
        "  registration: approve\n  join: { ttl: 2h }\n",
        "agents.join.ttl"
    )]
    fn provisioning_needs_a_callback_and_tailscale_auth(
        #[case] from: &str,
        #[case] to: &str,
        #[case] named: &str,
    ) {
        let yaml = EXAMPLE
            .replace(
                "  tailscale:\n    allowed_tags: [\"tag:buckle\"]\n    allowed_users: [ops@example.com]\n",
                PROVISIONING,
            )
            .replace(from, to);
        let yaml = if named == "web.base_url" {
            // OIDC needs a base URL too; take it out of the picture.
            yaml.split("  oidc:").next().unwrap().to_owned()
        } else {
            yaml
        };
        let err = with_env(&yaml).unwrap_err();
        assert!(err.description().contains(named), "{}", err.description());
    }

    #[rstest]
    #[case::named_and_coloured("{ name: Production, colour: \"#c62828\" }", None)]
    #[case::name_only("{ name: Staging }", None)]
    #[case::blank_name("{ name: \" \" }", Some("web.environment.name"))]
    #[case::not_hex("{ name: Production, colour: red }", Some("web.environment.colour"))]
    fn the_environment_tag_needs_a_name_and_a_hex_colour(
        #[case] env: &str,
        #[case] refused: Option<&str>,
    ) {
        let yaml = EXAMPLE.replace(
            "  base_url: https://buckle.example.ts.net\n",
            &format!("  base_url: https://buckle.example.ts.net\n  environment: {env}\n"),
        );
        match (with_env(&yaml), refused) {
            (Ok(config), None) => assert!(config.web.environment.is_some()),
            (Err(err), Some(named)) => {
                assert!(err.description().contains(named), "{}", err.description())
            }
            (other, _) => panic!("unexpected: {:?}", other.map(|c| c.web.environment)),
        }
    }

    #[rstest]
    #[case::one(
        "[{ name: automate, url: \"https://a.example/hook\", secret: s }]",
        None
    )]
    #[case::unnamed(
        "[{ name: \"\", url: \"https://a.example\", secret: s }]",
        Some("name")
    )]
    #[case::duplicate(
        "[{ name: a, url: \"https://a.example\", secret: s }, { name: a, url: \"https://b.example\", secret: s }]",
        Some("named 'a'")
    )]
    #[case::not_http("[{ name: a, url: \"ftp://a.example\", secret: s }]", Some("http(s)"))]
    #[case::no_secret(
        "[{ name: a, url: \"https://a.example\", secret: \" \" }]",
        Some("secret")
    )]
    fn notification_webhooks_need_a_name_url_and_secret(
        #[case] hooks: &str,
        #[case] refused: Option<&str>,
    ) {
        match (
            with_env(&format!(
                "{EXAMPLE}notifications: {{ webhooks: {hooks} }}\n"
            )),
            refused,
        ) {
            (Ok(c), None) => {
                assert_eq!(c.notifications.webhooks[0].timeout, Duration::from_secs(10));
                assert!(
                    !format!("{c:?}").contains("secret: \"s\""),
                    "the secret is redacted"
                );
            }
            (Err(e), Some(named)) => {
                assert!(e.description().contains(named), "{}", e.description())
            }
            (other, _) => panic!("unexpected: {:?}", other.map(|c| c.notifications)),
        }
    }

    #[test]
    fn an_empty_webhook_secret_is_refused() {
        let yaml = EXAMPLE.replace(
            "    poll: 30s\n",
            "    poll: 30s\n    webhook_secret: \"\"\n",
        );
        let err = with_env(&yaml).unwrap_err();
        assert!(err.description().contains("webhook_secret"));
    }

    #[test]
    fn the_telemetry_section_can_be_read_before_the_server_starts() {
        // SAFETY: the variable is unique to this test.
        unsafe { std::env::set_var("BUCKLE_CFG_TEST_OTLP_KEY", "k3y") };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.yaml");
        std::fs::write(
            &path,
            "listen: { grpc: x, http: y }\nsource: { path: /x }\ntelemetry:\n  otlp_endpoint: http://collector:4317\n  otlp_headers: { x-api-key: \"${{ env.BUCKLE_CFG_TEST_OTLP_KEY }}\" }\n",
        )
        .unwrap();
        let t = TelemetryConfig::peek(&path).unwrap();
        assert_eq!(t.otlp_endpoint.as_deref(), Some("http://collector:4317"));
        assert_eq!(t.otlp_headers["x-api-key"], "k3y");
        assert!(!format!("{t:?}").contains("k3y"));
        assert!(TelemetryConfig::peek(&dir.path().join("missing.yaml")).is_none());
    }

    #[rstest]
    #[case(true, false, false, &["without web.user_acl", "without web.admin_acl"])]
    #[case(true, true, true, &[])]
    #[case(true, true, false, &["without web.admin_acl"])]
    #[case(false, false, false, &["every request may approve"])]
    #[case(false, false, true, &["only request metadata"])]
    fn startup_warnings_name_what_is_open_or_shut(
        #[case] oidc: bool,
        #[case] user_acl: bool,
        #[case] admin_acl: bool,
        #[case] expected: &[&str],
    ) {
        let web = WebConfig {
            base_url: Some("https://buckle.example".into()),
            user_acl: user_acl.then(|| filt_rs::Filter::new("true").unwrap()),
            admin_acl: admin_acl.then(|| filt_rs::Filter::new("true").unwrap()),
            oidc: oidc.then(|| OidcConfig {
                endpoint: "https://auth.example".into(),
                client_id: "c".into(),
                client_secret: "s".into(),
                scopes: vec![],
            }),
            ..Default::default()
        };
        let warnings = web.startup_warnings();
        assert_eq!(warnings.len(), expected.len(), "{warnings:?}");
        for (w, e) in warnings.iter().zip(expected) {
            assert!(w.contains(e), "{w:?} should mention {e:?}");
        }
    }

    #[test]
    fn a_trace_url_template_needs_the_placeholder_and_fills_it() {
        let yaml = format!(
            "{EXAMPLE}telemetry:\n  trace_url_template: https://ui.honeycomb.io/acme/trace?trace_id={{trace_id}}\n"
        );
        let cfg = with_env(&yaml).unwrap();
        let template = cfg.telemetry.trace_url_template.as_deref().unwrap();
        assert_eq!(
            trace_url(template, "00af7651"),
            "https://ui.honeycomb.io/acme/trace?trace_id=00af7651"
        );
        assert_eq!(
            trace_url(template, "a&b"),
            "https://ui.honeycomb.io/acme/trace?trace_id=a%26b"
        );
        let missing = format!(
            "{EXAMPLE}telemetry:\n  trace_url_template: https://ui.honeycomb.io/acme/trace\n"
        );
        let err = with_env(&missing).unwrap_err();
        assert!(err.description().contains("trace_url_template"), "{err}");
    }

    #[test]
    fn oidc_requires_a_base_url() {
        let yaml = EXAMPLE.replace("  base_url: https://buckle.example.ts.net\n", "");
        assert!(with_env(&yaml).is_err());
    }
}
