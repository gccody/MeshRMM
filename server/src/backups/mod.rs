//! Backups of the server itself: its database and what a restore needs from
//! the data directory, in one encrypted file ([`archive`]), kept in a
//! directory, a bucket or both ([`destination`]). See docs/self-hosting.md,
//! "Backups".
//!
//! server.toml's `[backups]` says where they go and names the file with the
//! passphrase, so a website user can neither read the passphrase nor send
//! backups elsewhere; the database holds when they run, how long they are
//! kept and who hears of a failure.
//!
//! One backup is made at a time per data directory, by the server or the
//! command line, under [`lock_backups`]. It is put together in a folder of
//! the data directory, and only a finished file is stored under its name. A
//! scheduled one the server was stopped during runs again when it starts;
//! one that a crash cut short is recorded as failed instead, so that a backup
//! that kills the server doesn't do so over and over. One a person asked the
//! server for is recorded as failed either way, since nothing makes it again.
pub mod archive;
pub mod database;
pub mod destination;
pub mod restore;

use std::{
    fs::{self, File, TryLockError},
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use age::secrecy::SecretString;
use anyhow::{Context, bail};
use sea_query::{Expr, ExprTrait, Order, Query};
use serde::{Deserialize, Serialize};
use serde_json::{Map, json};
use tokio::sync::Notify;

use self::{
    archive::{Manifest, Migration},
    destination::Name,
};
use crate::{
    audit::{self, Actor, Target},
    automation::schedule,
    config::{BackupsConfig, Config},
    db::{
        self, Backend, Database, Executor,
        tables::{
            BackupChannels, BackupRuns, BackupSettings, EffectiveUserRoles, NotificationChannels,
            Users,
        },
    },
    http::{ApiError, AppState},
    mail::{self, Smtp},
    notifications::{self, Link, Notification, Tone},
    rbac::ADMINISTRATOR_ROLE_ID,
    reports::schedules::{FrequencyKind, When},
    secrets::{self, hex},
    settings,
    time::{DAY_MS, now_ms},
    users::new_id,
};

const STAGING: &str = "backup-staging";
/// In [`STAGING`]: the [`Request`] of the backup being made there.
const REQUEST: &str = "request.json";
/// A shorter passphrase is refused: whoever gets hold of a backup can guess
/// at it for as long as they like.
const MIN_PASSPHRASE_CHARS: usize = 12;
/// How long finished backups are listed.
const RUN_RETENTION_MS: i64 = 180 * DAY_MS;
pub const MAX_RETENTION_DAYS: i64 = 3650;
const INTERVAL: Duration = Duration::from_secs(30);

/// Reads a file that holds only a secret, less its last line's end.
fn read_secret(path: &Path, name: &str) -> anyhow::Result<String> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("could not read backups.{name} {}", path.display()))?;
    Ok(text.trim_end_matches(['\r', '\n']).to_owned())
}

pub fn read_passphrase(path: &Path) -> anyhow::Result<SecretString> {
    let passphrase = read_secret(path, "passphrase_file")?;
    if passphrase.chars().count() < MIN_PASSPHRASE_CHARS {
        bail!(
            "the passphrase in {} is too short: it needs at least {MIN_PASSPHRASE_CHARS} characters",
            path.display()
        );
    }
    Ok(SecretString::from(passphrase))
}

/// Held while it exists; the system lets go of it when the process ends,
/// however it does.
#[derive(Debug)]
pub struct Lock {
    file: File,
}

impl Drop for Lock {
    /// Closing the file isn't enough: a program being started at that moment
    /// has a copy of it for an instant, which would keep the lock.
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// `None` if another process, or another part of this one, holds it. The
/// lock is on a file or directory that is there already, opened to read, so
/// it leaves nothing behind that another user couldn't open.
fn lock(path: &Path) -> anyhow::Result<Option<Lock>> {
    let file = File::open(path).with_context(|| format!("could not open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(None),
        // Some network file systems have no locks.
        Err(TryLockError::Error(error)) => {
            tracing::warn!(path = %path.display(), %error, "could not lock the data directory");
        }
    }
    Ok(Some(Lock { file }))
}

/// Held by a running server, and by a restore, which needs it stopped.
pub fn lock_data_dir(data_dir: &Path) -> anyhow::Result<Option<Lock>> {
    lock(data_dir)
}

/// Held while a backup is made.
pub fn lock_backups(data_dir: &Path) -> anyhow::Result<Option<Lock>> {
    lock(&data_dir.join(archive::INSTANCE_KEY))
}

/// A folder in the data directory for a backup being made or restored,
/// readable by the server's user only. It is on the disk the server's data
/// is on, since it holds the same secrets, and is removed when dropped.
struct Staging {
    path: PathBuf,
    /// Left in the folder if it is dropped before the backup is done.
    unfinished: Option<Request>,
}

impl Staging {
    fn create(data_dir: &Path, name: &str) -> anyhow::Result<Self> {
        let path = data_dir.join(name);
        remove_dir(&path)?;
        secrets::ensure_data_dir(&path)?;
        Ok(Self {
            path,
            unfinished: None,
        })
    }

    /// The folder for the backup `request` asks for, which it names for
    /// [`recover`].
    fn for_backup(data_dir: &Path, request: &Request) -> anyhow::Result<Self> {
        let mut staging = Self::create(data_dir, STAGING)?;
        request.note(&staging.path)?;
        if request.trigger == Trigger::Manual {
            staging.unfinished = Some(request.clone());
        }
        Ok(staging)
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let removed = remove_dir(&self.path).and_then(|_| match &self.unfinished {
            // The server is stopping, and records it when it starts.
            Some(request) => {
                secrets::ensure_data_dir(&self.path)?;
                request.note(&self.path)
            }
            None => Ok(()),
        });
        if let Err(error) = removed {
            tracing::warn!(
                error = format!("{error:#}"),
                "could not remove a backup's temporary files"
            );
        }
    }
}

/// Whether there was one.
fn remove_dir(path: &Path) -> anyhow::Result<bool> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("could not remove {}", path.display())),
    }
}

