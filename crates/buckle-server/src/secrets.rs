//! Server-side secret resolution, scoped per host (design §06).
//!
//! The server resolves `fleet.secrets` with its own providers and sends each
//! host only the secrets referenced by the modules (and vars overlays) its
//! labels, facts and groups select. A `when` that tests a secret is
//! evaluated here, with the value resolved on the server, so a module's
//! secrets go only to the hosts the module actually selects.

use crate::config::{EnvProviderConfig, SecretsConfig};
use crate::stacks::Published;
use buckle_core::engine::Revision;
use buckle_core::secrets::providers::{ExecProvider, FileProvider, ScopedEnvProvider};
use buckle_core::secrets::redact::Redactor;
use buckle_core::secrets::sinks::{Sink as _, TransportSink};
use buckle_core::secrets::{InstallKey, Resolver, Secret, SecretStore};
use buckle_core::selectors::{HostContext, PluginIdentity};
use buckle_core::stacks::OutputRef;
use buckle_proto::v1::{SecretBundle, SecretValue};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Resolves and scopes secrets for hosts.
#[derive(Clone)]
pub struct ServerSecrets {
    resolver: Arc<Resolver>,
    /// The server's install key: cluster targets' fingerprint keys derive
    /// from it.
    key: Arc<InstallKey>,
    /// What applied stacks published. A target is given the outputs it reads
    /// with its secrets, of which the sensitive ones are more.
    pub outputs: Published,
    /// What each workload of a revision mentions: a rollout asks once for
    /// every placement.
    mentioned: Arc<Mutex<Mentioned>>,
    /// The last values that each secret had, by its name: one that was
    /// replaced may still be shown by what has it. Kept across restarts.
    seen: Arc<Mutex<Seen>>,
    /// Why each secret that could not be read last time could not be.
    unread: Arc<Mutex<HashMap<String, String>>>,
    /// Texts that the server wrote itself, with no value of a secret in them,
    /// which a plugin hands back as its own.
    vouched: Arc<Mutex<VecDeque<[u8; 32]>>>,
}

/// So many texts of the server's are vouched for at once.
const VOUCHED: usize = 256;

/// The earlier values of secrets, and the file that they are kept in,
/// encrypted with a key that comes from the install key.
#[derive(Default)]
struct Seen {
    values: HashMap<String, VecDeque<Secret>>,
    file: Option<PathBuf>,
}

/// A value of so many bytes is in a text for no other reason than that it is the
/// secret.
const UNLIKELY: usize = 8;

/// So many values of one secret are remembered.
const SEEN: usize = 4;

/// A revision's id, and the secrets its workloads mention by their path.
type Mentioned = (String, HashMap<String, BTreeSet<String>>);

impl std::fmt::Debug for ServerSecrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ServerSecrets(..)")
    }
}

impl ServerSecrets {
    /// Builds a resolver from `secrets.providers` in server.yaml.
    pub fn new(config: &SecretsConfig, key: InstallKey) -> Self {
        let derive_from = Arc::new(key.clone());
        let mut resolver = Resolver::new(key);
        if let Some(file) = &config.providers.file {
            if file.root.is_none() {
                tracing::warn!(
                    "secrets.providers.file has no root: fleet secrets may read any file the server can"
                );
            }
            resolver = resolver.with_provider(FileProvider {
                root: file.root.clone(),
            });
        }
        if let Some(env) = &config.providers.env {
            let mut deny: Vec<String> = EnvProviderConfig::ALWAYS_DENIED
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
            deny.extend(config.reserved_env.iter().cloned());
            deny.extend(env.deny.iter().cloned());
            resolver = resolver.with_provider(ScopedEnvProvider {
                allow: env.allow.clone(),
                deny,
            });
        }
        if let Some(exec) = &config.providers.exec {
            tracing::warn!(
                allow = ?exec.allow,
                "the exec secret provider is enabled; it is meant for local development only"
            );
            resolver = resolver.with_provider(ExecProvider::new(exec.allow.clone()));
        }
        Self {
            resolver: Arc::new(resolver),
            outputs: Published::in_memory(derive_from.clone()),
            key: derive_from,
            mentioned: Arc::default(),
            seen: Arc::default(),
            unread: Arc::default(),
            vouched: Arc::default(),
        }
    }

