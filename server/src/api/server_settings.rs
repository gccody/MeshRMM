//! The website's Server page: the settings of [`crate::server_settings`],
//! how the server is doing with them, and the database chosen at first-run
//! setup.
//!
//! What the page saves is tried before it's kept: a certificate that doesn't
//! load, a port that's taken or a passphrase that's too short is refused, and
//! what may be wrong but can't be told from here is a warning to confirm.
//! The server then restarts to use it.
use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use axum::{
    Json,
    extract::{ConnectInfo, FromRequestParts, State},
    http::{HeaderMap, StatusCode, Uri, request::Parts},
};
use ipnet::{IpNet, Ipv4Net};
use sea_query::{Expr, Func, Query};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::{TcpListener, UdpSocket};

use super::TokenAttempt;
use crate::{
    audit::{self, Target},
    audit_export,
    auth::Authorized,
    backups,
    config::{Config, TlsConfig},
    db::{self, Database, tables::Agents},
    downloads::{SigningStatus, authenticode, developer_id},
    http::{ApiError, AppState, JsonBody, csrf},
    rbac::Permission,
    serve::{CertificateFiles, Transport},
    server_settings::{CertificateStatus, Refused, SETTINGS_PATHS, Store},
    turn, users,
};

/// How long a check that asks another machine may take.
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the answer gets before the server restarts.
const RESTART_DELAY: Duration = Duration::from_millis(200);

/// Which connection the request came on, to tell what is in front of the
/// server.
#[derive(Debug, Serialize)]
pub struct Connection {
    /// The address the browser has the website open at, if it can be told.
    host: Option<String>,
    /// The connection reached the server with TLS, not through a proxy that
    /// ended it.
    tls: bool,
    /// The proxy to trust, if the request came through one.
    proxy: Option<IpNet>,
}

impl FromRequestParts<AppState> for Connection {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &AppState) -> Result<Self, Self::Rejection> {
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(peer)| peer.ip().to_canonical());
        Ok(Self::new(
            parts.extensions.get::<Transport>() != Some(&Transport::Plain),
            peer,
            &parts.headers,
            &parts.uri,
        ))
    }
}

impl Connection {
    fn new(tls: bool, peer: Option<IpAddr>, headers: &HeaderMap, uri: &Uri) -> Self {
        Self {
            host: csrf::authority(headers, uri).map(str::to_owned),
            tls,
            proxy: peer.filter(|_| !tls).map(proxy_network),
        }
    }
}

/// The proxy at `peer`, or all of Docker's network it's on: containers get
/// another address there each time they are made.
fn proxy_network(peer: IpAddr) -> IpNet {
    let docker = Ipv4Net::new_assert([172, 16, 0, 0].into(), 12);
    match peer {
        IpAddr::V4(address) if docker.contains(&address) => {
            Ipv4Net::new_assert(address, 16).trunc().into()
        }
        _ => peer.into(),
    }
}

#[derive(Debug, Serialize)]
pub struct View {
    revision: String,
    /// The settings that aren't at their default, by their paths.
    settings: BTreeMap<String, Value>,
    /// What sets those the website can't change.
    locked: BTreeMap<String, String>,
    defaults: BTreeMap<&'static str, Value>,
    status: Status,
}

#[derive(Debug, Serialize)]
struct Status {
    version: &'static str,
    /// Changes when the server has restarted.
    started_at: i64,
    listening: Option<SocketAddr>,
    connection: Connection,
    /// `None` until someone sets it.
    public_url: Option<String>,
    certificate: CertificateStatus,
    turn: turn::Status,
    /// The release whose Agent and viewer the server offers.
    release: Option<String>,
    macos_signing: Option<Signing>,
    windows_signing: Option<Signing>,
    database: DatabaseStatus,
    /// The last settings the server couldn't start with.
    refused: Option<Refused>,
}

#[derive(Debug, Serialize)]
struct DatabaseStatus {
    backend: db::Backend,
    data_dir: String,
}

#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Signing {
    Running,
    Signed,
    Failed { error: String },
}

impl From<SigningStatus> for Signing {
    fn from(status: SigningStatus) -> Self {
        match status {
            SigningStatus::Signing => Self::Running,
            SigningStatus::Signed => Self::Signed,
            SigningStatus::Failed(error) => Self::Failed { error },
        }
    }
}

/// Every setting there is for `config`: the fixed ones, and its audit log
/// outputs.
fn paths(config: &Config) -> Vec<String> {
    let outputs = config.audit_export.keys();
    SETTINGS_PATHS
        .iter()
        .map(|path| (*path).to_owned())
        .chain(outputs.map(|name| format!("audit_export.{name}")))
        .collect()
}