/// How a backup went.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    /// The file's name and size, once it reached a destination.
    pub name: Option<String>,
    pub size_bytes: Option<u64>,
    pub error: Option<String>,
}

/// Makes a backup in `staging` and returns its file and size.
async fn make(
    config: &Config,
    passphrase: SecretString,
    database: &Database,
    staging: &Staging,
    request: &Request,
    at_ms: i64,
) -> anyhow::Result<(PathBuf, u64)> {
    let url = config.database_url();
    let snapshot = staging.join(archive::DATABASE);
    let postgres_version = match database.backend() {
        Backend::Sqlite => {
            database::snapshot_sqlite(&url, &snapshot).await?;
            None
        }
        Backend::Postgres => {
            let bin_dir = config
                .backups
                .as_ref()
                .and_then(|backups| backups.postgres_bin_dir.clone());
            let postgres = database::Postgres::connect(&url, bin_dir).await?;
            let version = postgres.version;
            let into = snapshot.clone();
            tokio::task::spawn_blocking(move || postgres.dump(&into)).await??;
            Some(version)
        }
    };
    let migrations = database
        .applied_migrations()
        .await
        .context("could not read the database's version")?
        .into_iter()
        .map(|(version, checksum)| Migration {
            version,
            checksum: hex(&checksum),
        })
        .collect();
    let manifest = Manifest::new(
        at_ms,
        config.public_origin(),
        database.backend(),
        postgres_version,
        migrations,
        request.clone(),
    );
    let file = staging.join("backup");
    let data_dir = config.data_dir.clone();
    tokio::task::spawn_blocking(move || {
        let size = archive::write(&file, &passphrase, &manifest, &snapshot, &data_dir)?;
        // The upload may take long, and needs only the encrypted file.
        fs::remove_file(&snapshot).context("could not remove the database's snapshot")?;
        Ok((file, size))
    })
    .await?
}

/// Makes a backup and stores it in every destination of `backups`, then
/// deletes those older than `retention_days`. `_lock` is
/// [`lock_backups`]'.
pub async fn back_up(
    config: &Config,
    backups: &BackupsConfig,
    database: &Database,
    retention_days: i64,
    request: &Request,
    _lock: &Lock,
) -> Outcome {
    match store(config, backups, database, retention_days, request).await {
        Ok(outcome) => outcome,
        Err(error) => Outcome {
            error: Some(format!("{error:#}")),
            ..Outcome::default()
        },
    }
}

async fn store(
    config: &Config,
    backups: &BackupsConfig,
    database: &Database,
    retention_days: i64,
    request: &Request,
) -> anyhow::Result<Outcome> {
    let mut staging = Staging::for_backup(&config.data_dir, request)?;
    let outcome = store_from(config, backups, database, retention_days, request, &staging).await;
    // However it went, it is recorded now.
    staging.unfinished = None;
    outcome
}

async fn store_from(
    config: &Config,
    backups: &BackupsConfig,
    database: &Database,
    retention_days: i64,
    request: &Request,
    staging: &Staging,
) -> anyhow::Result<Outcome> {
    let passphrase = read_passphrase(&backups.passphrase_file)?;
    let name = Name::new(&config.public_url, now_ms());
    let (file, size_bytes) =
        make(config, passphrase, database, staging, request, name.at_ms).await?;
    let mut outcome = Outcome::default();
    let mut errors = Vec::new();
    for (label, destination) in destination::all(backups) {
        let stored = async {
            let destination = destination?;
            destination.sweep(&name.server);
            destination.store(&name, &file).await?;
            anyhow::Ok(destination)
        }
        .await;
        match stored {
            Ok(destination) => {
                outcome.name = Some(name.to_string());
                outcome.size_bytes = Some(size_bytes);
                let before = name.at_ms - retention_days * DAY_MS;
                // The backup is made; a key that may only add backups, say,
                // is no reason to call it failed.
                match destination.prune(&name.server, before).await {
                    Ok(0) => {}
                    Ok(removed) => tracing::info!(removed, %destination, "deleted old backups"),
                    Err(error) => tracing::warn!(
                        error = format!("{error:#}"),
                        %destination,
                        "could not delete old backups"
                    ),
                }
            }
            Err(error) => errors.push(format!("could not store the backup in {label}: {error:#}")),
        }
    }
    if !errors.is_empty() {
        outcome.error = Some(errors.join("; "));
    }
    Ok(outcome)
}

