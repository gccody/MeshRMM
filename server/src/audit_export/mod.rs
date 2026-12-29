//! The audit log's outputs outside the database: JSON-lines files and syslog
//! collectors. See docs/audit-log-export.md.
//!
//! `audit_export` in the server's settings lists them. The website can't turn
//! off those in the configuration file, so they suit a log that even whoever
//! runs the website must not silence. Events are delivered from the database and never from
//! the request that records them: one task numbers committed events, and a
//! task for each output sends those after the last it delivered, whose number
//! is saved once the output has the events. So a slow or dead output holds up
//! nothing but itself, and it goes on where it stopped, in order, after an
//! outage or a restart. A failure between a delivery and saving its number
//! sends the same events again.
pub mod file;
pub mod syslog;

use std::{
    collections::BTreeMap,
    fmt,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use chrono::{DateTime, SecondsFormat};
use sea_query::{Expr, ExprTrait, Func, OnConflict, Order, Query, SelectStatement};
use serde::Serialize;
use tokio::{sync::watch, task::JoinSet};
use url::{Host, Url};

pub use crate::config::SyslogFraming as Framing;
use crate::{
    audit::{self, Event},
    config::AuditExportConfig,
    db::{
        self, Database,
        tables::{AuditEvents, AuditExports},
    },
    http::AppState,
    time::now_ms,
};

/// How often newly committed events are looked for.
const POLL: Duration = Duration::from_secs(1);
/// Events numbered, or sent to a file or over a connection, at once.
const BATCH: u64 = 500;
/// Datagrams sent at once: a collector that doesn't read them for a moment
/// drops those past its socket's buffer.
const UDP_BATCH: u64 = 50;
/// A failed output is tried again after 1 second, then 2, up to this.
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// An output that keeps failing is logged this often, and one that fails now
/// and then at most every [`FLAPPING_LOG_INTERVAL`].
const FAILING_LOG_INTERVAL: Duration = Duration::from_secs(60 * 60);
const FLAPPING_LOG_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Where an output sends events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    File(PathBuf),
    /// The local syslog socket.
    Local(PathBuf),
    Udp {
        host: String,
        port: u16,
    },
    Tcp {
        host: String,
        port: u16,
        framing: Framing,
        tls: Option<TlsFiles>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TlsFiles {
    pub ca_file: Option<PathBuf>,
    /// The client certificate and its key.
    pub client: Option<(PathBuf, PathBuf)>,
}

impl fmt::Display for Destination {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (scheme, host, port) = match self {
            Self::File(path) => return write!(formatter, "{}", path.display()),
            Self::Local(path) => return write!(formatter, "unix://{}", path.display()),
            Self::Udp { host, port } => ("udp", host, port),
            Self::Tcp {
                host, port, tls, ..
            } => (if tls.is_some() { "tls" } else { "tcp" }, host, port),
        };
        if host.contains(':') {
            write!(formatter, "{scheme}://[{host}]:{port}")
        } else {
            write!(formatter, "{scheme}://{host}:{port}")
        }
    }
}

impl Destination {
    /// Checks an output's settings.
    pub fn new(config: &AuditExportConfig) -> anyhow::Result<Self> {
        let destination = match (&config.file, &config.syslog) {
            (Some(path), None) => {
                if !path.is_absolute() || path.file_name().is_none() {
                    bail!("file must be the absolute path of a file");
                }
                Self::File(path.clone())
            }
            (None, Some(url)) => Self::syslog(url, config)?,
            _ => bail!("needs either file or syslog, not both"),
        };
        let tls = matches!(&destination, Self::Tcp { tls: Some(_), .. });
        if !tls
            && (config.ca_file.is_some()
                || config.certificate.is_some()
                || config.private_key.is_some())
        {
            bail!("ca_file, certificate and private_key go with a tls:// syslog address");
        }
        if config.framing.is_some() && !matches!(destination, Self::Tcp { .. }) {
            bail!("framing goes with a tcp:// or tls:// syslog address");
        }
        Ok(destination)
    }

    fn syslog(url: &Url, config: &AuditExportConfig) -> anyhow::Result<Self> {
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            bail!("syslog takes only a scheme, host and port, or the path of a socket");
        }
        if url.scheme() == "unix" {
            if url.has_host() || !url.path().starts_with('/') || url.path() == "/" {
                bail!("syslog needs a socket's path, such as unix:///dev/log");
            }
            return Ok(Self::Local(PathBuf::from(url.path())));
        }
        let host = match url.host() {
            Some(Host::Domain(host)) if !host.is_empty() => host.to_owned(),
            Some(Host::Ipv4(address)) => address.to_string(),
            Some(Host::Ipv6(address)) => address.to_string(),
            _ => bail!("syslog needs a host, such as tls://logs.example.com:6514"),
        };
        if !matches!(url.path(), "" | "/") {
            bail!("syslog takes no path after the host and port");
        }
        let framing = config.framing.unwrap_or_default();
        match url.scheme() {
            "udp" => Ok(Self::Udp {
                host,
                port: url.port().unwrap_or(514),
            }),
            "tcp" => Ok(Self::Tcp {
                host,
                port: url.port().unwrap_or(514),
                framing,
                tls: None,
            }),
            "tls" => {
                let client = match (&config.certificate, &config.private_key) {
                    (Some(certificate), Some(key)) => Some((certificate.clone(), key.clone())),
                    (None, None) => None,
                    _ => bail!("certificate and private_key go together"),
                };
                Ok(Self::Tcp {
                    host,
                    port: url.port().unwrap_or(6514),
                    framing,
                    tls: Some(TlsFiles {
                        ca_file: config.ca_file.clone(),
                        client,
                    }),
                })
            }
            _ => bail!("syslog must start with udp://, tcp://, tls:// or unix://"),
        }
    }

    /// Finds what can be found wrong without sending anything.
    pub async fn check(&self) -> anyhow::Result<()> {
        match self {
            Self::File(path) => {
                let directory = path.parent().context("the file has no directory")?;
                if !directory.is_dir() {
                    bail!("the directory {} doesn't exist", directory.display());
                }
                if path.exists() && !path.is_file() {
                    bail!("{} isn't a regular file", path.display());
                }
            }
            Self::Tcp {
                host,
                tls: Some(files),
                ..
            } => {
                syslog::tls_config(files).await?;
                rustls::pki_types::ServerName::try_from(host.as_str())
                    .context("the collector's name can't be in a certificate")?;
            }
            Self::Local(_) | Self::Udp { .. } | Self::Tcp { tls: None, .. } => {}
        }
        Ok(())
    }

    fn batch(&self) -> u64 {
        match self {
            Self::Udp { .. } => UDP_BATCH,
            _ => BATCH,
        }
    }

    /// Delivers the events, in order. An error may leave some delivered.
    async fn deliver(&self, events: &[Numbered], hostname: &str) -> anyhow::Result<()> {
        match self {
            Self::File(path) => {
                let path = path.clone();
                let mut lines = String::new();
                for event in events {
                    lines.push_str(&event.json());
                    lines.push('\n');
                }
                tokio::task::spawn_blocking(move || file::append(&path, lines.as_bytes()))
                    .await??;
                Ok(())
            }
            Self::Local(path) => syslog::send_local(path, events).await,
            Self::Udp { host, port } => syslog::send_udp(host, *port, events, hostname).await,
            Self::Tcp {
                host,
                port,
                framing,
                tls,
            } => syslog::send_tcp(host, *port, tls.as_ref(), *framing, events, hostname).await,
        }
    }
}