fn defaults(config: &Config) -> anyhow::Result<BTreeMap<&'static str, Value>> {
    let defaults = Config::from_toml("")?;
    Ok(BTreeMap::from([
        ("http.listen", json!(defaults.listen_addr())),
        ("turn.enabled", json!(defaults.turn.enabled)),
        ("turn.host", json!(config.public_url.host_str())),
        ("turn.listen", json!(defaults.turn.listen)),
        ("turn.relay_port_min", json!(defaults.turn.relay_port_min)),
        ("turn.relay_port_max", json!(defaults.turn.relay_port_max)),
        (
            "remote.idle_timeout_seconds",
            json!(defaults.remote.idle_timeout_seconds),
        ),
        (
            "toolbox.max_file_bytes",
            json!(defaults.toolbox.max_file_bytes),
        ),
        (
            "database.max_connections",
            json!(db::default_connections(&config.database_url())),
        ),
        (
            "database.acquire_timeout_seconds",
            json!(defaults.database.acquire_timeout_seconds),
        ),
        (
            "database.write_timeout_seconds",
            json!(defaults.database.write_timeout_seconds),
        ),
        ("log.level", json!(defaults.log.level)),
        ("log.format", json!("text")),
    ]))
}

/// `GET /v1/server`
pub async fn get(
    State(state): State<AppState>,
    actor: Authorized,
    connection: Connection,
) -> Result<Json<View>, ApiError> {
    actor.require(Permission::ServerManage)?;
    let store = Store::new(&state.config.data_dir);
    let revision = store.revision()?;
    // As saved: `admin reset-server-settings` may have changed them since the
    // server started.
    let reloaded = state.config.reloaded();
    let config = reloaded.as_ref().unwrap_or(&state.config);
    let mut settings = BTreeMap::new();
    let mut locked = BTreeMap::new();
    for path in paths(config) {
        if let Some(source) = config.sources.overridden(&path) {
            locked.insert(path.clone(), source);
        }
        if let Some(value) = config.sources.value(&path) {
            let value = store.shown(&path, value);
            settings.insert(path, value);
        }
    }
    let mut certificate = state.server.certificate();
    certificate.error = certificate.error.map(|error| store.worded(&error));
    let mut refused = store.refused();
    if let Some(refused) = &mut refused {
        refused.error = store.worded(&refused.error);
    }
    Ok(Json(View {
        revision,
        settings,
        locked,
        defaults: defaults(config)?,
        status: Status {
            version: meshrmm_self_update::CURRENT_VERSION,
            started_at: state.server.started_at,
            listening: state.server.listening(),
            connection,
            public_url: state
                .config
                .public_url_set
                .then(|| state.config.public_origin()),
            certificate,
            turn: state.turn.status(),
            release: state.downloads.version().map(str::to_owned),
            macos_signing: state.downloads.macos_signing().map(Into::into),
            windows_signing: state.downloads.windows_signing().map(Into::into),
            database: DatabaseStatus {
                backend: state.database.backend(),
                data_dir: state.config.data_dir.display().to_string(),
            },
            refused,
        },
    }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Update {
    /// The one the changes were made to.
    revision: String,
    /// Settings by their paths; null for the default.
    changes: BTreeMap<String, Value>,
    /// Save whatever the warnings.
    #[serde(default)]
    accept_warnings: bool,
}

#[derive(Debug, Serialize)]
pub struct Updated {
    /// Whether the settings were saved and the server restarts; otherwise
    /// the warnings need confirming.
    saved: bool,
    warnings: Vec<String>,
    /// Where the website will be.
    public_url: Option<String>,
}

fn restarting() -> ApiError {
    ApiError::conflict("the server is restarting; try again in a moment").with_code("restarting")
}

/// `PUT /v1/server`: saves changed settings and restarts the server to use
/// them.
pub async fn put(
    State(state): State<AppState>,
    actor: Authorized,
    connection: Connection,
    JsonBody(update): JsonBody<Update>,
) -> Result<(StatusCode, Json<Updated>), ApiError> {
    actor.require(Permission::ServerManage)?;
    let _saving = state.server.saving.try_lock().map_err(|_| {
        ApiError::conflict("someone else is changing the server's settings; try again in a moment")
            .with_code("settings_changed")
    })?;
    if state.server.restarting() {
        return Err(restarting());
    }
    if state.backups.running().is_some() {
        return Err(ApiError::conflict(
            "a backup is being made, and new settings restart the server; try again when it's done",
        )
        .with_code("backup_running"));
    }
    let store = Store::new(&state.config.data_dir);
    if store.revision()? != update.revision {
        return Err(ApiError::conflict(
            "the server's settings have changed since you opened them; reload the page",
        )
        .with_code("settings_changed"));
    }
    for path in update.changes.keys() {
        if let Some(source) = state.config.sources.overridden(path) {
            return Err(ApiError::conflict(format!(
                "{path} is set by {source}, so it can only be changed there"
            ))
            .with_code("setting_locked"));
        }
    }
    let mut draft = store
        .draft(&update.changes)
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let invalid = |error: anyhow::Error| ApiError::bad_request(store.worded(&format!("{error:#}")));
    let mut config = draft.config(&state.config).map_err(invalid)?;
    // The default address depends on `tls`: a change there mustn't move the
    // server from where whoever makes it, or Docker, finds it.
    if let Some(address) = state.server.listening()
        && config.http.listen.is_none()
        && config.listen_addr() != address
        && !update.changes.contains_key("http.listen")
    {
        draft.set("http.listen", address.to_string());
        config = draft.config(&state.config).map_err(invalid)?;
    }
    let mut checks = Checks {
        state: &state,
        config: &config,
        connection: &connection,
        warnings: Vec::new(),
    };
    checks.run(&update.changes).await.map_err(invalid)?;
    let updated = Updated {
        saved: checks.warnings.is_empty() || update.accept_warnings,
        warnings: checks.warnings,
        public_url: config.public_url_set.then(|| config.public_origin()),
    };
    if !updated.saved {
        return Ok((StatusCode::OK, Json(updated)));
    }
    let changes: BTreeMap<&String, Value> = update
        .changes
        .keys()
        .map(|path| {
            let value = config.sources.value(path);
            let value = value.map_or(Value::Null, |value| store.shown(path, value));
            (path, value)
        })
        .collect();
    let mut transaction = state.database.begin().await?;
    audit::record(
        &mut transaction,
        &actor.actor(),
        "server.update",
        Target::settings(),
        json!({ "changes": changes }),
    )
    .await?;
    draft.save()?;
    if let Err(error) = transaction.commit().await {
        store.refuse("the change could not be recorded in the audit log")?;
        return Err(error.into());
    }
    restart(&state);
    Ok((StatusCode::ACCEPTED, Json(updated)))
}

fn restart(state: &AppState) {
    let server = state.server.clone();
    server.restart_soon();
    tokio::spawn(async move {
        tokio::time::sleep(RESTART_DELAY).await;
        server.restart();
    });
}

/// Tries the settings a change is about.
struct Checks<'a> {
    state: &'a AppState,
    /// With the change.
    config: &'a Config,
    connection: &'a Connection,
    warnings: Vec<String>,
}

impl Checks<'_> {
    async fn run(&mut self, changes: &BTreeMap<String, Value>) -> anyhow::Result<()> {
        let sections: BTreeSet<&str> = changes
            .keys()
            .map(|path| match path.split_once('.') {
                Some((section @ ("http" | "turn"), _)) => section,
                _ => path.as_str(),
            })
            .collect();
        for section in sections {
            match section {
                "public_url" => self.public_url().await?,
                "tls" => self.tls().await?,
                "http" => self.listen().await?,
                "turn" => self.turn().await?,
                "backups" => self.backups().await?,
                "downloads.macos_signing" => {
                    if let Some(signing) = self.config.downloads.macos_signing.clone() {
                        tokio::task::spawn_blocking(move || {
                            developer_id::check_certificate(&signing)
                        })
                        .await??;
                    }
                }
                "downloads.windows_signing" => {
                    if let Some(signing) = &self.config.downloads.windows_signing {
                        within("checking the certificate", authenticode::check(signing)).await?;
                    }
                }
                _ => {
                    if let Some(name) = section.strip_prefix("audit_export.") {
                        self.audit_export(name).await?;
                    }
                }
            }
        }
        Ok(())
    }

    async fn public_url(&mut self) -> anyhow::Result<()> {
        let (before, after) = (&self.state.config, self.config);
        if before.public_url_set && before.public_origin() != after.public_origin() {
            let old = before.public_origin();
            let (devices,): (i64,) = self
                .state
                .database
                .fetch_one(
                    &Query::select()
                        .expr(Func::count(Expr::col(Agents::Id)))
                        .from(Agents::Table)
                        .to_owned(),
                )
                .await?;
            if devices > 0 {
                self.warnings.push(format!(
                    "{devices} enrolled devices connect to {old}. They go offline, and need their Agents installed again, unless that address keeps leading to this server."
                ));
            }
            if before.public_url.host_str() != after.public_url.host_str() {
                self.warnings.push(
                    "Everyone's passkeys stop working, as they belong to the old address. Make sure you can sign in with your password.".to_owned(),
                );
            }
        }
        if after.public_url_set
            && let Some(url::Host::Domain(host)) = after.public_url.host()
            && host != "localhost"
            && within("looking it up", async {
                Ok(tokio::net::lookup_host((host, 443)).await?.next())
            })
            .await
            .ok()
            .flatten()
            .is_none()
        {
            self.warnings.push(format!(
                "The server can't find {host} in DNS. Devices and browsers need a DNS record that leads to this server."
            ));
        }
        self.certificate_names().await
    }

    async fn tls(&mut self) -> anyhow::Result<()> {
        match &self.config.tls {
            TlsConfig::Proxy { .. } if self.connection.tls => self.warnings.push(
                "You have this page open without a reverse proxy. Agents won't connect until one is in front of the server and forwards to it.".to_owned(),
            ),
            TlsConfig::Acme { .. } | TlsConfig::Files { .. } if !self.connection.tls => {
                self.warnings.push(
                    "You have this page open through a reverse proxy that uses plain HTTP to the server. It stops working until the proxy uses HTTPS, or you open the server's own address.".to_owned(),
                );
            }
            TlsConfig::SelfSigned if self.config.public_url_set => self.warnings.push(
                "Agents don't connect to a server that has only its own certificate.".to_owned(),
            ),
            _ => {}
        }
        self.certificate_names().await
    }

    /// Whether the certificate files load and are for the public URL.
    async fn certificate_names(&mut self) -> anyhow::Result<()> {
        let TlsConfig::Files {
            cert_path,
            key_path,
        } = &self.config.tls
        else {
            return Ok(());
        };
        let files = CertificateFiles::new(cert_path.clone(), key_path.clone());
        let (_, certificate) = files.load().await?;
        if certificate
            .expires_at
            .is_some_and(|at| at <= crate::time::now_ms())
        {
            anyhow::bail!("the certificate has expired");
        }
        let host = self.config.public_url.host_str().unwrap_or_default();
        let host = host.trim_matches(['[', ']']);
        if self.config.public_url_set && !certificate.names.iter().any(|name| covers(name, host)) {
            self.warnings.push(format!(
                "The certificate isn't for {host}, so browsers and Agents will refuse it. It is for {}.",
                if certificate.names.is_empty() {
                    "no name".to_owned()
                } else {
                    certificate.names.join(", ")
                }
            ));
        }
        self.warnings.dedup();
        Ok(())
    }

    async fn listen(&mut self) -> anyhow::Result<()> {
        let address = self.config.listen_addr();
        let now = self.state.server.listening();
        // The server itself holds the port it has.
        if now.is_none_or(|now| now.port() != address.port()) {
            TcpListener::bind(address)
                .await
                .map_err(|error| anyhow::anyhow!("can't listen on {address}: {error}"))?;
        }
        if now != Some(address) {
            self.warnings.push(format!(
                "The website moves to {address}. If you can't reach it there, sign in to the server's machine and run `meshrmm-server admin reset-server-settings http.listen`, then restart the server."
            ));
        }
        Ok(())
    }

    async fn turn(&mut self) -> anyhow::Result<()> {
        let turn = &self.config.turn;
        if !turn.enabled {
            return Ok(());
        }
        if turn.listen.port() != self.state.config.turn.listen.port() {
            UdpSocket::bind(turn.listen)
                .await
                .map_err(|error| anyhow::anyhow!("can't listen on {}: {error}", turn.listen))?;
        }
        if turn.public_ip.is_none()
            && (self.config.public_url_set || turn.host.is_some())
            && let Err(error) =
                within("looking it up", turn::resolve(&self.config.turn_host())).await
        {
            self.warnings
                .push(format!("Relaying won't work yet: {error:#}."));
        }
        Ok(())
    }

    async fn backups(&mut self) -> anyhow::Result<()> {
        let Some(backups) = &self.config.backups else {
            return Ok(());
        };
        within(
            "reaching the destination",
            backups::restore::check_destinations(backups),
        )
        .await?;
        backups::restore::check_programs(self.config).await
    }

    async fn audit_export(&mut self, name: &str) -> anyhow::Result<()> {
        let Some(output) = self.config.audit_export.get(name) else {
            return Ok(());
        };
        if let Some(file) = &output.file {
            // A line appended to the database or the instance key ruins it.
            let folder = file.parent().and_then(|folder| folder.canonicalize().ok());
            let data_dir = self.config.data_dir.canonicalize()?;
            if folder.is_some_and(|folder| folder.starts_with(data_dir)) {
                anyhow::bail!("file can't be in the server's data directory");
            }
        }
        audit_export::Destination::new(output)?.check().await
    }
}

async fn within<T>(
    what: &str,
    check: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    tokio::time::timeout(CHECK_TIMEOUT, check)
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("{what} took too long")))
}