/// What asked for a backup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    Schedule,
    Manual,
    Cli,
}

impl Trigger {
    fn as_str(self) -> &'static str {
        match self {
            Self::Schedule => "schedule",
            Self::Manual => "manual",
            Self::Cli => "cli",
        }
    }
}

/// Who or what asked for a backup, and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub trigger: Trigger,
    /// In words, as [`Actor::label`].
    pub requested_by: String,
    pub user_id: Option<String>,
    pub started_at: i64,
}

impl Request {
    pub fn new(trigger: Trigger, actor: &Actor, started_at: i64) -> Self {
        Self {
            trigger,
            requested_by: actor.label.clone(),
            user_id: actor.user_id.clone(),
            started_at,
        }
    }

    /// Writes it to `directory`, safe from a crash right after.
    fn note(&self, directory: &Path) -> anyhow::Result<()> {
        let path = directory.join(REQUEST);
        (|| {
            let mut file = crate::storage::create_private(&path)?;
            file.write_all(&serde_json::to_vec(self)?)?;
            file.sync_all()?;
            destination::sync_directory(directory)
        })()
        .with_context(|| format!("could not write {}", path.display()))
    }

    /// The one a backup that never finished left in `directory`.
    fn noted(directory: &Path) -> Option<Self> {
        let noted = fs::read(directory.join(REQUEST)).ok()?;
        serde_json::from_slice(&noted).ok()
    }
}

/// A finished backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct Run {
    pub id: String,
    pub trigger: String,
    pub requested_by: String,
    /// `succeeded` or `failed`.
    pub status: String,
    pub name: Option<String>,
    pub size_bytes: Option<i64>,
    pub error: Option<String>,
    pub started_at: i64,
    pub finished_at: i64,
}

impl Run {
    fn succeeded(&self) -> bool {
        self.status == "succeeded"
    }
}

fn select_runs() -> sea_query::SelectStatement {
    Query::select()
        .columns([
            BackupRuns::Id,
            BackupRuns::Trigger,
            BackupRuns::RequestedBy,
            BackupRuns::Status,
            BackupRuns::Name,
            BackupRuns::SizeBytes,
            BackupRuns::Error,
            BackupRuns::StartedAt,
            BackupRuns::FinishedAt,
        ])
        .from(BackupRuns::Table)
        .order_by(BackupRuns::FinishedAt, Order::Desc)
        .order_by(BackupRuns::Id, Order::Desc)
        .to_owned()
}

/// The latest backups, newest first.
pub async fn runs(executor: &mut impl Executor, limit: u64) -> db::Result<Vec<Run>> {
    executor
        .fetch_all(&select_runs().limit(limit).to_owned())
        .await
}

pub async fn last_success(executor: &mut impl Executor) -> db::Result<Option<Run>> {
    executor
        .fetch_optional(
            &select_runs()
                .and_where(Expr::col(BackupRuns::Status).eq("succeeded"))
                .limit(1)
                .to_owned(),
        )
        .await
}

/// Lists a backup that `request` asked for and that finished at
/// `finished_at`.
async fn insert(
    executor: &mut impl Executor,
    request: &Request,
    outcome: &Outcome,
    finished_at: i64,
) -> db::Result<()> {
    let size_bytes = outcome
        .size_bytes
        .map(|size| i64::try_from(size).unwrap_or(i64::MAX));
    let status = if outcome.error.is_some() {
        "failed"
    } else {
        "succeeded"
    };
    executor
        .execute(
            &Query::insert()
                .into_table(BackupRuns::Table)
                .columns([
                    BackupRuns::Id,
                    BackupRuns::Trigger,
                    BackupRuns::RequestedBy,
                    BackupRuns::Status,
                    BackupRuns::Name,
                    BackupRuns::SizeBytes,
                    BackupRuns::Error,
                    BackupRuns::StartedAt,
                    BackupRuns::FinishedAt,
                ])
                .values_panic([
                    new_id().into(),
                    request.trigger.as_str().into(),
                    request.requested_by.as_str().into(),
                    status.into(),
                    outcome.name.clone().into(),
                    size_bytes.into(),
                    outcome.error.clone().into(),
                    request.started_at.into(),
                    finished_at.into(),
                ])
                .to_owned(),
        )
        .await
        .map(|_| ())
}

/// Records a finished backup, for the website and in the audit log, and
/// forgets those from long ago.
pub async fn record(
    database: &Database,
    request: &Request,
    actor: &Actor,
    outcome: &Outcome,
) -> db::Result<()> {
    let now = now_ms();
    let mut transaction = database.begin().await?;
    insert(&mut transaction, request, outcome, now).await?;
    transaction
        .execute(
            &Query::delete()
                .from_table(BackupRuns::Table)
                .and_where(Expr::col(BackupRuns::FinishedAt).lt(now - RUN_RETENTION_MS))
                .to_owned(),
        )
        .await?;
    audit::record(
        &mut transaction,
        actor,
        if outcome.error.is_some() {
            "backup.fail"
        } else {
            "backup.create"
        },
        Target::backup(outcome.name.as_deref().unwrap_or("none")),
        json!({
            "trigger": request.trigger,
            "size_bytes": outcome.size_bytes,
            "error": outcome.error,
        }),
    )
    .await?;
    transaction.commit().await
}