/// An event as every output sends it.
#[derive(Debug, Clone, Serialize)]
pub struct Numbered {
    // First, as `file` tells an interrupted line by it.
    pub sequence: i64,
    /// `created_at` in RFC 3339, in UTC.
    pub time: String,
    #[serde(flatten)]
    pub event: Event,
}

impl Numbered {
    fn new(sequence: i64, event: Event) -> Self {
        Self {
            sequence,
            time: DateTime::from_timestamp_millis(event.created_at)
                .unwrap_or_default()
                .to_rfc3339_opts(SecondsFormat::Millis, true),
            event,
        }
    }

    fn json(&self) -> String {
        serde_json::to_string(self).expect("audit events serialize")
    }
}

/// An output that fails, since when and why.
#[derive(Debug, Clone)]
struct Failure {
    since: i64,
    error: String,
    logged: bool,
}

#[derive(Debug)]
struct Output {
    destination: Destination,
    failure: Mutex<Option<Failure>>,
}

/// The configured outputs, by name, and how each is doing.
#[derive(Debug, Clone, Default)]
pub struct Exports(Arc<BTreeMap<String, Output>>);

#[derive(Debug, Serialize)]
pub struct OutputStatus {
    name: String,
    destination: String,
    /// Events committed that it doesn't have yet.
    pending: i64,
    last_delivered_at: Option<i64>,
    /// While it fails: since when, and the last error.
    failing_since: Option<i64>,
    error: Option<String>,
}