/// Whether a certificate's `name` is `host`'s.
fn covers(name: &str, host: &str) -> bool {
    name.eq_ignore_ascii_case(host)
        || name
            .strip_prefix("*.")
            .zip(host.split_once('.'))
            .is_some_and(|(name, (_, parent))| name.eq_ignore_ascii_case(parent))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseChoice {
    /// The setup link's.
    token: String,
    /// `postgres://...`, or null for SQLite in the data directory.
    url: Option<String>,
}

/// `POST /v1/setup/database`: chooses where the server keeps its data,
/// before it has any, and restarts it there.
pub async fn choose_database(
    State(state): State<AppState>,
    attempt: TokenAttempt,
    JsonBody(choice): JsonBody<DatabaseChoice>,
) -> Result<StatusCode, ApiError> {
    let _saving = state.server.saving.lock().await;
    if state.server.restarting() {
        return Err(restarting());
    }
    if users::count(&mut &state.database).await? > 0 {
        return Err(super::setup::already_complete());
    }
    if !state.auth.setup.matches(&choice.token) {
        return Err(super::setup::invalid_token());
    }
    attempt.accepted(&state);
    if let Some(source) = state.config.sources.overridden("database.url") {
        return Err(ApiError::conflict(format!(
            "the database is set by {source}, so it can only be changed there"
        ))
        .with_code("setting_locked"));
    }
    let url = choice
        .url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty());
    if let Some(url) = url {
        within("connecting to the database", check_database(url))
            .await
            .map_err(|error| ApiError::bad_request(format!("{error:#}")))?;
    }
    Store::new(&state.config.data_dir).choose_database(url)?;
    restart(&state);
    Ok(StatusCode::ACCEPTED)
}