/// When backups run, how long they are kept and who hears of failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    pub enabled: bool,
    pub when: When,
    pub retention_days: i64,
    pub channel_ids: Vec<String>,
    active_since: Option<i64>,
    pub next_run_at: Option<i64>,
    stale_notified_at: Option<i64>,
}

impl Schedule {
    /// When the backup that should have been made since `last_success` is
    /// late: a day after it was due.
    fn overdue_at(&self, last_success: Option<i64>) -> Option<i64> {
        if !self.enabled {
            return None;
        }
        let days = match self.when.kind() {
            FrequencyKind::Daily => 1,
            FrequencyKind::Weekly => 7,
            FrequencyKind::Monthly => 31,
        };
        // Turning the schedule on starts the wait anew.
        let since = Ord::max(self.active_since?, last_success.unwrap_or(0));
        Some(since + (days + 1) * DAY_MS)
    }
}

#[derive(sqlx::FromRow)]
struct ScheduleRow {
    enabled: bool,
    frequency: String,
    time_of_day: String,
    weekday: Option<i64>,
    day_of_month: Option<i64>,
    time_zone: String,
    retention_days: i64,
    active_since: Option<i64>,
    next_run_at: Option<i64>,
    stale_notified_at: Option<i64>,
}

pub async fn load_schedule(executor: &mut impl Executor) -> anyhow::Result<Schedule> {
    let row: ScheduleRow = executor
        .fetch_one(
            &Query::select()
                .columns([
                    BackupSettings::Enabled,
                    BackupSettings::Frequency,
                    BackupSettings::TimeOfDay,
                    BackupSettings::Weekday,
                    BackupSettings::DayOfMonth,
                    BackupSettings::TimeZone,
                    BackupSettings::RetentionDays,
                    BackupSettings::ActiveSince,
                    BackupSettings::NextRunAt,
                    BackupSettings::StaleNotifiedAt,
                ])
                .from(BackupSettings::Table)
                .to_owned(),
        )
        .await?;
    let channels: Vec<(String,)> = executor
        .fetch_all(
            &Query::select()
                .column(BackupChannels::ChannelId)
                .from(BackupChannels::Table)
                .order_by(BackupChannels::ChannelId, Order::Asc)
                .to_owned(),
        )
        .await?;
    let kind = FrequencyKind::parse(&row.frequency).context("unknown backup frequency")?;
    Ok(Schedule {
        enabled: row.enabled,
        when: When::parse(
            kind,
            &row.time_of_day,
            row.weekday.and_then(|day| u8::try_from(day).ok()),
            row.day_of_month.and_then(|day| u32::try_from(day).ok()),
            &row.time_zone,
        )
        .map_err(anyhow::Error::msg)
        .context("the backup schedule can't be read")?,
        retention_days: row.retention_days,
        channel_ids: channels.into_iter().map(|(id,)| id).collect(),
        active_since: row.active_since,
        next_run_at: row.next_run_at,
        stale_notified_at: row.stale_notified_at,
    })
}

/// The settings as requests send them.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleInput {
    pub enabled: bool,
    pub frequency: FrequencyKind,
    /// `HH:MM`.
    pub time: String,
    /// ISO day, Monday = 1, for a weekly schedule.
    #[serde(default)]
    pub weekday: Option<u8>,
    /// For a monthly schedule, 1 to 28.
    #[serde(default)]
    pub day_of_month: Option<u32>,
    pub time_zone: String,
    pub retention_days: i64,
    #[serde(default)]
    pub channel_ids: Vec<String>,
}