impl Exports {
    pub fn new(config: &BTreeMap<String, AuditExportConfig>) -> anyhow::Result<Self> {
        let mut outputs = BTreeMap::new();
        for (name, config) in config {
            let destination = Destination::new(config)?;
            outputs.insert(
                name.clone(),
                Output {
                    destination,
                    failure: Mutex::default(),
                },
            );
        }
        Ok(Self(Arc::new(outputs)))
    }

    pub async fn status(&self, database: &Database) -> db::Result<Vec<OutputStatus>> {
        if self.0.is_empty() {
            return Ok(Vec::new());
        }
        // Read at once: events numbered between two reads would be in neither.
        let (last, unnumbered): (Option<i64>, i64) = database
            .fetch_one(
                &Query::select()
                    .expr(select_last_sequence())
                    .expr(
                        Query::select()
                            .expr(Expr::cust("CAST(COUNT(*) AS BIGINT)"))
                            .from(AuditEvents::Table)
                            .and_where(Expr::col(AuditEvents::Sequence).is_null())
                            .to_owned(),
                    )
                    .to_owned(),
            )
            .await?;
        let last = last.unwrap_or(0);
        let mut statuses = Vec::new();
        for (name, output) in self.0.iter() {
            let position = position(database, name).await?;
            let failure = lock(&output.failure).clone();
            statuses.push(OutputStatus {
                name: name.clone(),
                destination: output.destination.to_string(),
                pending: Ord::max(last - position.map_or(0, |(sequence, _)| sequence), 0)
                    + unnumbered,
                last_delivered_at: position.map(|(_, delivered_at)| delivered_at),
                failing_since: failure.as_ref().map(|failure| failure.since),
                error: failure.map(|failure| failure.error),
            });
        }
        Ok(statuses)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Numbers and delivers events until the returned task is aborted. Does
/// nothing without outputs.
pub fn spawn(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if state.audit_exports.0.is_empty() {
            return;
        }
        let hostname = match state.config.public_url.host() {
            Some(Host::Ipv6(address)) => address.to_string(),
            Some(host) => host.to_string(),
            None => "-".to_owned(),
        };
        let (numbered, last) = watch::channel(0);
        let mut tasks = JoinSet::new();
        for (name, output) in state.audit_exports.0.iter() {
            tracing::info!(output = %name, destination = %output.destination, "exporting the audit log");
            tasks.spawn(run_output(
                state.clone(),
                name.clone(),
                hostname.clone(),
                last.clone(),
            ));
        }
        let mut logged: Option<Instant> = None;
        loop {
            match number(&state.database).await {
                Ok(count) => {
                    match last_sequence(&state.database).await {
                        Ok(last) => {
                            numbered.send_if_modified(|sent| std::mem::replace(sent, last) != last);
                        }
                        Err(error) => tracing::debug!(%error, "could not read the audit log"),
                    }
                    if count == BATCH {
                        continue;
                    }
                }
                Err(error) => {
                    if logged.is_none_or(|at| at.elapsed() >= FLAPPING_LOG_INTERVAL) {
                        logged = Some(Instant::now());
                        tracing::warn!(%error, "could not number new audit events for export; trying again");
                    }
                }
            }
            tokio::time::sleep(POLL).await;
        }
    })
}

/// The committed events without a number yet, oldest first.
pub fn unnumbered() -> SelectStatement {
    Query::select()
        .column(AuditEvents::Id)
        .from(AuditEvents::Table)
        .and_where(Expr::col(AuditEvents::Sequence).is_null())
        // Led by the constant column so PostgreSQL, too, reads the index in
        // order instead of sorting.
        .order_by(AuditEvents::Sequence, Order::Asc)
        .order_by(AuditEvents::CreatedAt, Order::Asc)
        .order_by(AuditEvents::Id, Order::Asc)
        .limit(BATCH)
        .to_owned()
}