/// Whether a new server can keep its data in the database at `url`.
async fn check_database(url: &str) -> anyhow::Result<()> {
    if !url.starts_with("postgres://") && !url.starts_with("postgresql://") {
        anyhow::bail!("the address must start with postgres://");
    }
    let database = Database::connect(url, 1).await?;
    let checked = async {
        // Another server's data needs its instance key, too.
        if database.schema_version().await?.is_some()
            && users::count(&mut &database).await? > 0
        {
            anyhow::bail!(
                "the database holds another MeshRMM server's data; use an empty one, or `meshrmm-server restore` to move a server here"
            );
        }
        Ok(())
    }
    .await;
    database.close().await;
    checked
}

/// Refuses what would send people or devices to the server's address while
/// nobody has set it.
pub(super) fn require_address(state: &AppState) -> Result<(), ApiError> {
    if state.config.public_url_set {
        return Ok(());
    }
    Err(ApiError::conflict(
        "set the server's address on the website's Server page first: links and Agents need it",
    )
    .with_code("address_not_set"))
}

/// What [`super::instance`] says about the server's settings before anyone
/// signs in.
#[derive(Debug, Serialize)]
pub struct SetupOptions {
    database: db::Backend,
    /// The configuration file or the environment sets the database.
    database_locked: bool,
}