/// Saves the settings and records who did.
pub async fn save_schedule(
    executor: &mut impl Executor,
    mut input: ScheduleInput,
    actor: &Actor,
    now: i64,
) -> Result<(), ApiError> {
    let invalid = |message: String| ApiError::bad_request(message).with_code("invalid_schedule");
    let when = When::parse(
        input.frequency,
        &input.time,
        input.weekday,
        input.day_of_month,
        &input.time_zone,
    )
    .map_err(invalid)?;
    if !(1..=MAX_RETENTION_DAYS).contains(&input.retention_days) {
        return Err(invalid(format!(
            "backups are kept for 1 to {MAX_RETENTION_DAYS} days"
        )));
    }
    for id in &input.channel_ids {
        crate::agents::parse_id(id, "notification channel")?;
    }
    input.channel_ids.sort();
    input.channel_ids.dedup();
    if !input.channel_ids.is_empty() {
        let found: Vec<(String,)> = executor
            .fetch_all(
                &Query::select()
                    .column(NotificationChannels::Id)
                    .from(NotificationChannels::Table)
                    .and_where(Expr::col(NotificationChannels::Id).is_in(input.channel_ids.clone()))
                    .to_owned(),
            )
            .await?;
        if found.len() != input.channel_ids.len() {
            return Err(ApiError::not_found(
                "a chosen notification channel no longer exists",
            ));
        }
    }
    let previous = load_schedule(executor).await.map_err(|error| {
        tracing::error!(
            error = format!("{error:#}"),
            "could not load the backup settings"
        );
        ApiError::internal()
    })?;
    // A new schedule isn't late for what the old one missed.
    let (active_since, next_run_at) = if !input.enabled {
        (None, None)
    } else if previous.enabled && previous.when == when {
        (previous.active_since, previous.next_run_at)
    } else {
        (Some(now), when.next_after(now))
    };
    executor
        .execute(
            &Query::update()
                .table(BackupSettings::Table)
                .values([
                    (BackupSettings::Enabled, input.enabled.into()),
                    (BackupSettings::Frequency, when.kind().as_str().into()),
                    (
                        BackupSettings::TimeOfDay,
                        schedule::format_time_of_day(when.time).into(),
                    ),
                    (
                        BackupSettings::Weekday,
                        when.weekday().map(i64::from).into(),
                    ),
                    (
                        BackupSettings::DayOfMonth,
                        when.day_of_month().map(i64::from).into(),
                    ),
                    (BackupSettings::TimeZone, when.zone.name().into()),
                    (BackupSettings::RetentionDays, input.retention_days.into()),
                    (BackupSettings::ActiveSince, active_since.into()),
                    (BackupSettings::NextRunAt, next_run_at.into()),
                    (BackupSettings::UpdatedAt, now.into()),
                ])
                .to_owned(),
        )
        .await?;
    executor
        .execute(&Query::delete().from_table(BackupChannels::Table).to_owned())
        .await?;
    if !input.channel_ids.is_empty() {
        let mut insert = Query::insert();
        insert
            .into_table(BackupChannels::Table)
            .columns([BackupChannels::ChannelId]);
        for id in &input.channel_ids {
            insert.values_panic([id.as_str().into()]);
        }
        executor.execute(&insert).await?;
    }
    audit::record(
        executor,
        actor,
        "backup_settings.update",
        Target::settings(),
        json!({
            "enabled": input.enabled,
            "frequency": when.kind(),
            "time": schedule::format_time_of_day(when.time),
            "weekday": when.weekday(),
            "day_of_month": when.day_of_month(),
            "time_zone": when.zone.name(),
            "retention_days": input.retention_days,
            "channel_ids": input.channel_ids,
        }),
    )
    .await?;
    Ok(())
}

async fn set(
    database: &Database,
    values: impl IntoIterator<Item = (BackupSettings, sea_query::SimpleExpr)>,
) -> db::Result<()> {
    database
        .execute(
            &Query::update()
                .table(BackupSettings::Table)
                .values(values)
                .to_owned(),
        )
        .await
        .map(|_| ())
}

/// The backup being made by this server.
#[derive(Debug, Clone, Serialize)]
pub struct Running {
    pub started_at: i64,
    pub requested_by: String,
}

#[derive(Debug, Clone, Default)]
pub struct Engine {
    inner: Arc<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    running: Mutex<Option<Running>>,
    wake: Notify,
}

impl Engine {
    /// Looks at the schedule again now.
    pub fn wake(&self) {
        self.inner.wake.notify_one();
    }

    pub fn running(&self) -> Option<Running> {
        self.running_mut().clone()
    }

    fn running_mut(&self) -> std::sync::MutexGuard<'_, Option<Running>> {
        self.inner
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// A backup that may start: nothing else makes one until it is dropped.
pub struct Ready {
    state: AppState,
    backups: BackupsConfig,
    request: Request,
    actor: Actor,
    lock: Lock,
}

/// `None` if a backup is being made already.
pub fn begin(state: &AppState, trigger: Trigger, actor: Actor) -> anyhow::Result<Option<Ready>> {
    let backups = state
        .config
        .backups
        .clone()
        .context("backups aren't set up in server.toml")?;
    let Some(lock) = lock_backups(&state.config.data_dir)? else {
        return Ok(None);
    };
    let request = Request::new(trigger, &actor, now_ms());
    *state.backups.running_mut() = Some(Running {
        started_at: request.started_at,
        requested_by: request.requested_by.clone(),
    });
    Ok(Some(Ready {
        state: state.clone(),
        backups,
        request,
        actor,
        lock,
    }))
}

impl Drop for Ready {
    fn drop(&mut self) {
        *self.state.backups.running_mut() = None;
    }
}

impl Ready {
    /// Makes the backup, records how it went and tells people if it failed.
    pub async fn run(self) -> anyhow::Result<Outcome> {
        let state = &self.state;
        let mut database = &state.database;
        let schedule = load_schedule(&mut database).await?;
        let before = runs(&mut database, 1).await?.pop();
        tracing::info!(
            trigger = self.request.trigger.as_str(),
            "backing up the server"
        );
        let outcome = back_up(
            &state.config,
            &self.backups,
            &state.database,
            schedule.retention_days,
            &self.request,
            &self.lock,
        )
        .await;
        record(&state.database, &self.request, &self.actor, &outcome).await?;
        match &outcome.error {
            None => {
                tracing::info!(
                    name = outcome.name,
                    size_bytes = outcome.size_bytes,
                    "backed up the server"
                );
                if schedule.stale_notified_at.is_some() {
                    set(
                        &state.database,
                        [(BackupSettings::StaleNotifiedAt, Option::<i64>::None.into())],
                    )
                    .await?;
                }
                if schedule.stale_notified_at.is_some()
                    || before.is_some_and(|before| !before.succeeded())
                {
                    notify(state, &schedule, recovered(state, &outcome).await?).await;
                }
            }
            Some(error) => {
                tracing::error!(error, "the backup failed");
                notify(state, &schedule, failed(state, &outcome).await?).await;
            }
        }
        Ok(outcome)
    }
}

/// Makes the scheduled backups and warns when they are overdue, until the
/// returned task is aborted.
pub fn spawn(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(error) = recover(&state, now_ms()).await {
            tracing::warn!(
                error = format!("{error:#}"),
                "could not clean up after a backup the server stopped during"
            );
        }
        loop {
            if let Err(error) = step(&state, now_ms()).await {
                tracing::warn!(
                    error = format!("{error:#}"),
                    "the backup task failed a step"
                );
            }
            tokio::select! {
                () = state.backups.inner.wake.notified() => {}
                () = tokio::time::sleep(INTERVAL) => {}
            }
        }
    })
}

