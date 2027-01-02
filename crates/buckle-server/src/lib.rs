//! The Buckle server: watches a Git repository, turns commits into revisions,
//! orchestrates phased rollouts across the fleet, speaks gRPC to agents and
//! serves the HTTP API and the embedded UI to operators.
//!
//! The pieces, each usable on its own (and tested that way):
//!
//! * [`store`] — SQLite persistence behind one connection.
//! * [`source`] — the Git / directory watchers that build revisions.
//! * [`rollout`] — the persisted rollout controller, driving hosts through a
//!   [`rollout::HostLink`] with time from a [`clock::Clock`].
//! * [`stacks`] — the state of Terraform stacks, and who may write it.
//! * [`grpc`] — the plugin service, which agents connect to (token and Tailscale auth).
//! * [`web`] — the operator API, SSE, OIDC sign-in and the embedded UI.

pub mod actions;
pub mod clock;
pub mod config;
pub mod events;
pub mod executor_job;
pub mod fleet;
pub mod grpc;
pub mod identity;
pub mod join;
pub mod machines;
pub mod metrics;
pub mod node_ops;
pub mod notifications;
pub mod plugin_kit;
pub mod rollout;
pub mod schedules;
pub mod secrets;
pub mod source;
pub mod stacks;
pub mod store;
pub mod targets;
pub mod upgrades;
pub mod views;
pub mod web;
pub mod workload;

pub use config::ServerConfig;

use buckle_core::error::HumanizableResult;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// The server's version, as agents and the UI see it.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Loads (creating on first start) the 32-byte install key at
/// `data_dir/install.key`, used for secret fingerprints and approval tokens.
pub fn install_key(data_dir: &std::path::Path) -> buckle_core::Result<[u8; 32]> {
    let path = data_dir.join("install.key");
    buckle_core::secrets::InstallKey::load_or_create(&path)?;
    let bytes = std::fs::read(&path).to_human_error()?;
    bytes.try_into().map_err(|_| {
        buckle_core::error::system(
            format!("The install key at {} is corrupt.", path.display()),
            &["Delete the file to generate a new key; secret fingerprints will change."],
        )
    })
}

/// The SHA-256 fingerprint of the gRPC certificate (generating it in `auto`
/// mode), or `None` when TLS is off. For `buckle server --print-fingerprint`.
pub fn fingerprint(config: &ServerConfig) -> buckle_core::Result<Option<String>> {
    Ok(grpc::tls::load(&config.listen.tls, &config.data_dir)?.map(|i| i.fingerprint))
}

/// Runs the server until shutdown is requested. Returns the process exit code.
pub async fn run(config: ServerConfig, shutdown: CancellationToken) -> buckle_core::Result<i32> {
    run_with(config, shutdown, Hooks::default()).await
}

/// Seams for a process that embeds the server (the integration tests).
#[derive(Debug, Clone, Default)]
pub struct Hooks {
    /// Held for reading by every scan of the path source: a writer that
    /// holds it for writing changes the directory without a scan seeing the
    /// change half done.
    pub source_lock: Option<std::sync::Arc<tokio::sync::RwLock<()>>>,
    /// Told the addresses the listeners bound, so `listen` may name port 0
    /// and nobody has to pick a free port and race others for it.
    pub listening: Option<Arc<tokio::sync::watch::Sender<Option<Listening>>>>,
}

/// The addresses the server's listeners are bound to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Listening {
    pub grpc: std::net::SocketAddr,
    pub http: std::net::SocketAddr,
}