/// Numbers up to [`BATCH`] events and returns how many it did.
async fn number(database: &Database) -> db::Result<u64> {
    let events: Vec<(String,)> = database.fetch_all(&unnumbered()).await?;
    if events.is_empty() {
        return Ok(0);
    }
    let mut transaction = database.begin().await?;
    let (last,): (Option<i64>,) = transaction.fetch_one(&select_last_sequence()).await?;
    let mut sequence = last.unwrap_or(0);
    for (id,) in &events {
        sequence += 1;
        transaction
            .execute(
                &Query::update()
                    .table(AuditEvents::Table)
                    .value(AuditEvents::Sequence, sequence)
                    .and_where(Expr::col(AuditEvents::Id).eq(id.as_str()))
                    .to_owned(),
            )
            .await?;
    }
    transaction.commit().await?;
    Ok(events.len() as u64)
}

fn select_last_sequence() -> SelectStatement {
    Query::select()
        .expr(Func::max(Expr::col(AuditEvents::Sequence)))
        .from(AuditEvents::Table)
        .to_owned()
}

async fn last_sequence(database: &Database) -> db::Result<i64> {
    let (last,): (Option<i64>,) = database.fetch_one(&select_last_sequence()).await?;
    Ok(last.unwrap_or(0))
}

/// The last event the output delivered, and when.
async fn position(database: &Database, name: &str) -> db::Result<Option<(i64, i64)>> {
    database
        .fetch_optional(
            &Query::select()
                .columns([AuditExports::Sequence, AuditExports::DeliveredAt])
                .from(AuditExports::Table)
                .and_where(Expr::col(AuditExports::Name).eq(name))
                .to_owned(),
        )
        .await
}

/// Delivers events to one output for as long as the server runs.
async fn run_output(
    state: AppState,
    name: String,
    hostname: String,
    mut last: watch::Receiver<i64>,
) {
    let output = &state.audit_exports.0[&name];
    let mut backoff = Duration::from_secs(1);
    let mut logged: Option<Instant> = None;
    loop {
        // Marked seen before looking, so an event numbered meanwhile wakes it.
        last.borrow_and_update();
        match deliver_next(&state.database, &name, &output.destination, &hostname).await {
            Ok(delivered) => {
                backoff = Duration::from_secs(1);
                if delivered > 0
                    && let Some(failure) = lock(&output.failure).take()
                    && failure.logged
                {
                    tracing::info!(output = %name, "the audit log export is delivering again");
                }
                if delivered < output.destination.batch() && last.changed().await.is_err() {
                    return;
                }
            }
            Err(error) => {
                let error = format!("{error:#}");
                {
                    let mut current = lock(&output.failure);
                    let failure = current.get_or_insert_with(|| Failure {
                        since: now_ms(),
                        error: String::new(),
                        logged: false,
                    });
                    failure.error.clone_from(&error);
                    let interval = if failure.logged {
                        FAILING_LOG_INTERVAL
                    } else {
                        FLAPPING_LOG_INTERVAL
                    };
                    if logged.is_none_or(|at| at.elapsed() >= interval) {
                        logged = Some(Instant::now());
                        failure.logged = true;
                        tracing::warn!(
                            output = %name,
                            destination = %output.destination,
                            error,
                            "could not export audit events; they are kept and sent once the output works again"
                        );
                    }
                }
                tokio::time::sleep(backoff).await;
                backoff = Ord::min(backoff * 2, MAX_BACKOFF);
            }
        }
    }
}

/// Delivers the output's next batch, saves that it did, and returns how many
/// events were in it.
async fn deliver_next(
    database: &Database,
    name: &str,
    destination: &Destination,
    hostname: &str,
) -> anyhow::Result<u64> {
    let position = position(database, name)
        .await?
        .map_or(0, |(sequence, _)| sequence);
    let events: Vec<Numbered> =
        audit::numbered_after(&mut &*database, position, destination.batch())
            .await?
            .into_iter()
            .map(|(sequence, event)| Numbered::new(sequence, event))
            .collect();
    let Some(last) = events.last() else {
        return Ok(0);
    };
    destination.deliver(&events, hostname).await?;
    database
        .execute(
            &Query::insert()
                .into_table(AuditExports::Table)
                .columns([
                    AuditExports::Name,
                    AuditExports::Sequence,
                    AuditExports::DeliveredAt,
                ])
                .values_panic([name.into(), last.sequence.into(), now_ms().into()])
                .on_conflict(
                    OnConflict::column(AuditExports::Name)
                        .update_columns([AuditExports::Sequence, AuditExports::DeliveredAt])
                        .to_owned(),
                )
                .to_owned(),
        )
        .await?;
    Ok(events.len() as u64)
}