/// Removes what a backup left when the server or the command line stopped
/// during it, and records it as failed. Returns whether there was one.
pub async fn recover(state: &AppState, now: i64) -> anyhow::Result<bool> {
    let Some(_lock) = lock_backups(&state.config.data_dir)? else {
        return Ok(false);
    };
    // A restore doesn't run beside a server.
    for name in [restore::VERIFY_STAGING, restore::RESTORE_STAGING] {
        remove_dir(&state.config.data_dir.join(name))?;
    }
    let staging = state.config.data_dir.join(STAGING);
    let request = Request::noted(&staging);
    remove_dir(&staging)?;
    // Without a note nothing of a backup had been made yet.
    let Some(request) = request else {
        return Ok(false);
    };
    let outcome = Outcome {
        error: Some("the server stopped before the backup finished".to_owned()),
        ..Outcome::default()
    };
    let actor = Actor {
        user_id: request.user_id.clone(),
        ..Actor::server(&request.requested_by)
    };
    record(&state.database, &request, &actor, &outcome).await?;
    let schedule = load_schedule(&mut &state.database).await?;
    // Any other leaves a scheduled one that is due for the next step.
    if request.trigger == Trigger::Schedule && schedule.next_run_at.is_some_and(|next| next <= now)
    {
        advance(state, &schedule, now).await?;
    }
    notify(state, &schedule, failed(state, &outcome).await?).await;
    Ok(true)
}

const SCHEDULE_LABEL: &str = "backup schedule";

/// Brings a restored database's record of backups up to date: it was copied
/// before the backup it came from, `name` of `size_bytes`, was finished, so
/// it doesn't list that one and has it still due. The schedule goes on from
/// `now`.
async fn resume_after_restore(
    executor: &mut impl Executor,
    manifest: &Manifest,
    name: &str,
    size_bytes: u64,
    now: i64,
) -> anyhow::Result<()> {
    let outcome = Outcome {
        name: Some(name.to_owned()),
        size_bytes: Some(size_bytes),
        error: None,
    };
    // The backup's own time is in whole seconds, so it can come out before
    // the moment it was asked for.
    let finished_at = Ord::max(manifest.created_at, manifest.request.started_at);
    insert(executor, &manifest.request, &outcome, finished_at).await?;
    let schedule = load_schedule(executor).await?;
    // Before the server's first look at the schedule there is nothing due.
    if schedule.enabled && schedule.next_run_at.is_some() {
        executor
            .execute(
                &Query::update()
                    .table(BackupSettings::Table)
                    .values([
                        (BackupSettings::ActiveSince, Some(now).into()),
                        (
                            BackupSettings::NextRunAt,
                            schedule.when.next_after(now).into(),
                        ),
                        (BackupSettings::StaleNotifiedAt, Option::<i64>::None.into()),
                    ])
                    .to_owned(),
            )
            .await?;
    }
    Ok(())
}

async fn advance(state: &AppState, schedule: &Schedule, now: i64) -> db::Result<()> {
    set(
        &state.database,
        [(
            BackupSettings::NextRunAt,
            schedule.when.next_after(now).into(),
        )],
    )
    .await
}