/// [`run`] with `hooks`.
pub async fn run_with(
    config: ServerConfig,
    shutdown: CancellationToken,
    hooks: Hooks,
) -> buckle_core::Result<i32> {
    // Several TLS stacks are linked (tonic, reqwest); pin the process-wide
    // rustls provider so neither has to guess. Already installed is fine.
    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
    std::fs::create_dir_all(&config.data_dir).map_err(|e| {
        buckle_core::error::wrap_user(
            e,
            format!(
                "Could not create the data directory {}.",
                config.data_dir.display()
            ),
            &["Check `data_dir` in server.yaml and the server's permissions."],
        )
    })?;
    let store = store::Store::open(&config.data_dir.join("buckle.db")).await?;
    store.call(|db| db.hosts().mark_all_offline()).await?;
    if let Some(restored) = store.restored().cloned() {
        // Said where an operator looks: what the newer server recorded since
        // its upgrade is not in the snapshot.
        let message = format!(
            "the store was at schema {} (a newer Buckle's); this server ({VERSION}) knows {} and put back the snapshot from before that upgrade. The newer store is kept at {}",
            restored.from,
            restored.to,
            restored.set_aside.display()
        );
        store
            .call(move |db| {
                db.audit().add(&store::NewAudit {
                    at: chrono::Utc::now(),
                    actor: "server".into(),
                    action: "server.store.restored".into(),
                    outcome: "ok".into(),
                    subject: None,
                    message,
                    detail: Some(serde_json::json!({"from": restored.from, "to": restored.to})),
                    trace_id: None,
                })
            })
            .await?;
    }
    let own = rollout::OwnPlacement::detect(
        std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))),
    );
    if let Some(own) = &own {
        tracing::info!(target = %own.target, workload = %own.workload, "this server runs as a workload placement: rollouts apply it last and alone");
    }
    let key = install_key(&config.data_dir)?;
    let secrets = secrets::ServerSecrets::new(
        &config.secrets,
        buckle_core::secrets::InstallKey::from_bytes(key),
    )
    .with_outputs(config.data_dir.join("stacks/outputs"))
    .with_seen(config.data_dir.join("secrets/seen"));
    let revisions = Arc::new(source::cache::RevisionCache::new(&config.data_dir));
    revisions.sweep();
    let events = events::EventBus::default();
    let sessions = Arc::new(rollout::Sessions::new());
    let clock: Arc<dyn clock::Clock> = Arc::new(clock::TokioClock::new());
    let cancel = shutdown.child_token();
    let stacks = stacks::States::from_config(&config.stacks, store.clone(), &config.data_dir)?;
    let (web_stacks, web_outputs) = (stacks.clone(), secrets.outputs.clone());

    let (controller, controller_task) = rollout::spawn(
        rollout::ControllerDeps {
            store: store.clone(),
            link: sessions.clone(),
            clock: clock.clone(),
            events: events.clone(),
            revisions: revisions.clone(),
            secrets: secrets.clone(),
            states: stacks.clone(),
            approval_key: key,
            options: rollout::ControllerOptions {
                disconnect_timeout: config.agents.disconnect_timeout,
                apply_timeout: config.agents.apply_timeout,
                local_runs: config.agents.local_runs.to_proto(),
                own,
                version: VERSION.to_owned(),
            },
        },
        cancel.clone(),
    )
    .await?;

    let notify = controller.clone();
    let builder = source::RevisionBuilder::new(store.clone(), revisions.clone(), events.clone())
        .on_added(Arc::new(move |rec| notify.revision_added(&rec.id)));
    let mut tasks = Vec::new();
    // Revisions an older server rejected may pass this one's validation;
    // checked before the source is first polled, so a newer commit is
    // never announced ahead of an older tip.
    let revalidate = {
        let builder = builder.clone();
        async move {
            if let Err(e) = builder.revalidate_stale().await {
                tracing::warn!(error = %e, "rejected revisions could not be validated again");
            }
            if let Err(e) = builder.count_workloads().await {
                tracing::warn!(error = %e, "older revisions' workloads could not be counted");
            }
        }
    };
    let mut trigger = None;
    let mut webhook_secret = None;
    if let Some(git) = &config.source.git {
        let watcher = source::git::GitWatcher::new(
            git.clone(),
            &config.data_dir,
            builder.clone(),
            store.clone(),
        );
        trigger = Some(watcher.trigger());
        webhook_secret = git.webhook_secret.clone();
        tracing::info!(url = %config::redact_url(&git.url), branch = %git.branch, "watching the Git source");
        let cancel = cancel.clone();
        tasks.push(tokio::spawn(async move {
            revalidate.await;
            watcher.run(cancel).await
        }));
    } else if let Some(path) = &config.source.path {
        tracing::info!(path = %path.display(), "watching the source directory");
        let watcher = source::path::PathWatcher::new(path.clone(), builder.clone())
            .with_lock(hooks.source_lock.clone());
        let cancel = cancel.clone();
        tasks.push(tokio::spawn(async move {
            revalidate.await;
            watcher.run(cancel).await
        }));
    } else {
        return Err(buckle_core::error::user(
            "server.yaml configures no source.",
            &["Set source.git (a repository and branch) or source.path (a local directory)."],
        ));
    }

    let scheduler = Arc::new(schedules::Scheduler::new(
        store.clone(),
        revisions.clone(),
        controller.clone(),
        clock.clone(),
    ));
    tasks.push(tokio::spawn(scheduler.clone().run(cancel.clone())));

    tasks.push(tokio::spawn(store::retention::run(
        store.clone(),
        revisions.clone(),
        cancel.clone(),
    )));

    tasks.push(tokio::spawn(metrics::run(
        store.clone(),
        sessions.clone(),
        cancel.clone(),
    )));

    let identity = grpc::tls::load(&config.listen.tls, &config.data_dir)?;
    match &identity {
        Some(id) => {
            tracing::info!(fingerprint = %format_args!("sha256:{}", id.fingerprint), "gRPC TLS certificate fingerprint (agents pin this with --ca-fingerprint)")
        }
        None => tracing::warn!("the gRPC listener is plaintext (listen.tls.mode: none)"),
    }
    if config.agents.auth.contains(&config::AgentAuth::Tailscale)
        && config.agents.registration == config::Registration::Auto
        && !config.agents.tailscale.is_configured()
    {
        tracing::warn!(
            "agents.tailscale lists no allowed_tags or allowed_users: new tailnet nodes register as pending and wait for an admin"
        );
    }
    let whois: Option<Arc<dyn grpc::Whois>> = config
        .agents
        .auth
        .contains(&config::AgentAuth::Tailscale)
        .then(|| {
            Arc::new(grpc::LocalApiWhois::new(
                config.agents.tailscale_socket.clone(),
            )) as Arc<dyn grpc::Whois>
        });
    let issuer = Arc::new(identity::Issuer::load(
        &config.data_dir.join("identity"),
        &config.identity,
        config.identity_issuer(),
    )?);
    tracing::info!(issuer = %issuer.issuer(), kid = %issuer.kid(), "issuing cluster identities");
    let guard = Arc::new(grpc::SessionGuard::default());
    let joins = Arc::new(join::Joins::new(join::JoinSettings::from_config(
        &config,
        identity.as_ref().map(|i| i.fingerprint.as_str()),
        VERSION,
    )));
    let upgrades = Arc::new(upgrades::AgentUpgrades::new(
        sessions.clone(),
        config
            .agents
            .desired_version
            .clone()
            .unwrap_or_else(|| VERSION.to_owned()),
    ));
    let stack_identity = match &config.stacks.identity {
        Some(identity) => {
            let issuer = Arc::new(stacks::StackIssuer::load(
                &config.data_dir.join("identity"),
                identity.issuer.clone(),
            )?);
            let bucket = stacks::S3::new(&identity.publish, config::StacksConfig::PUBLISH)?;
            tasks.push(tokio::spawn(issuer.clone().run(bucket, cancel.clone())));
            Some(issuer)
        }
        None => None,
    };
    if let Some(stacks) = &stacks {
        tracing::info!(store = %stacks.describe(), "keeping the state of stacks");
        tasks.push(tokio::spawn(stacks.clone().run(cancel.clone())));
    }
    let schemas_changed = Arc::new(tokio::sync::Notify::new());
    {
        let (builder, changed, cancel) = (builder.clone(), schemas_changed.clone(), cancel.clone());
        tasks.push(tokio::spawn(async move {
            while cancel
                .run_until_cancelled(changed.notified())
                .await
                .is_some()
            {
                if let Err(e) = builder.revalidate_tip().await {
                    tracing::warn!(error = %e, "the newest commit could not be validated again");
                }
            }
        }));
    }
    let notify_clock = clock.clone();
    let fleet = grpc::FleetService {
        schemas_changed,
        store: store.clone(),
        sessions: sessions.clone(),
        controller: controller.clone(),
        revisions: revisions.clone(),
        secrets,
        agents: config.agents.clone(),
        whois,
        events: events.clone(),
        clock,
        server_version: VERSION.to_owned(),
        guard: guard.clone(),
        upgrades: upgrades.clone(),
        joins: joins.clone(),
        identity: issuer.clone(),
        workload: Default::default(),
        node_ops: Default::default(),
        stacks,
        stack_identity,
    };
    let grpc_listener = tokio::net::TcpListener::bind(&config.listen.grpc)
        .await
        .map_err(|e| {
            buckle_core::error::wrap_user(
                e,
                format!("Could not listen for agents on {}.", config.listen.grpc),
                &["Check listen.grpc in server.yaml; another process may hold the port."],
            )
        })?;
    let grpc_addr = grpc_listener.local_addr().to_human_error()?;
    tracing::info!(address = %grpc_addr, "listening for agents");
    let agents_serving = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let grpc_task = tokio::spawn({
        let (serving, cancel) = (agents_serving.clone(), cancel.clone());
        async move {
            let served = grpc::serve(fleet, grpc_listener, identity, cancel).await;
            serving.store(false, std::sync::atomic::Ordering::Relaxed);
            served
        }
    });

    let outbox = Arc::new(tokio::sync::Notify::new());
    let notifier = Arc::new(notifications::Notifier::new(notifications::NotifierDeps {
        store: store.clone(),
        revisions: revisions.clone(),
        events: events.clone(),
        clock: notify_clock.clone(),
        hooks: config.notifications.webhooks.clone(),
        base_url: config.web.base_url.clone(),
        expected_version: upgrades.desired().to_owned(),
        outbox: outbox.clone(),
    }));
    tasks.push(tokio::spawn(notifier.clone().run(cancel.clone())));
    let deliveries = Arc::new(notifications::webhooks::Deliveries::new(
        store.clone(),
        config.notifications.webhooks.clone(),
        notify_clock,
        outbox,
    ));
    tasks.push(tokio::spawn(deliveries.run(cancel.clone())));

    let http_listener = std::net::TcpListener::bind(&config.listen.http).map_err(|e| {
        buckle_core::error::wrap_user(
            e,
            format!("Could not listen for HTTP on {}.", config.listen.http),
            &["Check listen.http in server.yaml; another process may hold the port."],
        )
    })?;
    let http_addr = http_listener.local_addr().to_human_error()?;
    tracing::info!(address = %http_addr, "serving the API and UI");
    let mut state = web::AppState::new(
        store,
        revisions,
        controller,
        events,
        config.web.clone(),
        webhook_secret,
        trigger,
        VERSION.to_owned(),
    );
    state.agent_sessions = guard.sessions.clone();
    state.idle = guard.idle.clone();
    state.upgrades = upgrades;
    state.joins = joins;
    state.trace_url_template = config.telemetry.trace_url_template.clone();
    state.identity = Some(issuer);
    state.builder = Some(builder);
    state.stacks = web_stacks;
    state.outputs = Some(web_outputs);
    state.schedules = Some(scheduler);
    state.attention = Some(notifier);
    state.agents_serving = Some(agents_serving);
    let http_task = tokio::spawn(web::serve(state, http_listener, cancel.clone()));
    if let Some(listening) = &hooks.listening {
        listening.send_replace(Some(Listening {
            grpc: grpc_addr,
            http: http_addr,
        }));
    }

    let mut failed = false;
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => tracing::info!("shutting down"),
        r = grpc_task => {
            failed = !shutdown.is_cancelled();
            tracing::error!(result = ?r.map(|r| r.map_err(|e| e.to_string())), "the gRPC server stopped");
        }
        r = http_task => {
            failed = !shutdown.is_cancelled();
            tracing::error!(result = ?r.map(|r| r.map_err(|e| e.to_string())), "the HTTP server stopped");
        }
    }
    cancel.cancel();
    for t in tasks {
        let _ = t.await;
    }
    let _ = controller_task.await;
    Ok(if failed { 1 } else { 0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_server_starts_serves_and_shuts_down() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("cfg");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("buckle.yaml"), "version: 3\n").unwrap();
        // Port 0: the server reports what it bound, so no other test can
        // take a port between it being picked and the server binding it.
        let yaml = format!(
            "listen: {{ grpc: \"127.0.0.1:0\", http: \"127.0.0.1:0\", tls: {{ mode: auto }} }}\ndata_dir: {}\nsource: {{ path: {} }}\nagents: {{ auth: [token], bootstrap_token: boot }}\n",
            dir.path().join("data").display(),
            source.display()
        );
        let config = ServerConfig::parse(&yaml).unwrap();
        let fp = fingerprint(&config)
            .unwrap()
            .expect("auto TLS has a fingerprint");
        let shutdown = CancellationToken::new();
        let (listening, mut bound) = tokio::sync::watch::channel(None);
        let hooks = Hooks {
            listening: Some(Arc::new(listening)),
            ..Default::default()
        };
        let server = tokio::spawn(run_with(config.clone(), shutdown.clone(), hooks));
        let http = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            bound.wait_for(Option::is_some),
        )
        .await
        .expect("the server binds its listeners")
        .expect("the server is running")
        .expect("addresses are sent")
        .http;
        let url = format!("http://{http}/robots.txt");
        let mut ok = false;
        for _ in 0..100 {
            if let Ok(r) = reqwest::get(&url).await
                && r.status().is_success()
            {
                ok = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(ok, "the HTTP listener answers");
        let ready: serde_json::Value = reqwest::get(format!("http://{http}/readyz"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(ready["ready"], true, "{ready}");
        // The directory source produced a valid revision, which promoted with no hosts.
        let mut promoted = false;
        for _ in 0..100 {
            let r = reqwest::get(format!("http://{http}/api/v1/fleet"))
                .await
                .unwrap();
            let fleet: buckle_api::Fleet = r.json().await.unwrap();
            if fleet.stable_revision.is_some() {
                promoted = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(promoted, "the first revision rolled out and became stable");
        assert_eq!(
            fingerprint(&config).unwrap().unwrap(),
            fp,
            "the certificate is reused"
        );
        shutdown.cancel();
        let code = tokio::time::timeout(std::time::Duration::from_secs(20), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(code, 0);
    }
}
