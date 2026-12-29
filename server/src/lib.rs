//! The self-hosted MeshRMM server: the website, the API, Agent and viewer
//! connections, and downloads, for one company.
pub mod access;
pub mod admin;
pub mod agent_rollout;
pub mod agents;
pub mod alerts;
pub mod api;
pub mod api_tokens;
pub mod applications;
pub mod audit;
pub mod audit_export;
pub mod auth;
pub mod automation;
pub mod backups;
pub mod config;
pub mod credentials;
pub mod custom_fields;
pub mod db;
pub mod downloads;
pub mod files;
pub mod health;
pub mod http;
pub mod local_admin;
pub mod logging;
pub mod mail;
pub mod maintenance;
pub mod maintenance_windows;
pub mod monitors;
pub mod notes;
pub mod notifications;
pub mod quick_support;
pub mod rbac;
pub mod realtime;
pub mod reports;
pub mod scim;
pub mod script_parameters;
pub mod secrets;
pub mod security;
pub mod serve;
pub mod server_settings;
pub mod settings;
pub mod storage;
pub mod support;
pub mod system_info;
pub mod tags;
pub mod targets;
pub mod terminals;
pub mod time;
pub mod toolbox;
pub mod tools;
pub mod turn;
pub mod updates;
pub mod users;
pub mod wake;
pub mod website;

use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::Context;
use axum_server::Handle;

use crate::{
    auth::{AuthState, accounts::Accounts},
    config::Config,
    db::Database,
    downloads::Downloads,
    http::AppState,
    realtime::{AgentHub, Metrics, Presence, Sessions, presence::UPDATE_GRACE, sessions::Timeouts},
    secrets::InstanceKey,
    storage::Storage,
    turn::Turn,
    website::Website,
};

/// How long in-flight requests get to finish after a shutdown signal, and
/// before a restart that someone at the website waits for.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
const RESTART_GRACE: Duration = Duration::from_secs(3);
/// The setup link's token, in the data directory until setup is complete.
const SETUP_TOKEN_FILE: &str = "setup-token";

/// Why the server stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    /// It was told to.
    Shutdown,
    /// To start again with new settings.
    Restart,
}

/// The provider for every TLS connection, `ring`. rustls deprecated it for
/// having no post-quantum key exchange, which MeshRMM's TLS doesn't use yet.
#[allow(deprecated)]
pub fn crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// Makes libraries use [`crypto_provider`] too. Call once at startup.
pub fn install_crypto_provider() {
    // Fails only if a provider is already installed, which is the same one.
    let _ = crypto_provider().install_default();
}

/// Opens the data directory and database, then builds the application state.
pub async fn prepare(config: Config) -> anyhow::Result<AppState> {
    secrets::ensure_data_dir(&config.data_dir)?;
    backups::restore::ensure_complete(&config.data_dir)?;
    let instance_key = InstanceKey::load_or_create(&config.data_dir)?;
    let storage = Storage::open(&config.data_dir)?;
    let database = Database::connect_with(&config.database_url(), config.database_limits()).await?;
    database.migrate().await?;
    let downloads = Downloads::load(&config).await?;
    if let Some(version) = downloads.version()
        && agent_rollout::begin_release(&mut &database, version).await?
    {
        tracing::info!(version, "the Agent rollout starts again for this release");
    }
    tracing::info!(
        backend = ?database.backend(),
        schema_version = database.backend().expected_schema_version(),
        "database ready"
    );
    let audit_exports = audit_export::Exports::new(&config.audit_export)?;
    let agents = AgentHub::default();
    let idle = Duration::from_secs(config.remote.idle_timeout_seconds);
    let maintenance_windows = maintenance_windows::MaintenanceWindows::default();
    maintenance_windows
        .load(&mut &database, time::now_ms())
        .await?;
    let presence = Presence::with_maintenance(
        database.clone(),
        agents.clone(),
        UPDATE_GRACE,
        maintenance_windows.clone(),
    );
    Ok(AppState {
        config: Arc::new(config),
        server: Arc::new(server_settings::Running::new()),
        accounts: Arc::new(Accounts::new(presence.access_changes())),
        presence,
        metrics: Metrics::new(database.clone()),
        alerts: alerts::Engine::default(),
        monitors: monitors::Engine::default(),
        automation: automation::Engine::default(),
        support: support::Engine::default(),
        notifications: notifications::queue::Queues::default(),
        updates: updates::Engine::default(),
        wake: wake::Engine::default(),
        reports: reports::Engine::default(),
        backups: backups::Engine::default(),
        quick_support: Arc::default(),
        maintenance_windows,
        audit_exports,
        sessions: Sessions::new(Timeouts::new(idle)),
        terminals: terminals::Terminals::default(),
        files: files::Files::default(),
        tools: tools::Tools::default(),
        turn: Turn::new(&instance_key),
        database,
        settings: Arc::default(),
        instance_key,
        auth: Arc::new(AuthState::default()),
        sso_discovery: Arc::default(),
        storage,
        agents,
        agent_timeouts: crate::agents::Timeouts::default(),
        website: Website::embedded(),
        downloads,
    })
}