    /// Keeps the earlier values of secrets in `file`, encrypted, so that what
    /// has one that was replaced before a restart is still masked after it.
    /// One that cannot be read is started afresh.
    pub fn with_seen(self, file: PathBuf) -> Self {
        let key = self.seen_key();
        let values = match std::fs::read(&file) {
            Ok(sealed) => match kept::open(&key, &sealed) {
                Some(kept) => kept
                    .into_iter()
                    .map(|(name, values)| {
                        let values = values.into_iter().take(SEEN);
                        let values =
                            values.map(|value| Secret::new(name.as_str(), value, &self.key));
                        let values = values.collect();
                        (name, values)
                    })
                    .collect(),
                None => {
                    tracing::warn!(file = %file.display(), "the earlier values of secrets cannot be read; what holds one that was replaced before now is withheld");
                    HashMap::new()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(e) => {
                tracing::warn!(file = %file.display(), error = %e, "the earlier values of secrets cannot be read");
                HashMap::new()
            }
        };
        *self.seen.lock().unwrap() = Seen {
            values,
            file: Some(file),
        };
        self
    }

    fn seen_key(&self) -> Vec<u8> {
        TransportSink.key_bytes(&self.key.derive("seen-secrets", ""))
    }

    /// Keeps the outputs of stacks in `dir`.
    pub fn with_outputs(mut self, dir: std::path::PathBuf) -> Self {
        self.outputs = Published::open(dir, self.key.clone());
        self
    }

    /// The key a cluster target's executors fingerprint planned values with
    /// (Nomad variable items): one per target, the same for every executor
    /// and every restart, so plan digests do not depend on who planned.
    pub fn fingerprint_key(&self, target: &str) -> Vec<u8> {
        TransportSink.key_bytes(&self.key.derive("cluster-fingerprints", target))
    }

    /// The bundle a cluster target's executor receives with a targeted
    /// Assign: the secrets its selected workloads, matching vars overlays and
    /// `secret://` identity reference, of which `executor` (the receiving
    /// host's trust context) may hold each.
    pub async fn for_cluster(
        &self,
        revision: &Revision,
        ctx: &HostContext,
        executor: &PluginIdentity,
        identity: Option<&str>,
    ) -> SecretBundle {
        let (store, _) = self.on_cluster(revision, ctx, executor, identity).await;
        Self::packed(&store)
    }

    /// As [`Self::for_cluster`], for the server to render them for `executor`.
    /// With the names of those that have no value now.
    pub async fn on_cluster(
        &self,
        revision: &Revision,
        ctx: &HostContext,
        executor: &PluginIdentity,
        identity: Option<&str>,
    ) -> (SecretStore, Vec<String>) {
        let mentioned = |workload: &buckle_core::engine::LoadedWorkload| {
            let mut known = self.mentioned.lock().unwrap();
            if known.0 != revision.id.0 {
                *known = (revision.id.0.clone(), HashMap::new());
            }
            known
                .1
                .entry(workload.config.path().to_string())
                .or_insert_with(|| buckle_core::engine::workload_secrets(workload))
                .clone()
        };
        let mut names =
            buckle_core::engine::secret_names_for_cluster(revision, ctx, identity, mentioned);
        Self::cap(revision, executor, &mut names);
        let reads = buckle_core::engine::outputs_for_cluster(revision, ctx);
        let store = self.store(revision, &names, &reads).await;
        names.retain(|name| store.get(name).is_none());
        (store, names.into_iter().collect())
    }

    /// What takes the values of `store` out of a text, and those that its secrets
    /// and `missing` ones had before. So are all others that are too long to be
    /// in it by chance: a unit that has just stopped using one still has it.
    pub fn redactor(&self, store: &SecretStore, missing: &[String]) -> Redactor {
        let seen = self.seen.lock().unwrap();
        let named = store.iter().map(|secret| secret.name());
        let named: BTreeSet<&str> = named.chain(missing.iter().map(String::as_str)).collect();
        let long = |v: &&Secret| v.reveal(TransportSink.witness()).len() >= UNLIKELY;
        let before = seen.values.iter().flat_map(|(name, values)| {
            let all = named.contains(name.as_str());
            values.iter().filter(move |value| all || long(value))
        });
        Redactor::of(store.iter().chain(before), true)
    }

    /// Whether any value of the secret `name` is known, from now or before.
    pub fn has_seen(&self, name: &str) -> bool {
        self.seen.lock().unwrap().values.contains_key(name)
    }

    /// Why the secret `name` could not be read the last time that it was
    /// asked for.
    pub fn why_unread(&self, name: &str) -> Option<String> {
        self.unread.lock().unwrap().get(name).cloned()
    }

    /// Says that the server wrote `text` itself and that it holds no secret.
    pub fn vouch(&self, text: &str) {
        let mut vouched = self.vouched.lock().unwrap();
        vouched.truncate(VOUCHED - 1);
        vouched.push_front(kept::digest(text));
    }

    /// Whether the server wrote `text`, as [`Self::vouch`] says.
    pub fn vouched(&self, text: &str) -> bool {
        let digest = kept::digest(text);
        self.vouched.lock().unwrap().contains(&digest)
    }

    fn remember(&self, secret: &Secret) {
        let mut seen = self.seen.lock().unwrap();
        let values = seen.values.entry(secret.name().to_owned()).or_default();
        if values
            .iter()
            .any(|value| value.fingerprint() == secret.fingerprint())
        {
            return;
        }
        values.truncate(SEEN - 1);
        values.push_front(secret.clone());
        let Some(file) = seen.file.clone() else {
            return;
        };
        let all = seen.values.iter().map(|(name, values)| {
            let values = values
                .iter()
                .map(|v| v.reveal(TransportSink.witness()).to_owned());
            (name.clone(), values.collect())
        });
        if let Err(e) = kept::save(&file, &self.seen_key(), all.collect()) {
            tracing::warn!(file = %file.display(), error = %e, "the earlier values of secrets could not be kept; after a restart, what holds one is withheld");
        }
    }

    /// Drops from `names` the secrets whose `allow` does not select the
    /// receiving plugin, so nothing it reports can widen what it is sent.
    pub fn cap(revision: &Revision, receiver: &PluginIdentity, names: &mut BTreeSet<String>) {
        names.retain(|name| {
            let allowed = revision
                .fleet
                .secrets
                .get(name)
                .and_then(|decl| decl.allow.as_ref())
                .is_none_or(|allow| receiver.matches(allow));
            if !allowed {
                tracing::debug!(secret = %name, buckle.plugin = %receiver, "a secret's `allow` does not select the plugin; withheld");
            }
            allowed
        });
    }

    /// Names of secret references in `text` (`secrets.NAME`,
    /// `secrets["NAME"]`), as the revision validator finds them.
    pub fn references(text: &str) -> BTreeSet<String> {
        buckle_core::engine::validate::secret_references(text)
    }

    /// The declared secrets that some module's or vars overlay's `when`
    /// tests.
    pub fn condition_names(revision: &Revision) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        for module in &revision.modules {
            if let Some(when) = &module.config.when {
                names.extend(Self::references(when.raw()));
            }
        }
        for overlay in &revision.fleet.vars {
            if let Some(when) = &overlay.when {
                names.extend(Self::references(when.raw()));
            }
        }
        names.retain(|n| revision.fleet.secrets.contains_key(n));
        names
    }

    /// The declared secrets the host's selected modules and matching vars
    /// overlays reference, with every `when` evaluated on the server: the
    /// secrets a condition tests are resolved here first (one that cannot
    /// be resolved is absent, as it would be on the agent).
    pub async fn scoped_names(&self, revision: &Revision, ctx: &HostContext) -> BTreeSet<String> {
        let conditions = Self::condition_names(revision);
        if conditions.is_empty() {
            return Self::scoped_names_with(revision, ctx);
        }
        let store = self.resolve(revision, &conditions).await;
        let ctx = ctx.clone().with_secrets(Arc::new(store));
        Self::scoped_names_with(revision, &ctx)
    }

    /// [`Self::scoped_names`] against a context that already carries the
    /// secrets the conditions test (or deliberately none). A module whose
    /// `when` reads facts the server has not received from the host yet is
    /// counted as selected: the agent decides with the real facts, and
    /// withholding the secret would fail its first plan
    /// ([`buckle_core::engine::secret_names_for_host`]).
    pub fn scoped_names_with(revision: &Revision, ctx: &HostContext) -> BTreeSet<String> {
        buckle_core::engine::secret_names_for_host(revision, ctx)
    }

    /// Resolves `names` (which must be declared by the revision). Secrets
    /// that fail to resolve are left out and logged by name.
    async fn resolve(&self, revision: &Revision, names: &BTreeSet<String>) -> SecretStore {
        let mut store = SecretStore::new();
        for name in names {
            let Some(reference) = revision.fleet.secrets.get(name) else {
                continue;
            };
            match self.resolver.resolve_one(name, &reference.source).await {
                Ok(secret) => {
                    self.unread.lock().unwrap().remove(name);
                    self.remember(&secret);
                    store.insert(secret)
                }
                Err(e) => {
                    tracing::warn!(secret = %name, error = %e, "a secret could not be resolved");
                    let why = e.description().to_string();
                    self.unread.lock().unwrap().insert(name.clone(), why);
                }
            }
        }
        store
    }

    /// The secrets `names` that `revision` declares and the outputs `reads`
    /// lists, for the server itself to compare.
    pub async fn store(
        &self,
        revision: &Revision,
        names: &BTreeSet<String>,
        reads: &BTreeSet<OutputRef>,
    ) -> SecretStore {
        let mut store = self.resolve(revision, names).await;
        store.extend(&self.outputs.pick(reads));
        store
    }

    /// Resolves `names` (which must be declared by the revision) into a bundle,
    /// with the outputs `reads` lists. Secrets that fail to resolve are left out
    /// and logged by name; outputs no stack has published are left out.
    pub async fn bundle(
        &self,
        revision: &Revision,
        names: &BTreeSet<String>,
        reads: &BTreeSet<OutputRef>,
    ) -> SecretBundle {
        Self::packed(&self.store(revision, names, reads).await)
    }

    fn packed(store: &SecretStore) -> SecretBundle {
        SecretBundle {
            secrets: store
                .export(&TransportSink)
                .into_iter()
                .map(|(name, fingerprint, value)| SecretValue {
                    name,
                    value,
                    fingerprint: fingerprint.as_hex(),
                })
                .collect(),
        }
    }

    /// The bundle a host's Welcome/Assign carries for `revision`: what its
    /// selected modules reference (`ctx`), capped by each secret's `hosts`
    /// (`trusted`, the host's trust context).
    pub async fn for_host(
        &self,
        revision: &Revision,
        ctx: &HostContext,
        trusted: &PluginIdentity,
    ) -> SecretBundle {
        let mut names = self.scoped_names(revision, ctx).await;
        Self::cap(revision, trusted, &mut names);
        let reads = buckle_core::engine::outputs_for_host(revision, ctx);
        self.bundle(revision, &names, &reads).await
    }

    /// What a plugin that serves `stack`'s target is given for it: the secrets
    /// it uses, as far as each `allow` selects the plugin, and the outputs of
    /// others that it reads.
    pub async fn for_stack(
        &self,
        revision: &Revision,
        stack: &buckle_core::engine::LoadedStack,
        plugin: &PluginIdentity,
    ) -> SecretBundle {
        let mut names = stack.secret_names(revision);
        Self::cap(revision, plugin, &mut names);
        self.bundle(revision, &names, &stack.reads()).await
    }

    /// A FetchSecrets answer: only names the revision declares, the host's
    /// selected modules reference and its `hosts` caps allow. An output of a
    /// stack is asked for as `stacks.NAME.outputs.KEY`.
    pub async fn fetch(
        &self,
        revision: &Revision,
        ctx: &HostContext,
        trusted: &PluginIdentity,
        requested: &[String],
    ) -> SecretBundle {
        let mut allowed = self.scoped_names(revision, ctx).await;
        Self::cap(revision, trusted, &mut allowed);
        let names: BTreeSet<String> = requested
            .iter()
            .filter(|n| allowed.contains(*n))
            .cloned()
            .collect();
        let mut reads = buckle_core::engine::outputs_for_host(revision, ctx);
        reads.retain(|output| requested.contains(&output.secret_name()));
        self.bundle(revision, &names, &reads).await
    }
}

/// The file that the earlier values of secrets are kept in: AES-256-GCM, with
/// a fresh nonce each time that it is written.
mod kept {
    use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
    use std::collections::BTreeMap;
    use std::io::Write as _;
    use std::path::Path;