/// Makes the backup that is due at `now`, if one is, and warns if backups
/// are overdue. Returns how the backup went.
pub async fn step(state: &AppState, now: i64) -> anyhow::Result<Option<Outcome>> {
    if state.config.backups.is_none() {
        return Ok(None);
    }
    let mut database = &state.database;
    let mut schedule = load_schedule(&mut database).await?;
    if !schedule.enabled {
        return Ok(None);
    }
    if schedule.active_since.is_none() || schedule.next_run_at.is_none() {
        // The first start with [`BackupsConfig`].
        schedule.active_since = Some(now);
        schedule.next_run_at = schedule.when.next_after(now);
        set(
            &state.database,
            [
                (BackupSettings::ActiveSince, schedule.active_since.into()),
                (BackupSettings::NextRunAt, schedule.next_run_at.into()),
            ],
        )
        .await?;
    }
    let mut made = None;
    if schedule.next_run_at.is_some_and(|next| next <= now) {
        // While another is being made this one waits for the next step.
        if let Some(ready) = begin(state, Trigger::Schedule, Actor::server(SCHEDULE_LABEL))? {
            let ran = ready.run().await;
            // Only now, so that one the server is stopped during runs again.
            // The schedule may have been changed meanwhile.
            schedule = load_schedule(&mut database).await?;
            if schedule.next_run_at.is_some_and(|next| next <= now) {
                advance(state, &schedule, Ord::max(now, now_ms())).await?;
            }
            made = Some(ran?);
        }
    }
    warn_if_overdue(state, now).await?;
    Ok(made)
}

/// Tells people once that backups are overdue, until one succeeds.
async fn warn_if_overdue(state: &AppState, now: i64) -> anyhow::Result<()> {
    let mut database = &state.database;
    let schedule = load_schedule(&mut database).await?;
    if schedule.stale_notified_at.is_some() {
        return Ok(());
    }
    let last = last_success(&mut database).await?;
    let last_at = last.map(|run| run.finished_at);
    if schedule.overdue_at(last_at).is_none_or(|at| now < at) {
        return Ok(());
    }
    set(
        &state.database,
        [(BackupSettings::StaleNotifiedAt, Some(now).into())],
    )
    .await?;
    tracing::error!(?last_at, "backups are overdue");
    let since = match last_at {
        Some(at) => format!("The last backup that worked was made {}.", utc(at)),
        None => "No backup has ever worked.".to_owned(),
    };
    let notification = notification(
        state,
        "backup.overdue",
        "Backups are overdue on",
        format!(
            "{since} They should be made {}.",
            schedule.when.kind().as_str()
        ),
        Tone::Critical,
        json!({ "last_success_at": last_at }),
    )
    .await?;
    notify(state, &schedule, notification).await;
    Ok(())
}

fn utc(at_ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(at_ms)
        .unwrap_or_default()
        .format("%Y-%m-%d %H:%M UTC")
        .to_string()
}

async fn notification(
    state: &AppState,
    event: &'static str,
    summary: &str,
    body: String,
    tone: Tone,
    backup: serde_json::Value,
) -> anyhow::Result<Notification> {
    let settings = settings::load(&mut &state.database).await?;
    let mut data = Map::new();
    data.insert("backup".to_owned(), backup);
    Ok(Notification {
        event,
        summary: format!("{summary} {}", settings.instance_name),
        body: format!("{body}\n"),
        tone,
        link: Some(Link {
            label: "See the backups".to_owned(),
            url: format!("{}/backups", state.config.public_origin()),
        }),
        data,
    })
}

async fn failed(state: &AppState, outcome: &Outcome) -> anyhow::Result<Notification> {
    let error = outcome.error.as_deref().unwrap_or_default();
    let kept = match &outcome.name {
        Some(name) => format!(" {name} was still stored elsewhere."),
        None => String::new(),
    };
    notification(
        state,
        "backup.failed",
        "The backup failed on",
        format!("The server could not be backed up: {error}.{kept}"),
        Tone::Critical,
        json!({ "name": outcome.name, "error": error }),
    )
    .await
}

async fn recovered(state: &AppState, outcome: &Outcome) -> anyhow::Result<Notification> {
    notification(
        state,
        "backup.recovered",
        "Backups work again on",
        format!(
            "The server was backed up as {}.",
            outcome.name.as_deref().unwrap_or_default()
        ),
        Tone::Resolved,
        json!({ "name": outcome.name, "size_bytes": outcome.size_bytes }),
    )
    .await
}

/// Sends to the chosen channels that are turned on or, when there are none,
/// emails every administrator: a failed backup must not go unheard because
/// nobody chose who hears of it.
async fn notify(state: &AppState, schedule: &Schedule, notification: Notification) {
    let channels: db::Result<Vec<(String,)>> = state
        .database
        .fetch_all(
            &Query::select()
                .column(NotificationChannels::Id)
                .from(NotificationChannels::Table)
                .and_where(Expr::col(NotificationChannels::Enabled).eq(true))
                .and_where(Expr::col(NotificationChannels::Id).is_in(schedule.channel_ids.clone()))
                .to_owned(),
        )
        .await;
    match channels {
        Ok(channels) if !channels.is_empty() => {
            let ids = channels.into_iter().map(|(id,)| id).collect();
            notifications::dispatch(state, ids, notification);
            return;
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "could not read the backups' notification channels"),
    }
    let state = state.clone();
    // Email can be slow, and nothing waits for it.
    tokio::spawn(async move {
        if let Err(error) = email_administrators(&state, &notification).await {
            tracing::warn!(
                error = format!("{error:#}"),
                summary = notification.summary,
                "could not email the administrators about backups"
            );
        }
    });
}