/// While no account exists, issues a setup token and logs the link that
/// creates the first administrator, the same after each restart. Returns the
/// link.
pub async fn announce_setup(state: &AppState) -> anyhow::Result<Option<String>> {
    if users::count(&mut &state.database).await? > 0 {
        return Ok(None);
    }
    let file = setup_token_file(&state.config.data_dir);
    let token = match std::fs::read_to_string(&file) {
        Ok(token) if token.len() == 64 => {
            state.auth.setup.reissue(&token);
            token
        }
        _ => {
            let token = state.auth.setup.issue();
            let _ = std::fs::remove_file(&file);
            storage::create_private(&file)
                .and_then(|mut file| file.write_all(token.as_bytes()))
                .with_context(|| format!("could not write {}", file.display()))?;
            token
        }
    };
    let mut origin = state.config.link_origin();
    let advice = if state.config.public_url_set {
        "open this link"
    } else {
        if let Some(address) = state.server.listening()
            && address.port() != 443
        {
            origin.push_str(&format!(":{}", address.port()));
        }
        "open this link, with the server's IP address or name in it and past the browser's warning about the certificate,"
    };
    let link = format!("{origin}/setup#token={token}");
    tracing::warn!("no accounts exist yet; {advice} to create the first administrator: {link}");
    Ok(Some(link))
}

/// Where the setup link's token is while nobody has used it.
pub fn setup_token_file(data_dir: &Path) -> PathBuf {
    data_dir.join(SETUP_TOKEN_FILE)
}

/// Runs the server until SIGINT or SIGTERM, or until someone changes its
/// settings, then drains connections. Whoever calls it holds the lock of the
/// data directory ([`backups::lock_data_dir`]).
pub async fn run(config: Config) -> anyhow::Result<Stopped> {
    tracing::info!(
        version = meshrmm_self_update::CURRENT_VERSION,
        "starting the MeshRMM server"
    );
    serve::raise_open_file_limit();
    // First, as this is what new settings are most likely to break.
    let listener = serve::bind(&config).await?;
    let state = prepare(config).await?;
    state.server.now_listening(listener.local_addr()?);
    state.downloads.warn_about_problems();
    state.downloads.start_signing();
    if state.website.is_empty() {
        tracing::warn!(
            "this server was built without its website; run `npm run build` in dashboard/ and rebuild the server"
        );
    }
    announce_setup(&state).await?;
    let restored = state.sessions.restore(&state).await?;
    if restored > 0 {
        tracing::info!(
            restored,
            "resumed remote sessions that were live at shutdown"
        );
    }
    // Everything that could stop the server from starting is behind it.
    server_settings::Store::new(&state.config.data_dir).accept()?;
    let turning = state.turn.spawn(state.config.clone());
    let maintenance = maintenance::spawn(state.database.clone(), state.storage.clone());
    let alerting = alerts::spawn(state.clone());
    let monitoring = monitors::spawn(state.clone());
    let automating = automation::spawn(state.clone());
    let supporting = support::spawn(state.clone());
    let updating = updates::spawn(state.clone());
    let applying = applications::spawn(state.clone());
    let rotating = local_admin::spawn(state.clone());
    let reporting = reports::spawn(state.clone());
    let windows = maintenance_windows::spawn(state.clone());
    let exporting_audit = audit_export::spawn(state.clone());
    let backing_up = backups::spawn(state.clone());
    let quick_supporting = quick_support::spawn(state.clone());
    let waking = wake::spawn(state.clone());
    let storing_metrics = state.metrics.spawn_writer();
    let handle = Handle::<serve::Endpoint>::new();
    tokio::spawn({
        let (handle, server) = (handle.clone(), state.server.clone());
        async move {
            tokio::select! {
                () = shutdown_signal() => {
                    tracing::info!("shutting down");
                    handle.graceful_shutdown(Some(SHUTDOWN_GRACE));
                }
                () = server.restart_requested() => {
                    tracing::info!("restarting to use the new settings");
                    handle.graceful_shutdown(Some(RESTART_GRACE));
                    // Whoever stops the server while it restarts means it.
                    shutdown_signal().await;
                    server.cancel_restart();
                }
            }
        }
    });
    let served = serve::serve(
        &state,
        listener,
        http::router(state.clone()),
        handle,
        serve::Timeouts::default(),
    )
    .await;
    maintenance.abort();
    alerting.abort();
    monitoring.abort();
    automating.abort();
    quick_supporting.abort();
    waking.abort();
    updating.abort();
    applying.abort();
    rotating.abort();
    reporting.abort();
    windows.abort();
    exporting_audit.abort();
    backing_up.abort();
    supporting.abort();
    // Before the database closes, so the finished minutes waiting are kept.
    storing_metrics.stop().await;
    turning.abort();
    state.turn.stop().await;
    state.database.close().await;
    served?;
    Ok(if state.server.restarting() {
        Stopped::Restart
    } else {
        Stopped::Shutdown
    })
}