    const MAGIC: &[u8] = b"buckle seen secrets 1\n";

    type Values = BTreeMap<String, Vec<String>>;

    fn key(bytes: &[u8]) -> Option<LessSafeKey> {
        let key = UnboundKey::new(&AES_256_GCM, bytes).ok()?;
        Some(LessSafeKey::new(key))
    }

    pub(super) fn digest(text: &str) -> [u8; 32] {
        use sha2::Digest as _;
        sha2::Sha256::digest(text.as_bytes()).into()
    }

    /// What [`save`] wrote, or `None` for a file that is not one of its.
    pub(super) fn open(bytes: &[u8], sealed: &[u8]) -> Option<Values> {
        let rest = sealed.strip_prefix(MAGIC)?;
        let (nonce, text) = rest.split_at_checked(NONCE_LEN)?;
        let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
        let mut text = text.to_vec();
        let opened = key(bytes)?
            .open_in_place(nonce, Aad::from(MAGIC), &mut text)
            .ok()?;
        serde_json::from_slice(opened).ok()
    }

    pub(super) fn save(file: &Path, bytes: &[u8], values: Values) -> std::io::Result<()> {
        let failed = |_| std::io::Error::other("the values could not be encrypted");
        let mut text = serde_json::to_vec(&values).map_err(std::io::Error::other)?;
        drop(values);
        let mut nonce = [0; NONCE_LEN];
        aws_lc_rs::rand::fill(&mut nonce).map_err(failed)?;
        let sealing = Nonce::try_assume_unique_for_key(&nonce).map_err(failed)?;
        let key = key(bytes).ok_or_else(|| std::io::Error::other("no key"))?;
        key.seal_in_place_append_tag(sealing, Aad::from(MAGIC), &mut text)
            .map_err(failed)?;
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let partial = file.with_extension("partial");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut out = options.open(&partial)?;
        out.write_all(&[MAGIC, &nonce, &text].concat())?;
        out.sync_all()?;
        std::fs::rename(partial, file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{EnvProviderConfig, FileProviderConfig, ProvidersConfig};
    use buckle_core::plan::RevisionId;
    use std::collections::BTreeMap;

    fn write(root: &std::path::Path, rel: &str, content: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    #[tokio::test]
    async fn hosts_get_only_the_secrets_their_modules_reference() {
        let repo = tempfile::tempdir().unwrap();
        let secrets = tempfile::tempdir().unwrap();
        std::fs::write(secrets.path().join("nomad_token"), "nomad-value\n").unwrap();
        std::fs::write(secrets.path().join("backup_key"), "backup-value").unwrap();
        write(
            repo.path(),
            "buckle.yaml",
            &format!(
                "version: 3\nfleet:\n  groups:\n    nomad: 'target.labels.role == \"worker\"'\nsecrets:\n  nomad_token: {{ file: {0}/nomad_token }}\n  backup_key: {{ file: {0}/backup_key }}\n  unused: {{ env: NOPE }}\n",
                secrets.path().display()
            ),
        );
        write(
            repo.path(),
            "host/nomad/unit.yaml",
            "when: 'target.groups contains \"nomad\"'\nspec:\n  tasks:\n    - file.template: { src: nomad.hcl.j2, dest: /etc/nomad.hcl }\n",
        );
        write(
            repo.path(),
            "host/nomad/nomad.hcl.j2",
            "token = \"{{ secrets.nomad_token }}\"\n",
        );
        write(
            repo.path(),
            "host/backup/unit.yaml",
            "when: 'target.labels.backup == true'\nspec:\n  tasks:\n    - command.run: { run: [\"rustic\"], env: { KEY: \"{{ secrets.backup_key }}\" } }\n",
        );
        let rev = buckle_core::engine::loader::load_dir(repo.path(), RevisionId::new("r")).unwrap();
        let mut labels = BTreeMap::new();
        labels.insert("role".to_string(), "worker".to_string());
        let ctx = crate::fleet::host_context("pi-1", &labels, &serde_json::Value::Null, &rev.fleet);
        let plugin = PluginIdentity::default();
        let names = ServerSecrets::scoped_names_with(&rev, &ctx);
        assert_eq!(names.into_iter().collect::<Vec<_>>(), vec!["nomad_token"]);

        let server = ServerSecrets::new(
            &SecretsConfig {
                providers: ProvidersConfig {
                    file: Some(FileProviderConfig { root: None }),
                    env: Some(EnvProviderConfig::default()),
                    exec: None,
                },
                ..Default::default()
            },
            InstallKey::from_bytes([3; 32]),
        );
        let bundle = server.for_host(&rev, &ctx, &plugin).await;
        assert_eq!(bundle.secrets.len(), 1);
        assert_eq!(bundle.secrets[0].name, "nomad_token");
        assert_eq!(bundle.secrets[0].value, b"nomad-value");
        assert_eq!(bundle.secrets[0].fingerprint.len(), 8);

        let fetched = server
            .fetch(
                &rev,
                &ctx,
                &plugin,
                &["backup_key".into(), "nomad_token".into(), "unused".into()],
            )
            .await;
        let names: Vec<_> = fetched.secrets.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["nomad_token"],
            "only referenced, declared names are answered"
        );
    }

    /// An output goes, with its value where it is a secret, to the hosts whose
    /// modules read it, like a declared secret.
    #[rstest::rstest]
    #[case::reads_it("web", true)]
    #[case::does_not("db", false)]
    #[tokio::test]
    async fn a_host_is_given_the_outputs_its_modules_read(#[case] role: &str, #[case] given: bool) {
        use buckle_core::secrets::Secret;
        use buckle_core::stacks::StackOutput;
        let repo = tempfile::tempdir().unwrap();
        write(
            repo.path(),
            "buckle.yaml",
            "version: 3\nsecrets: { key: { file: key } }\nfleet:\n  targets:\n    home: { driver: terraform, served_by: 'true' }\n  state: { key: key }\n",
        );
        write(repo.path(), "terraform/dns/unit.yaml", "");
        write(
            repo.path(),
            "terraform/dns/main.tf",
            "output \"token\" {\n  value = \"x\"\n}\n",
        );
        write(
            repo.path(),
            "host/web/unit.yaml",
            "when: 'target.labels.role == \"web\"'
spec:
  tasks:
    - command.run: { run: [\"x\"], env: { T: \"{{ units['terraform/dns'].outputs.token }}\" } }
",
        );
        let rev = buckle_core::engine::loader::load_dir(repo.path(), RevisionId::new("r")).unwrap();
        let labels = [("role".to_owned(), role.to_owned())].into();
        let ctx = crate::fleet::host_context("h", &labels, &serde_json::Value::Null, &rev.fleet);
        let plugin = PluginIdentity::default();
        let server = file_server(repo.path());
        let token = OutputRef::new("dns", "token");
        assert!(
            server
                .for_host(&rev, &ctx, &plugin)
                .await
                .secrets
                .is_empty()
        );

        let mut published = SecretStore::new();
        let outputs = [("token".to_owned(), StackOutput::Sensitive)].into();
        published.outputs_mut().insert("dns", outputs);
        let name = token.secret_name();
        published.insert(Secret::new(
            name.clone(),
            "t".to_owned(),
            &InstallKey::from_bytes([1; 32]),
        ));
        server.outputs.save("dns", &published).unwrap();
        for bundle in [
            server.for_host(&rev, &ctx, &plugin).await,
            server
                .fetch(&rev, &ctx, &plugin, std::slice::from_ref(&name))
                .await,
        ] {
            assert_eq!(bundle.secrets.iter().any(|s| s.name == name), given);
        }
        let other = ["stacks.dns.outputs.other".to_owned()];
        assert!(
            server
                .fetch(&rev, &ctx, &plugin, &other)
                .await
                .secrets
                .is_empty()
        );
    }

    /// A secret's `hosts` caps who receives it, read from what the server
    /// verified: a host whose agent reports the label a module selects on is
    /// selected for the module and still not sent the secret.
    #[rstest::rstest]
    #[case::reserved_label_set_on_the_server(&[("zone", "home")], true)]
    #[case::another_zone(&[("zone", "public")], false)]
    #[case::nothing_set_on_the_server(&[], false)]
    #[tokio::test]
    async fn a_secret_goes_only_to_the_hosts_its_cap_selects(
        #[case] server_labels: &[(&str, &str)],
        #[case] sent: bool,
    ) {
        let repo = tempfile::tempdir().unwrap();
        let secrets = tempfile::tempdir().unwrap();
        std::fs::write(secrets.path().join("backup_key"), "backup-value").unwrap();
        write(
            repo.path(),
            "buckle.yaml",
            "version: 3
fleet:
  labels:
    reserved: [zone]
secrets:
  backup_key: { file: backup_key, allow: 'plugin.labels.zone == \"home\"' }
",
        );
        write(
            repo.path(),
            "host/backup/unit.yaml",
            "when: 'target.labels.role == \"backup\"'
spec:
  tasks:
    - command.run: { run: [\"x\"], env: { K: \"{{ secrets.backup_key }}\" } }
",
        );
        let rev = buckle_core::engine::loader::load_dir(repo.path(), RevisionId::new("r")).unwrap();
        // The agent claims the role, and the zone too.
        let record = crate::store::HostRecord::fixture(
            "pi-1",
            &[("role", "backup"), ("zone", "home")],
            server_labels,
            None,
        )
        .await;
        let ctx = crate::fleet::record_context(&record, &Default::default(), &rev.fleet);
        let trusted = crate::fleet::trust_context(&record, &rev.fleet);
        let server = file_server(secrets.path());
        let bundle = server.for_host(&rev, &ctx, &trusted).await;
        assert_eq!(bundle.secrets.len(), usize::from(sent));
        let fetched = server
            .fetch(&rev, &ctx, &trusted, &["backup_key".into()])
            .await;
        assert_eq!(fetched.secrets.len(), usize::from(sent));
    }

    #[test]
    fn references_are_found_by_word_and_subscript() {
        let refs = ServerSecrets::references(
            "a {{ secrets.one }} b secrets.two.present c {{ secrets[\"three\"] }} mysecrets.four",
        );
        assert_eq!(
            refs.into_iter().collect::<Vec<_>>(),
            vec!["one", "three", "two"]
        );
    }

    fn file_server(root: &std::path::Path) -> ServerSecrets {
        ServerSecrets::new(
            &SecretsConfig {
                providers: ProvidersConfig {
                    file: Some(FileProviderConfig {
                        root: Some(root.to_path_buf()),
                    }),
                    env: Some(EnvProviderConfig::default()),
                    exec: None,
                },
                reserved_env: ["SERVER_ONLY_TEST_VAR".to_string()].into(),
            },
            InstallKey::from_bytes([3; 32]),
        )
    }

    /// A revision that declares `secrets` and nothing else.
    fn declaring(secrets: &str) -> (tempfile::TempDir, Revision) {
        let repo = tempfile::tempdir().unwrap();
        write(
            repo.path(),
            "buckle.yaml",
            &format!("version: 3\nsecrets:\n{secrets}"),
        );
        let rev = buckle_core::engine::loader::load_dir(repo.path(), RevisionId::new("r")).unwrap();
        (repo, rev)
    }

    #[tokio::test]
    async fn a_value_replaced_before_a_restart_is_still_masked_after_it() {
        let root = tempfile::tempdir().unwrap();
        let kept = root.path().join("data/seen");
        let (_repo, rev) = declaring("  pin: { file: pin }\n");
        let names: BTreeSet<String> = ["pin".to_owned()].into();
        std::fs::write(root.path().join("pin"), "the-first-pin").unwrap();
        let before = file_server(root.path()).with_seen(kept.clone());
        before.store(&rev, &names, &BTreeSet::new()).await;
        drop(before);
        let on_disk = std::fs::read(&kept).expect("the values are kept");
        assert!(!String::from_utf8_lossy(&on_disk).contains("the-first-pin"));

        std::fs::write(root.path().join("pin"), "the-second-pin").unwrap();
        let after = file_server(root.path()).with_seen(kept.clone());
        let now = after.store(&rev, &names, &BTreeSet::new()).await;
        let redactor = after.redactor(&now, &[]);
        let shown = redactor.redact("-the-first-pin\n+the-second-pin\n");
        assert!(!shown.get().contains("-pin"), "{}", shown.get());
        assert!(!shown.get().contains("the-"), "{}", shown.get());

        // Another install key reads nothing of it.
        let foreign =
            ServerSecrets::new(&SecretsConfig::default(), InstallKey::from_bytes([9; 32]));
        assert!(!foreign.with_seen(kept).has_seen("pin"));
    }

    #[tokio::test]
    async fn a_secret_that_could_not_be_read_says_why() {
        let (_repo, rev) = declaring("  ink: { env: BUCKLE_TEST_NO_SUCH_INK }\n");
        let names: BTreeSet<String> = ["ink".to_owned()].into();
        let server = ServerSecrets::new(&SecretsConfig::default(), InstallKey::from_bytes([3; 32]));
        assert!(
            server
                .store(&rev, &names, &BTreeSet::new())
                .await
                .is_empty()
        );
        let why = server.why_unread("ink").expect("a reason");
        assert!(why.contains("provider"), "{why}");
    }

    #[test]
    fn only_what_the_server_vouched_for_passes_unredacted() {
        let server = ServerSecrets::new(&SecretsConfig::default(), InstallKey::from_bytes([3; 32]));
        server.vouch("It is not removed.");
        assert!(server.vouched("It is not removed."));
        assert!(!server.vouched("It is not removed. hunter2"));
    }

    #[tokio::test]
    async fn a_condition_on_a_secret_is_evaluated_on_the_server() {
        let repo = tempfile::tempdir().unwrap();
        let secrets = tempfile::tempdir().unwrap();
        std::fs::write(secrets.path().join("license"), "pro").unwrap();
        std::fs::write(secrets.path().join("pro_key"), "k").unwrap();
        std::fs::write(secrets.path().join("ent_key"), "e").unwrap();
        write(
            repo.path(),
            "buckle.yaml",
            "version: 3\nsecrets:\n  license: { file: license }\n  pro_key: { file: pro_key }\n  ent_key: { file: ent_key }\n  missing: { file: nope }\n",
        );
        write(
            repo.path(),
            "host/pro/unit.yaml",
            "when: 'secrets.license == \"pro\"'\nspec:\n  tasks:\n    - command.run: { run: [\"x\"], env: { K: \"{{ secrets.pro_key }}\" } }\n",
        );
        write(
            repo.path(),
            "host/ent/unit.yaml",
            "when: 'secrets.license == \"enterprise\"'\nspec:\n  tasks:\n    - command.run: { run: [\"x\"], env: { K: \"{{ secrets.ent_key }}\" } }\n",
        );
        write(
            repo.path(),
            "host/opt/unit.yaml",
            "when: 'secrets.missing.present'\nspec:\n  tasks:\n    - command.run: { run: [\"x\"], env: { K: \"{{ secrets.missing }}\" } }\n",
        );
        let rev = buckle_core::engine::loader::load_dir(repo.path(), RevisionId::new("r")).unwrap();
        let ctx = crate::fleet::host_context(
            "pi-1",
            &BTreeMap::new(),
            &serde_json::Value::Null,
            &rev.fleet,
        );
        let server = file_server(secrets.path());
        let names = server.scoped_names(&rev, &ctx).await;
        assert_eq!(
            names.into_iter().collect::<Vec<_>>(),
            vec!["license", "pro_key"],
            "only the module whose condition holds ships its secrets"
        );
    }

    #[tokio::test]
    async fn the_servers_own_environment_is_not_a_secret_source() {
        // SAFETY: the variables are unique to this test.
        unsafe {
            std::env::set_var("SERVER_ONLY_TEST_VAR", "server-credential");
            std::env::set_var("BUCKLE_SECRETS_TEST_VAR", "server-credential");
            std::env::set_var("FLEET_SECRETS_TEST_VAR", "fleet-value");
        }
        let repo = tempfile::tempdir().unwrap();
        write(
            repo.path(),
            "buckle.yaml",
            "version: 3\nsecrets:\n  own: { env: SERVER_ONLY_TEST_VAR }\n  prefixed: { env: BUCKLE_SECRETS_TEST_VAR }\n  fleet: { env: FLEET_SECRETS_TEST_VAR }\n",
        );
        let rev = buckle_core::engine::loader::load_dir(repo.path(), RevisionId::new("r")).unwrap();
        let server = file_server(repo.path());
        let names: BTreeSet<String> = ["own", "prefixed", "fleet"]
            .into_iter()
            .map(String::from)
            .collect();
        let bundle = server.bundle(&rev, &names, &BTreeSet::new()).await;
        let got: Vec<_> = bundle.secrets.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(got, vec!["fleet"]);
    }
}