async fn email_administrators(state: &AppState, notification: &Notification) -> anyhow::Result<()> {
    let mut database = &state.database;
    let settings = settings::load(&mut database).await?;
    let smtp = Smtp::from_settings(&settings, &state.instance_key, &mail::hello_name(state))?
        .context("email isn't set up on this server, and no notification channel is chosen")?;
    let administrators = Query::select()
        .column(EffectiveUserRoles::UserId)
        .from(EffectiveUserRoles::Table)
        .and_where(Expr::col(EffectiveUserRoles::RoleId).eq(ADMINISTRATOR_ROLE_ID))
        .to_owned();
    let addresses: Vec<(String,)> = database
        .fetch_all(
            &Query::select()
                .column(Users::Email)
                .from(Users::Table)
                .and_where(Expr::col(Users::Disabled).eq(false))
                .and_where(Expr::col(Users::Id).in_subquery(administrators))
                .to_owned(),
        )
        .await?;
    for (address,) in addresses {
        if let Err(error) = smtp
            .send(&address, &notification.summary, notification.text())
            .await
        {
            tracing::warn!(
                error = format!("{error:#}"),
                "could not email an administrator about backups"
            );
        }
    }
    Ok(())
}

/// How backups stand, for the website.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Standing {
    /// server.toml has no `[backups]`.
    NotConfigured,
    /// None was made yet, and none is late.
    Waiting,
    Ok,
    /// The latest one failed.
    Failed,
    Overdue,
}

pub fn standing(
    configured: bool,
    schedule: &Schedule,
    last: Option<&Run>,
    last_success: Option<&Run>,
    now: i64,
) -> Standing {
    if !configured {
        return Standing::NotConfigured;
    }
    let overdue_at = schedule.overdue_at(last_success.map(|run| run.finished_at));
    if overdue_at.is_some_and(|at| now >= at) {
        return Standing::Overdue;
    }
    match last {
        None => Standing::Waiting,
        Some(run) if run.succeeded() => Standing::Ok,
        Some(_) => Standing::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schedule(kind: FrequencyKind, active_since: Option<i64>) -> Schedule {
        Schedule {
            enabled: true,
            when: When::parse(kind, "03:00", Some(1), Some(1), "UTC").unwrap(),
            retention_days: 30,
            channel_ids: Vec::new(),
            active_since,
            next_run_at: None,
            stale_notified_at: None,
        }
    }

    fn run(status: &str, at: i64) -> Run {
        Run {
            id: "run".into(),
            trigger: "schedule".into(),
            requested_by: SCHEDULE_LABEL.into(),
            status: status.into(),
            name: None,
            size_bytes: None,
            error: None,
            started_at: at,
            finished_at: at,
        }
    }

    #[test]
    fn a_backup_is_overdue_a_day_after_it_was_due() {
        let daily = schedule(FrequencyKind::Daily, Some(10 * DAY_MS));
        assert_eq!(daily.overdue_at(None), Some(12 * DAY_MS));
        assert_eq!(daily.overdue_at(Some(20 * DAY_MS)), Some(22 * DAY_MS));
        // One from before the schedule was turned on doesn't make it late.
        assert_eq!(daily.overdue_at(Some(DAY_MS)), Some(12 * DAY_MS));
        let weekly = schedule(FrequencyKind::Weekly, Some(0));
        assert_eq!(weekly.overdue_at(None), Some(8 * DAY_MS));
        assert_eq!(
            schedule(FrequencyKind::Daily, None).overdue_at(None),
            None,
            "before the server's first look at it"
        );
        let off = Schedule {
            enabled: false,
            ..daily
        };
        assert_eq!(off.overdue_at(None), None);
    }

    #[test]
    fn the_standing_says_the_worst() {
        let daily = schedule(FrequencyKind::Daily, Some(0));
        let (good, bad) = (run("succeeded", DAY_MS), run("failed", 2 * DAY_MS));
        let now = 2 * DAY_MS + 1;
        assert_eq!(
            standing(false, &daily, Some(&bad), None, now),
            Standing::NotConfigured
        );
        assert_eq!(standing(true, &daily, None, None, 1), Standing::Waiting);
        assert_eq!(
            standing(true, &daily, Some(&good), Some(&good), now),
            Standing::Ok
        );
        assert_eq!(
            standing(true, &daily, Some(&bad), Some(&good), now),
            Standing::Failed
        );
        assert_eq!(
            standing(true, &daily, Some(&bad), Some(&good), 4 * DAY_MS),
            Standing::Overdue
        );
    }

    #[test]
    fn one_backup_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(archive::INSTANCE_KEY), "key").unwrap();
        let held = lock_backups(dir.path()).unwrap();
        assert!(held.is_some());
        assert!(lock_backups(dir.path()).unwrap().is_none());
        assert!(
            lock_data_dir(dir.path()).unwrap().is_some(),
            "a backup doesn't stop the server from starting"
        );
        drop(held);
        assert!(lock_backups(dir.path()).unwrap().is_some());
    }

    #[test]
    fn short_passphrases_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("passphrase");
        fs::write(&path, "short\n").unwrap();
        assert!(read_passphrase(&path).is_err());
        fs::write(&path, "long enough to use\r\n").unwrap();
        use age::secrecy::ExposeSecret;
        assert_eq!(
            read_passphrase(&path).unwrap().expose_secret(),
            "long enough to use"
        );
    }
}