async fn shutdown_signal() {
    let interrupt = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!(%error, "could not listen for Ctrl-C");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => {
                tracing::error!(%error, "could not listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = interrupt => {}
        () = terminate => {}
    }
}

/// Confirms the configuration, certificate files and database are usable
/// without serving or creating anything.
pub async fn check(config: Config) -> anyhow::Result<()> {
    if let config::TlsConfig::Files {
        cert_path,
        key_path,
    } = &config.tls
    {
        serve::CertificateFiles::new(cert_path.clone(), key_path.clone())
            .load()
            .await?;
    }
    let downloads = Downloads::load(&config).await?;
    match downloads.version() {
        Some(version) => println!(
            "{} downloads of release {version}, {} of them signed",
            downloads.file_count(),
            downloads.file_count() - downloads.unsigned().len()
        ),
        None => println!(
            "no Agent or viewer downloads: {} has no {}",
            config.downloads.dir.display(),
            downloads::ARTIFACTS_FILE
        ),
    }
    if let Some(signing) = &config.downloads.macos_signing {
        let checked = signing.clone();
        let (rcodesign, team) = tokio::task::spawn_blocking(move || {
            downloads::developer_id::check_certificate(&checked)
        })
        .await??;
        println!("{rcodesign} will sign the macOS builds with Developer ID team {team}");
        if signing.notary_api_key.is_none() {
            println!(
                "the macOS builds won't be notarized; without downloads.macos_signing.notary_api_key, macOS blocks the viewer when it's first opened"
            );
        }
        if let Some(status) = downloads.macos_signing() {
            println!("macOS builds: {status}");
        }
    }
    if let Some(signing) = &config.downloads.windows_signing {
        let description = downloads::authenticode::check(signing).await?;
        println!("the Windows builds will be signed with {description}");
        if let Some(status) = downloads.windows_signing() {
            match status {
                downloads::SigningStatus::Signing => {
                    println!("Windows builds: not signed yet; the server signs them when it starts")
                }
                downloads::SigningStatus::Signed => {
                    println!("Windows builds: signed with your code signing certificate")
                }
                downloads::SigningStatus::Failed(error) => {
                    println!("Windows builds: signing failed: {error}")
                }
            }
        }
    }
    let refused = downloads.refused_for_signing();
    if !refused.is_empty() {
        println!(
            "these builds aren't signed with the release key, so the server won't sign them with your certificate: {}",
            refused.join(", ")
        );
    }
    if config.turn.enabled && config.turn.public_ip.is_none() {
        let host = config.turn_host();
        let ip = turn::resolve(&host).await?;
        println!("TURN relays will use {ip}, the address of {host}");
    }
    if config.turn.enabled {
        let turn = &config.turn;
        println!(
            "TURN relays will use UDP ports {}-{}, enough for {} remote sessions at once",
            turn.relay_port_min,
            turn.relay_port_max,
            turn.relay_sessions()
        );
    }
    for (name, output) in &config.audit_export {
        let destination = audit_export::Destination::new(output)?;
        destination
            .check()
            .await
            .with_context(|| format!("audit_export.{name}"))?;
        println!("audit events will be exported to {destination} ({name})");
    }
    backups::restore::check_config(&config).await?;
    let url = config.database_url();
    if let Some(path) = db::sqlite_path(&url)?
        && !path.exists()
    {
        println!(
            "configuration OK; the database {} will be created on start",
            path.display()
        );
        return Ok(());
    }
    let database = Database::connect(&url, 1).await?;
    let applied = database
        .schema_version()
        .await
        .context("could not read the schema version")?;
    let expected = database.backend().expected_schema_version();
    database.close().await;
    match applied {
        Some(version) if version == expected => {
            println!("configuration OK; database schema is current ({version})")
        }
        Some(version) if version > expected => anyhow::bail!(
            "the database schema ({version}) is newer than this server ({expected}); upgrade the server"
        ),
        Some(version) => {
            println!("configuration OK; database schema {version} will be migrated to {expected}")
        }
        None => println!("configuration OK; the empty database will be set up on start"),
    }
    Ok(())
}