impl SetupOptions {
    pub fn new(state: &AppState) -> Self {
        Self {
            database: state.database.backend(),
            database_locked: state.config.sources.overridden("database.url").is_some(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_certificates_names_cover_hosts() {
        assert!(covers("RMM.example.com", "rmm.example.com"));
        assert!(covers("*.example.com", "rmm.example.com"));
        assert!(covers("192.0.2.1", "192.0.2.1"));
        assert!(!covers("*.example.com", "example.com"));
        assert!(!covers("*.example.com", "a.rmm.example.com"));
        assert!(!covers("example.com", "rmm.example.com"));
    }

    #[test]
    fn a_proxy_in_docker_is_trusted_by_its_network() {
        let network = |peer: &str| proxy_network(peer.parse().unwrap()).to_string();
        assert_eq!(network("172.18.0.5"), "172.18.0.0/16");
        assert_eq!(network("127.0.0.1"), "127.0.0.1/32");
        assert_eq!(network("192.168.1.4"), "192.168.1.4/32");
        assert_eq!(network("::1"), "::1/128");
    }

    #[test]
    fn every_default_is_of_a_setting() {
        let config = Config::from_toml("").unwrap();
        for path in defaults(&config).unwrap().keys() {
            assert!(crate::server_settings::known(path), "{path}");
        }
    }
}
