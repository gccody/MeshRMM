//! Starting jobs' runs, deliveries and update runs on their devices, a few
//! at a time.
//!
//! A pass starts at most [`Limits::batch`] queued devices, while fewer than
//! [`Limits::in_flight`] of their [`Class`]'s job runs await a report, and
//! while the device has fewer than [`MAX_PER_DEVICE`] of its own; both
//! limits grow with the connected Agents (see [`limits`]). Quick runs
//! (scripts, file deliveries, update scans) and long ones (update installs,
//! application runs) each have their own ceiling, so a fleet-wide install
//! can't hold the slots a script on one device needs. A pass takes devices
//! from the queued jobs in turn: the first of every job, then the second of
//! every job, and so on, with jobs that have fewer devices left to start
//! first in each round and the older first among equals. So a job on one
//! device starts within a pass or two however large the jobs queued before
//! it, and a job on a thousand devices still reaches them over a minute or
//! so, its results trickling in rather than arriving together. A pass reads
//! the jobs that have devices that could start, then each one's first such
//! devices by an index read limited to a page ([`next_parts`]), and puts
//! them in that order itself: what it reads grows with the jobs, not with
//! their queued devices. Jobs with more than a page left to start count as
//! equals in each round, the older first, since a page is all a pass reads
//! of each. A queued
//! device that can't start yet, because it is at its limit, installing
//! updates or busy with applications, is left out of the pass rather than
//! holding up the devices queued after it, and starts on a pass after its
//! runs report. Waiting devices are queued when their Agent connects, and
//! missed when the job expires first. A wake job's queued devices are
//! offline ones: they are woken together, through the relays the wake
//! requests pick, on the next pass however full the dispatcher is, since
//! they hold no run.
//!
//! A job still being created is left alone: no pass starts, queues, wakes or
//! expires its devices until its last transaction clears its mark and
//! announces it. Only a deleted device's parts are missed in it as in any
//! other job ([`device_removed`], [`miss_deleted`]), as its later batches
//! leave the device out.
//!
//! What was checked when a job was made is checked again as each part starts
//! ([`authority`]): one whose starter may no longer run it on the device, or
//! whose device changed company, is missed. A part that can't start for an
//! error of its own, such as a value that can't be decrypted, is logged and
//! fails, at once or after [`START_RETRY_MS`], while the pass goes on with
//! the others.
use std::collections::HashMap;

use meshrmm_protocol_types::{
    AgentCommand, FileDeliveryDestination, FileDeliveryRequest, MIN_RESTART_POSTPONE_MINUTES,
    RebootBehavior, RunAs, ScriptLanguage, ScriptRunRequest, UpdateHolds,
};
use sea_query::{Cond, Expr, ExprTrait, Order, Query, UnionType};

use super::{
    authority::{self, Starter},
    jobs::{self, DeviceState, Kind, Offline, Outcome, RunTable, TargetKind},
};
use crate::{
    applications::tables::ApplicationRuns,
    custom_fields::FieldsError,
    db::{
        self, Executor,
        tables::{
            Agents, AutomationPolicyDevices, FileDeliveries, JobDevices, Jobs, ScriptRuns,
            UpdateRuns,
        },
    },
    http::AppState,
    realtime::Unsent,
    time::{MINUTE_MS, SECOND_MS},
    toolbox::{self, DELIVERY_WINDOW_MS, NewDelivery, NewRun, RUN_REPORT_GRACE_MS, Source},
    updates::{
        rules as update_rules,
        runs::{
            self as update_runs, INSTALL_REPORT_WINDOW_MS, Install, Kind as UpdateKind,
            SCAN_REPORT_WINDOW_MS,
        },
    },
    users::new_id,
};

/// The devices a pass starts however few Agents are connected: a small
/// server works as it always has.
pub const MIN_BATCH: u64 = 25;
/// The most devices a pass starts however many Agents are connected.
pub const MAX_BATCH: u64 = 250;
/// Connected Agents for each device a pass starts.
const AGENTS_PER_START: u64 = 100;
/// The runs of a class that may await a report however few Agents are
/// connected.
pub const MIN_IN_FLIGHT: i64 = 500;
/// The most runs of a class awaiting a report however many Agents are
/// connected.
pub const MAX_IN_FLIGHT: i64 = 5_000;
/// Connected Agents for each run of a class that may await a report.
const AGENTS_PER_RUN: i64 = 4;
/// The most of a device's job runs and deliveries awaiting a report at once,
/// well under the eight scripts an Agent runs at a time.
pub const MAX_PER_DEVICE: i64 = 2;

/// How many devices a pass may start, and how many runs of each class may
/// await a report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Devices started per pass, and wake jobs' devices woken besides.
    pub batch: u64,
    /// Runs of one class awaiting a report.
    pub in_flight: i64,
}

impl Limits {
    /// The most queued devices a pass reads, leaving room for devices that
    /// reach their limit during the pass.
    fn page(self) -> u64 {
        self.batch * 4
    }
}

/// The limits with `connected` Agents: a device started per pass for every
/// 100, and a run of each class in flight for every 4, between today's
/// floors and the caps.
///
/// | Connected | Per pass | In flight, each class |
/// |---|---|---|
/// | 100 | 25 | 500 |
/// | 1,000 | 25 | 500 |
/// | 10,000 | 100 | 2,500 |
/// | 100,000 | 250 | 5,000 |
///
/// The engine passes every second while devices are queued, so the batch
/// is the starts per second. A start is one transaction of a few statements
/// (the run, the device's part, and for updates and applications a check of
/// what the device runs), and its report later is another few: 250 a second
/// is about 500 small write transactions a second, well within what
/// SQLite's single writer commits in WAL mode without a sync per commit,
/// leaving it most of each second for heartbeats, metrics and reports by
/// hand. A fleet-wide script job on 100,000 devices is handed out in about
/// seven minutes. The in-flight cap bounds the reports that can arrive at
/// once, 10,000 across both classes, and the devices a pass names as at
/// their limit, at most half of that; at 5,000 installs of half an hour,
/// 100,000 devices are patched in about ten hours.
pub fn limits(connected: usize) -> Limits {
    let connected = u64::try_from(connected).unwrap_or(u64::MAX);
    Limits {
        batch: (connected / AGENTS_PER_START).clamp(MIN_BATCH, MAX_BATCH),
        in_flight: (i64::try_from(connected).unwrap_or(i64::MAX) / AGENTS_PER_RUN)
            .clamp(MIN_IN_FLIGHT, MAX_IN_FLIGHT),
    }
}

/// How long a job's runs await a report, which decides whose in-flight
/// ceiling they count against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Scripts, file deliveries and update scans: seconds to minutes.
    Quick,
    /// Update installs and application runs: half an hour or more.
    Long,
}

impl Class {
    const ALL: [Self; 2] = [Self::Quick, Self::Long];

    /// The class of a job's runs. A wake holds no run, so has none.
    pub fn of(kind: Kind) -> Option<Self> {
        match kind {
            Kind::Script | Kind::File | Kind::UpdateScan => Some(Self::Quick),
            Kind::UpdateInstall | Kind::AppInstall | Kind::AppUpdate | Kind::AppUninstall => {
                Some(Self::Long)
            }
            Kind::Wake => None,
        }
    }

    fn kinds(self) -> &'static [Kind] {
        match self {
            Self::Quick => &[Kind::Script, Kind::File, Kind::UpdateScan],
            Self::Long => &[
                Kind::UpdateInstall,
                Kind::AppInstall,
                Kind::AppUpdate,
                Kind::AppUninstall,
            ],
        }
    }
}

const EXPIRED: &str = "The device didn't connect before the job expired";
const DELETED: &str = "The device was deleted";
const FILE_GONE: &str = "The file was deleted from the toolbox before it was sent";

/// Misses the waiting devices of the unfinished jobs that expired by `now`,
/// or of those that expired after `since`, so each step looks only at the
/// jobs that expired since the last. Returns the jobs.
pub async fn expire(state: &AppState, since: Option<i64>, now: i64) -> db::Result<Vec<String>> {
    let database = &state.database;
    let mut select = Query::select();
    select
        .column(Jobs::Id)
        .from(Jobs::Table)
        .and_where(Expr::col(Jobs::FinishedAt).is_null())
        .and_where(jobs::created())
        .and_where(Expr::col(Jobs::ExpiresAt).lte(now));
    if let Some(since) = since {
        select.and_where(Expr::col(Jobs::ExpiresAt).gt(since));
    }
    let expired: Vec<(String,)> = database.fetch_all(&select).await?;
    let expired = expired.into_iter().map(|(id,)| id).collect::<Vec<_>>();
    for chunk in expired.chunks(QUEUE_CHUNK) {
        database
            .execute(
                &Query::update()
                    .table(JobDevices::Table)
                    .value(JobDevices::State, DeviceState::Missed.as_str())
                    .value(JobDevices::Detail, EXPIRED)
                    .value(JobDevices::UpdatedAt, now)
                    .and_where(Expr::col(JobDevices::JobId).is_in(chunk.iter().cloned()))
                    .and_where(Expr::col(JobDevices::State).eq(DeviceState::Waiting.as_str()))
                    .to_owned(),
            )
            .await?;
    }
    Ok(expired)
}

/// Misses the waiting and queued parts of devices that were deleted. Their
/// deletion misses them at once; this is for a server that stopped first.
/// It covers jobs still being created too: a deleted device has nothing to
/// wait for in any job, and nothing else is changed.
/// Returns how many.
pub async fn miss_deleted(state: &AppState, now: i64) -> db::Result<u64> {
    state
        .database
        .execute(
            &Query::update()
                .table(JobDevices::Table)
                .value(JobDevices::State, DeviceState::Missed.as_str())
                .value(JobDevices::Detail, DELETED)
                .value(JobDevices::UpdatedAt, now)
                .and_where(
                    Expr::col(JobDevices::State)
                        .is_in([DeviceState::Waiting.as_str(), DeviceState::Queued.as_str()]),
                )
                // Looks up the agent of each waiting or queued part, rather
                // than reading every agent.
                .and_where(
                    Expr::exists(
                        crate::agents::active()
                            .and_where(
                                Expr::col((Agents::Table, Agents::Id))
                                    .equals((JobDevices::Table, JobDevices::DeviceId)),
                            )
                            .to_owned(),
                    )
                    .not(),
                )
                .to_owned(),
        )
        .await
}

/// The most devices or jobs one statement names.
pub const QUEUE_CHUNK: usize = 500;

/// Queues the waiting parts of these devices, whose Agent connected, in
/// jobs that haven't expired. Returns the devices with parts queued.
pub async fn queue_devices(
    state: &AppState,
    device_ids: &[String],
    now: i64,
) -> db::Result<Vec<String>> {
    let waiting_in = |devices: &[String]| {
        Cond::all()
            .add(Expr::col(JobDevices::State).eq(DeviceState::Waiting.as_str()))
            .add(Expr::col(JobDevices::DeviceId).is_in(devices.iter().cloned()))
            // Expired jobs' waiting devices are missed, not started.
            .add(
                Expr::col(JobDevices::JobId).in_subquery(
                    Query::select()
                        .column(Jobs::Id)
                        .from(Jobs::Table)
                        .and_where(Expr::col(Jobs::FinishedAt).is_null())
                        .and_where(jobs::created())
                        .and_where(Expr::col(Jobs::ExpiresAt).gt(now))
                        .to_owned(),
                ),
            )
    };
    let mut queued = Vec::new();
    for chunk in device_ids.chunks(QUEUE_CHUNK) {
        // Most devices that connect wait in no job: looking first keeps the
        // pass from taking SQLite's write lock for them. A device that starts
        // waiting after the look, as the update alone could have missed too,
        // is queued by the next full pass.
        let waiting: Vec<(String,)> = state
            .database
            .fetch_all(
                &Query::select()
                    .distinct()
                    .column(JobDevices::DeviceId)
                    .from(JobDevices::Table)
                    .cond_where(waiting_in(chunk))
                    .to_owned(),
            )
            .await?;
        if waiting.is_empty() {
            continue;
        }
        let waiting = waiting.into_iter().map(|(id,)| id).collect::<Vec<_>>();
        let updated = state
            .database
            .execute(
                &Query::update()
                    .table(JobDevices::Table)
                    .value(JobDevices::State, DeviceState::Queued.as_str())
                    .value(JobDevices::UpdatedAt, now)
                    .cond_where(waiting_in(&waiting))
                    .to_owned(),
            )
            .await?;
        if updated > 0 {
            queued.extend(waiting);
        }
    }
    Ok(queued)
}

/// The devices waiting in these jobs.
pub async fn waiting_devices(state: &AppState, job_ids: &[String]) -> db::Result<Vec<String>> {
    let mut devices = Vec::new();
    for chunk in job_ids.chunks(QUEUE_CHUNK) {
        let rows: Vec<(String,)> = state
            .database
            .fetch_all(
                &Query::select()
                    .column(JobDevices::DeviceId)
                    .from(JobDevices::Table)
                    .and_where(Expr::col(JobDevices::JobId).is_in(chunk.iter().cloned()))
                    .and_where(Expr::col(JobDevices::State).eq(DeviceState::Waiting.as_str()))
                    .to_owned(),
            )
            .await?;
        devices.extend(rows.into_iter().map(|(id,)| id));
    }
    Ok(devices)
}

/// The SQL that is true of a part in an unfinished job whose creation ended.
fn in_created_job() -> sea_query::SimpleExpr {
    Expr::col(JobDevices::JobId).in_subquery(
        Query::select()
            .column(Jobs::Id)
            .from(Jobs::Table)
            .and_where(Expr::col(Jobs::FinishedAt).is_null())
            .and_where(jobs::created())
            .to_owned(),
    )
}

/// Queues every waiting device whose Agent is connected, for what the steps
/// missed, in jobs whose creation ended. Returns how many.
pub async fn queue_connected(state: &AppState, now: i64) -> db::Result<u64> {
    let database = &state.database;
    let waiting: Vec<(String,)> = database
        .fetch_all(
            &Query::select()
                .distinct()
                .column(JobDevices::DeviceId)
                .from(JobDevices::Table)
                .and_where(Expr::col(JobDevices::State).eq(DeviceState::Waiting.as_str()))
                .and_where(in_created_job())
                .to_owned(),
        )
        .await?;
    let connected = state.agents.connected();
    let online = waiting
        .into_iter()
        .map(|(id,)| id)
        .filter(|id| connected.contains(id))
        .collect::<Vec<_>>();
    let mut queued = 0;
    for chunk in online.chunks(500) {
        queued += database
            .execute(
                &Query::update()
                    .table(JobDevices::Table)
                    .value(JobDevices::State, DeviceState::Queued.as_str())
                    .value(JobDevices::UpdatedAt, now)
                    .and_where(Expr::col(JobDevices::State).eq(DeviceState::Waiting.as_str()))
                    .and_where(Expr::col(JobDevices::DeviceId).is_in(chunk.iter().cloned()))
                    .and_where(in_created_job())
                    .to_owned(),
            )
            .await?;
    }
    Ok(queued)
}

/// The SQL that is true of a job's run or delivery still awaiting a report.
fn awaiting_run(now: i64) -> sea_query::SimpleExpr {
    Expr::col(ScriptRuns::JobId)
        .is_not_null()
        .and(
            Expr::col(ScriptRuns::Status)
                .eq("pending")
                .and(Expr::cust(format!(
                    "created_at + timeout_seconds * {SECOND_MS} + {RUN_REPORT_GRACE_MS} >= {now}"
                ))),
        )
}

fn awaiting_delivery(now: i64) -> sea_query::SimpleExpr {
    Expr::col(FileDeliveries::JobId).is_not_null().and(
        Expr::col(FileDeliveries::Status)
            .eq("pending")
            .and(Expr::col(FileDeliveries::CreatedAt).gte(now - DELIVERY_WINDOW_MS)),
    )
}

fn awaiting_update_run(now: i64) -> sea_query::SimpleExpr {
    Expr::col(UpdateRuns::JobId)
        .is_not_null()
        .and(
            Expr::col(UpdateRuns::Status)
                .eq("pending")
                .and(Expr::cust(format!(
                    "created_at + CASE kind WHEN 'scan' THEN {SCAN_REPORT_WINDOW_MS} \
                 ELSE {INSTALL_REPORT_WINDOW_MS} END >= {now}"
                ))),
        )
}

/// The jobs' runs, deliveries, update runs and application runs awaiting a
/// report.
#[derive(Debug, Default)]
struct InFlight {
    quick: i64,
    long: i64,
    /// On each device that has any.
    per_device: HashMap<String, i64>,
}

impl InFlight {
    fn of(&mut self, class: Class) -> &mut i64 {
        match class {
            Class::Quick => &mut self.quick,
            Class::Long => &mut self.long,
        }
    }

    /// The classes with room for another run.
    fn open(&mut self, limits: Limits) -> Vec<Class> {
        Class::ALL
            .into_iter()
            .filter(|class| *self.of(*class) < limits.in_flight)
            .collect()
    }
}

/// How many of the jobs' runs, deliveries, update runs and application runs
/// await a report, in each class and on each device that has any.
async fn in_flight(state: &AppState, now: i64) -> db::Result<InFlight> {
    let database = &state.database;
    let mut in_flight = InFlight::default();
    let runs: Vec<(String, i64)> = database
        .fetch_all(
            &Query::select()
                .column(ScriptRuns::DeviceId)
                .expr(Expr::cust("CAST(COUNT(*) AS BIGINT)"))
                .from(ScriptRuns::Table)
                .and_where(awaiting_run(now))
                .group_by_col(ScriptRuns::DeviceId)
                .to_owned(),
        )
        .await?;
    let deliveries: Vec<(String, i64)> = database
        .fetch_all(
            &Query::select()
                .column(FileDeliveries::DeviceId)
                .expr(Expr::cust("CAST(COUNT(*) AS BIGINT)"))
                .from(FileDeliveries::Table)
                .and_where(awaiting_delivery(now))
                .group_by_col(FileDeliveries::DeviceId)
                .to_owned(),
        )
        .await?;
    // Scans are quick and installs long, so by kind.
    let updates: Vec<(String, String, i64)> = database
        .fetch_all(
            &Query::select()
                .columns([UpdateRuns::DeviceId, UpdateRuns::Kind])
                .expr(Expr::cust("CAST(COUNT(*) AS BIGINT)"))
                .from(UpdateRuns::Table)
                .and_where(awaiting_update_run(now))
                .group_by_col(UpdateRuns::DeviceId)
                .group_by_col(UpdateRuns::Kind)
                .to_owned(),
        )
        .await?;
    let applications = crate::applications::runs::awaiting(&mut &state.database, now).await?;
    let quick = runs
        .into_iter()
        .chain(deliveries)
        .map(|row| (row, Class::Quick));
    let updates = updates.into_iter().map(|(device_id, kind, count)| {
        let class = if kind == UpdateKind::Install.as_str() {
            Class::Long
        } else {
            Class::Quick
        };
        ((device_id, count), class)
    });
    let applications = applications.into_iter().map(|row| (row, Class::Long));
    for ((device_id, count), class) in quick.chain(updates).chain(applications) {
        *in_flight.of(class) += count;
        *in_flight.per_device.entry(device_id).or_default() += count;
    }
    Ok(in_flight)
}

/// A queued device's part of a job, as a pass takes it.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct QueuedRow {
    pub job_id: String,
    pub device_id: String,
}

/// What the dispatcher needs of a job.
#[derive(Debug, Clone, sqlx::FromRow)]
struct JobRow {
    id: String,
    kind: String,
    item_id: String,
    item_name: String,
    language: Option<String>,
    body: Option<String>,
    timeout_seconds: Option<i64>,
    run_as: Option<String>,
    parameters_encrypted: Option<Vec<u8>>,
    destination: Option<String>,
    update_categories: Option<String>,
    reboot: Option<String>,
    reboot_delay_minutes: Option<i64>,
    reboot_postpones: i64,
    reboot_postpone_minutes: i64,
    approval_days: i64,
    security_approval_days: i64,
    target: String,
    offline: String,
    expires_at: i64,
    requested_by_user_id: String,
    api_token_id: Option<String>,
    policy_id: Option<String>,
    policy_name: Option<String>,
    scheduled: bool,
    maintenance_during_install: bool,
    created_at: i64,
}

impl JobRow {
    fn starter(&self, kind: Kind) -> Starter<'_> {
        Starter {
            user_id: &self.requested_by_user_id,
            api_token_id: self.api_token_id.as_deref(),
            policy: self.policy_id.is_some(),
            kind,
            maintenance: self.maintenance_during_install,
            // A policy's owner needs `automation.manage` instead.
            wide: self.policy_id.is_none()
                && TargetKind::parse(&self.target).is_none_or(TargetKind::is_wide),
        }
    }
}

/// The columns of [`JobRow`].
const JOB_COLUMNS: [Jobs; 27] = [
    Jobs::Id,
    Jobs::Kind,
    Jobs::ItemId,
    Jobs::ItemName,
    Jobs::Language,
    Jobs::Body,
    Jobs::TimeoutSeconds,
    Jobs::RunAs,
    Jobs::ParametersEncrypted,
    Jobs::Destination,
    Jobs::UpdateCategories,
    Jobs::Reboot,
    Jobs::RebootDelayMinutes,
    Jobs::RebootPostpones,
    Jobs::RebootPostponeMinutes,
    Jobs::ApprovalDays,
    Jobs::SecurityApprovalDays,
    Jobs::Target,
    Jobs::Offline,
    Jobs::ExpiresAt,
    Jobs::RequestedByUserId,
    Jobs::ApiTokenId,
    Jobs::PolicyId,
    Jobs::PolicyName,
    Jobs::Scheduled,
    Jobs::MaintenanceDuringInstall,
    Jobs::CreatedAt,
];

/// Bound values one statement carries at most, well under what either
/// database takes.
const MAX_VALUES: usize = 30_000;
/// Jobs one statement reads the next parts of.
const JOBS_PER_READ: usize = 100;

/// The devices the pass treats as at their limit: those with
/// [`MAX_PER_DEVICE`] runs in flight. Each has that many of the runs in
/// flight, so the list stays under half the ceilings together.
fn at_limit(per_device: &HashMap<String, i64>) -> Vec<String> {
    let mut at_limit = per_device
        .iter()
        .filter(|(_, count)| **count >= MAX_PER_DEVICE)
        .map(|(device_id, _)| device_id.clone())
        .collect::<Vec<_>>();
    at_limit.sort();
    at_limit
}

/// The job device's pending update install, or its pending application
/// run: `busy`, narrowed to the device of the part it is evaluated for, so
/// each part costs a lookup of its own device.
fn on_the_part(mut busy: sea_query::SelectStatement, device: Expr) -> Expr {
    busy.and_where(device.equals((JobDevices::Table, JobDevices::DeviceId)));
    Expr::exists(busy)
}

/// The SQL that is true of a queued part that could start now, as far as
/// the database can tell before the pass starts anything: the device isn't
/// at its limit, and isn't running what the job's kind waits for (an update
/// install for an install job, an application run for an application job).
/// `kind` is the job's, or `None` for the kind of the job row the part is
/// read beside. [`start`] checks the last two again. Wakes are started
/// apart, by [`wake_queued`].
fn startable(at_limit: &[String], kind: Option<Kind>) -> Cond {
    let mut free = Cond::all();
    if !at_limit.is_empty() {
        free = free.add(
            Expr::col((JobDevices::Table, JobDevices::DeviceId))
                .is_not_in(at_limit.iter().cloned()),
        );
    }
    let waits = |kinds: &[Kind], busy: Expr| match kind {
        Some(kind) if kinds.contains(&kind) => Some(busy.not()),
        Some(_) => None,
        None => Some(
            Expr::col((Jobs::Table, Jobs::Kind))
                .is_not_in(kinds.iter().map(|kind| kind.as_str()))
                .or(busy.not()),
        ),
    };
    let installing = on_the_part(
        update_runs::pending_devices(UpdateKind::Install),
        Expr::col((UpdateRuns::Table, UpdateRuns::DeviceId)),
    );
    let applications = on_the_part(
        crate::applications::busy_devices(),
        Expr::col((ApplicationRuns::Table, ApplicationRuns::DeviceId)),
    );
    for condition in [
        waits(&[Kind::UpdateInstall], installing),
        waits(
            &[Kind::AppInstall, Kind::AppUpdate, Kind::AppUninstall],
            applications,
        ),
    ]
    .into_iter()
    .flatten()
    {
        free = free.add(condition);
    }
    free
}

/// The unfinished jobs of `kinds` that have a queued part that could start
/// while the devices of `at_limit` are at their limit, oldest first: few,
/// each found by a lookup of its queued devices that stops at the first
/// that could start.
pub fn ready_jobs(kinds: &[Kind], at_limit: &[String]) -> sea_query::SelectStatement {
    Query::select()
        .columns(JOB_COLUMNS.map(|column| (Jobs::Table, column)))
        .from(Jobs::Table)
        .and_where(Expr::col((Jobs::Table, Jobs::FinishedAt)).is_null())
        .and_where(jobs::created())
        .and_where(
            Expr::col((Jobs::Table, Jobs::Kind)).is_in(kinds.iter().map(|kind| kind.as_str())),
        )
        // The first such device, by a lookup of the job's own devices: a
        // limited subquery can't be turned into a join that reads every queued
        // device of every job, as PostgreSQL does with EXISTS.
        .and_where(
            Expr::expr(
                Query::select()
                    .column((JobDevices::Table, JobDevices::DeviceId))
                    .from(JobDevices::Table)
                    .and_where(
                        Expr::col((JobDevices::Table, JobDevices::JobId))
                            .equals((Jobs::Table, Jobs::Id)),
                    )
                    .and_where(
                        Expr::col((JobDevices::Table, JobDevices::State))
                            .eq(DeviceState::Queued.as_str()),
                    )
                    .cond_where(startable(at_limit, None))
                    .limit(1)
                    .to_owned(),
            )
            .is_not_null(),
        )
        .order_by((Jobs::Table, Jobs::CreatedAt), Order::Asc)
        .order_by((Jobs::Table, Jobs::Id), Order::Asc)
        .to_owned()
}

/// The first `limit` queued parts of the job `job_id` of `kind` that could
/// start, by device ID: a read of the job's queued devices in
/// `idx_job_devices_job`'s order that passes over those that can't start,
/// so they don't hold up the ones after them.
pub fn next_parts(
    job_id: &str,
    kind: Kind,
    at_limit: &[String],
    limit: u64,
) -> sea_query::SelectStatement {
    Query::select()
        .columns([
            (JobDevices::Table, JobDevices::JobId),
            (JobDevices::Table, JobDevices::DeviceId),
        ])
        .from(JobDevices::Table)
        .and_where(Expr::col((JobDevices::Table, JobDevices::JobId)).eq(job_id))
        .and_where(
            Expr::col((JobDevices::Table, JobDevices::State)).eq(DeviceState::Queued.as_str()),
        )
        .cond_where(startable(at_limit, Some(kind)))
        .order_by((JobDevices::Table, JobDevices::DeviceId), Order::Asc)
        .limit(limit)
        .to_owned()
}

/// The next parts of each of `jobs`, `limit` of each at most, by device ID:
/// one statement reads up to [`JOBS_PER_READ`] jobs' parts, each job's by
/// its own limited read, as many as the bound values allow.
async fn next_parts_of(
    state: &AppState,
    jobs: &[&JobRow],
    at_limit: &[String],
    limit: u64,
) -> db::Result<HashMap<String, Vec<String>>> {
    let per_read = (MAX_VALUES / (at_limit.len() + 8)).clamp(1, JOBS_PER_READ);
    let mut parts: HashMap<String, Vec<String>> = HashMap::new();
    if limit == 0 {
        return Ok(parts);
    }
    for chunk in jobs.chunks(per_read) {
        let mut reads = chunk.iter().filter_map(|job| {
            let kind = Kind::parse(&job.kind)?;
            // Each read keeps its own order and limit inside a union.
            Some(
                Query::select()
                    .columns([JobDevices::JobId, JobDevices::DeviceId])
                    .from_subquery(next_parts(&job.id, kind, at_limit, limit), "part")
                    .to_owned(),
            )
        });
        let Some(mut select) = reads.next() else {
            continue;
        };
        select.unions(reads.map(|read| (UnionType::All, read)));
        let rows: Vec<QueuedRow> = state.database.fetch_all(&select).await?;
        for row in rows {
            parts.entry(row.job_id).or_default().push(row.device_id);
        }
    }
    // A union's rows come in no particular order.
    for devices in parts.values_mut() {
        devices.sort();
    }
    Ok(parts)
}

/// The queued parts a pass may start, at most `page`, in the order it
/// takes them: the jobs in turn, one device of each per round, and in each
/// round the jobs with fewer parts left to start first, then the older.
/// Within a job, devices go by ID. So a small job isn't left behind a large
/// one, even when one slot frees at a time. Only parts that could start are
/// read, so those that can't don't keep the ones queued after them from
/// being read. A pass reads the jobs with such parts, then each one's first
/// parts by an index read limited to a page: never more of a job than a
/// pass could take, however many devices it has. Jobs with more than a page
/// left are equals in each round, the older first.
async fn queued(
    state: &AppState,
    per_device: &HashMap<String, i64>,
    open: &[Class],
    page: u64,
) -> db::Result<(Vec<QueuedRow>, HashMap<String, JobRow>)> {
    let at_limit = at_limit(per_device);
    let kinds = open
        .iter()
        .flat_map(|class| class.kinds())
        .copied()
        .collect::<Vec<_>>();
    let jobs: Vec<JobRow> = state
        .database
        .fetch_all(&ready_jobs(&kinds, &at_limit))
        .await?;
    if jobs.is_empty() {
        return Ok((Vec::new(), HashMap::new()));
    }
    // One past a page tells a job with more left than a pass takes from one
    // with exactly a page.
    let mut parts =
        next_parts_of(state, &jobs.iter().collect::<Vec<_>>(), &at_limit, page + 1).await?;
    let mut turns = jobs
        .iter()
        .filter_map(|job| Some((job, parts.remove(&job.id)?)))
        .collect::<Vec<_>>();
    turns.sort_by(|(job, left), (other, other_left)| {
        left.len()
            .cmp(&other_left.len())
            .then(job.created_at.cmp(&other.created_at))
            .then(job.id.cmp(&other.id))
    });
    let page = usize::try_from(page).unwrap_or(usize::MAX);
    let mut queued = Vec::new();
    'rounds: for round in 0..page {
        let mut any = false;
        for (job, devices) in &turns {
            let Some(device_id) = devices.get(round) else {
                continue;
            };
            any = true;
            queued.push(QueuedRow {
                job_id: job.id.clone(),
                device_id: device_id.clone(),
            });
            if queued.len() >= page {
                break 'rounds;
            }
        }
        if !any {
            break;
        }
    }
    let jobs = jobs.into_iter().map(|job| (job.id.clone(), job)).collect();
    Ok((queued, jobs))
}

/// The parts the next pass would start, in the order it would take them,
/// within the limits for the Agents connected now; wakes aside. It starts
/// nothing: tests measure what the read costs with it.
pub async fn next_batch(state: &AppState, now: i64) -> db::Result<Vec<QueuedRow>> {
    let limits = limits(state.agents.count());
    let mut in_flight = in_flight(state, now).await?;
    let open = in_flight.open(limits);
    if open.is_empty() {
        return Ok(Vec::new());
    }
    Ok(queued(state, &in_flight.per_device, &open, limits.page())
        .await?
        .0)
}

/// Starts queued devices' runs and deliveries within the limits for the
/// Agents connected now, and wakes queued wake jobs' devices. Returns
/// whether another pass straight away could start more: it stopped at the
/// batch with devices of a class with room left, or more queued devices
/// may be ready than it read. A class at its ceiling isn't a reason: its
/// devices start once its runs report, which wakes the engine. Nor are
/// devices that can't start yet, for the same reason.
pub async fn dispatch(state: &AppState, now: i64) -> anyhow::Result<bool> {
    let limits = limits(state.agents.count());
    let more_wakes = wake_queued(state, limits.batch, now).await?;
    let mut in_flight = in_flight(state, now).await?;
    let open = in_flight.open(limits);
    if open.is_empty() {
        return Ok(more_wakes);
    }
    let (queued, jobs) = queued(state, &in_flight.per_device, &open, limits.page()).await?;
    if queued.is_empty() {
        return Ok(more_wakes);
    }
    let mut started = 0;
    let mut stopped = false;
    for row in &queued {
        let Some(job) = jobs.get(&row.job_id) else {
            continue;
        };
        let Some(class) = Kind::parse(&job.kind).and_then(Class::of) else {
            continue;
        };
        // It filled in this pass: the rest of the class waits for a report.
        if *in_flight.of(class) >= limits.in_flight {
            continue;
        }
        if started >= limits.batch {
            stopped = true;
            break;
        }
        // It reached its limit earlier in this pass.
        let busy = in_flight
            .per_device
            .entry(row.device_id.clone())
            .or_default();
        if *busy >= MAX_PER_DEVICE {
            continue;
        }
        // Its counts may change below.
        state.automation.recount(&job.id);
        match start(state, job, &row.device_id, now).await {
            Ok(began) => {
                state
                    .automation
                    .starts_settled(&job.id, std::slice::from_ref(&row.device_id));
                if began {
                    started += 1;
                    *busy += 1;
                    *in_flight.of(class) += 1;
                }
            }
            // The database is away for every part alike.
            Err(error) if database_away(&error) => return Err(error),
            Err(error) => start_failed(state, job, &row.device_id, &error, now).await?,
        }
    }
    // Devices that reached their limit in this pass are left out of the next
    // one, so a full page may have more behind it that can start.
    let more_behind = queued.len() as u64 >= limits.page() && !in_flight.open(limits).is_empty();
    Ok(more_wakes || stopped || more_behind)
}

/// Wakes the devices of queued wake jobs, at most `batch`, oldest job
/// first, whatever the other jobs hold: a wake holds no run. Reads the wake
/// jobs with queued devices, then as many of each one's devices as the
/// batch has room for, by device ID. Returns whether more may be queued.
async fn wake_queued(state: &AppState, batch: u64, now: i64) -> anyhow::Result<bool> {
    let jobs: Vec<JobRow> = state
        .database
        .fetch_all(&ready_jobs(&[Kind::Wake], &[]))
        .await?;
    let mut queued = 0;
    for chunk in jobs.chunks(JOBS_PER_READ) {
        let left = batch.saturating_sub(queued);
        if left == 0 {
            break;
        }
        let chunk = chunk.iter().collect::<Vec<_>>();
        let parts = next_parts_of(state, &chunk, &[], left).await?;
        for job in chunk {
            let Some(devices) = parts.get(&job.id) else {
                continue;
            };
            let room = usize::try_from(batch.saturating_sub(queued)).unwrap_or(usize::MAX);
            let devices = &devices[..devices.len().min(room)];
            if devices.is_empty() {
                break;
            }
            queued += devices.len() as u64;
            state.automation.recount(&job.id);
            start_wakes(state, job, devices, now).await?;
        }
    }
    Ok(queued >= batch)
}

/// Whether the error is the database not answering, rather than something
/// wrong with what was asked of it.
fn database_away(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<sqlx::Error>(),
        Some(sqlx::Error::PoolTimedOut | sqlx::Error::PoolClosed | sqlx::Error::Io(_))
    )
}

/// How long queued devices whose start fails with an error, or whose wake
/// requests can't be recorded, are tried again, on each pass, before they
/// fail.
pub const START_RETRY_MS: i64 = MINUTE_MS;
const UNSTARTED: &str = "MeshRMM couldn't start it on the device; the server's log says why";

/// Why a part can't start, however often it is tried.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct Unstartable(String);

/// Notes that the job couldn't start on the queued device. It stays queued
/// and is tried again on the next passes, and fails once it has failed for
/// [`START_RETRY_MS`], or at once if trying again can't help.
async fn start_failed(
    state: &AppState,
    job: &JobRow,
    device_id: &str,
    error: &anyhow::Error,
    now: i64,
) -> db::Result<()> {
    tracing::warn!(
        job_id = job.id,
        device_id,
        error = format!("{error:#}"),
        "could not start a job on a device"
    );
    let device = [device_id.to_owned()];
    let detail = match error.downcast_ref::<Unstartable>() {
        Some(Unstartable(reason)) => reason.as_str(),
        None => {
            let failed = state
                .automation
                .starts_failed(&job.id, &device, now, START_RETRY_MS);
            if failed.is_empty() {
                return Ok(());
            }
            UNSTARTED
        }
    };
    fail_parts(state, job, &device, detail, now).await?;
    state.automation.starts_settled(&job.id, &device);
    Ok(())
}

const WAKE_UNRECORDED: &str =
    "MeshRMM couldn't record the device's wake request, so it wasn't woken";

/// Wakes a wake job's queued devices that are still offline, skips those
/// that came online meanwhile and misses those deleted. If the wake requests
/// can't be recorded, nothing is: the devices stay queued and are tried
/// again on the next passes, and fail once they have failed for
/// [`START_RETRY_MS`].
async fn start_wakes(
    state: &AppState,
    job: &JobRow,
    devices: &[String],
    now: i64,
) -> anyhow::Result<()> {
    let Err(error) = try_wakes(state, job, devices, now).await else {
        state.automation.starts_settled(&job.id, devices);
        return Ok(());
    };
    tracing::warn!(
        job_id = job.id,
        error = format!("{error:#}"),
        "could not record a wake job's wake requests"
    );
    let failed = state
        .automation
        .starts_failed(&job.id, devices, now, START_RETRY_MS);
    if failed.is_empty() {
        return Ok(());
    }
    fail_parts(state, job, &failed, WAKE_UNRECORDED, now).await?;
    state.automation.starts_settled(&job.id, &failed);
    Ok(())
}

/// Starts the wakes of a wake job's queued devices, and skips or misses
/// those it can't wake, in one transaction with their wake requests: all of
/// it is recorded, or none.
async fn try_wakes(
    state: &AppState,
    job: &JobRow,
    devices: &[String],
    now: i64,
) -> anyhow::Result<()> {
    let asleep = devices
        .iter()
        .filter(|device_id| !state.agents.is_connected(device_id))
        .cloned()
        .collect::<Vec<_>>();
    // Read before the transaction: on SQLite it holds the one writer.
    let planned = crate::wake::plan_wakes(state, &asleep).await?;
    let starter = job.starter(Kind::Wake);
    let reached = authority::reached(state, starter, now).await?;
    let mut claimed = Vec::new();
    let mut transaction = state.database.begin().await?;
    let companies = authority::companies(&mut transaction, &job.id, devices).await?;
    for device_id in devices {
        let in_maintenance = job
            .scheduled
            .then(|| {
                state
                    .maintenance_windows
                    .skip_reason(device_id, Kind::Wake, now)
            })
            .flatten();
        let refused = match (&reached, companies.get(device_id)) {
            (Err(reason), _) => Some(reason.clone()),
            (Ok(within), Some(company)) => company.refused(&starter, within),
            (Ok(_), None) => Some(DELETED.to_owned()),
        };
        let (next, detail) = if let Some(reason) = refused.as_deref() {
            (DeviceState::Missed, Some(reason))
        } else if let Some(reason) = in_maintenance.as_deref() {
            (DeviceState::Skipped, Some(reason))
        } else if !asleep.contains(device_id) {
            (DeviceState::Skipped, Some("The device is online already"))
        } else if !planned.covers(device_id) {
            (DeviceState::Missed, Some(DELETED))
        } else {
            (DeviceState::Started, None)
        };
        let started = next == DeviceState::Started;
        let updated = transaction
            .execute(
                &Query::update()
                    .table(JobDevices::Table)
                    .value(JobDevices::State, next.as_str())
                    .value(JobDevices::Detail, detail)
                    // Its wake request, recorded next, writes how it stands.
                    .value(
                        JobDevices::Result,
                        started.then_some(Outcome::NoResult.as_str()),
                    )
                    .value(JobDevices::UpdatedAt, now)
                    .and_where(Expr::col(JobDevices::JobId).eq(job.id.as_str()))
                    .and_where(Expr::col(JobDevices::DeviceId).eq(device_id.as_str()))
                    .and_where(Expr::col(JobDevices::State).eq(DeviceState::Queued.as_str()))
                    .to_owned(),
            )
            .await?;
        if updated == 1 && started {
            claimed.push(device_id.clone());
        }
    }
    let recorded = crate::wake::record(
        &mut transaction,
        &planned,
        &claimed,
        crate::wake::Requester {
            user_id: &job.requested_by_user_id,
            job_id: Some(&job.id),
            actor: None,
        },
        crate::time::now_ms(),
    )
    .await?;
    transaction.commit().await?;
    crate::wake::send(state, recorded).await;
    Ok(())
}

/// Fails the job's parts on those of `devices` still queued: they are
/// started with a result of their own, and hold no run or wake request.
async fn fail_parts(
    state: &AppState,
    job: &JobRow,
    devices: &[String],
    detail: &str,
    now: i64,
) -> db::Result<()> {
    for chunk in devices.chunks(QUEUE_CHUNK) {
        state
            .database
            .execute(
                &Query::update()
                    .table(JobDevices::Table)
                    .value(JobDevices::State, DeviceState::Started.as_str())
                    .value(JobDevices::Detail, detail)
                    .value(JobDevices::Result, Outcome::Failed.as_str())
                    .value(JobDevices::UpdatedAt, now)
                    .and_where(Expr::col(JobDevices::JobId).eq(job.id.as_str()))
                    .and_where(Expr::col(JobDevices::DeviceId).is_in(chunk.iter().cloned()))
                    .and_where(Expr::col(JobDevices::State).eq(DeviceState::Queued.as_str()))
                    .to_owned(),
            )
            .await?;
    }
    Ok(())
}

/// A stored job this version can't read, which nothing but an edited
/// database makes.
fn invalid_job() -> anyhow::Error {
    Unstartable("The stored job is invalid".to_owned()).into()
}

/// Ends the job's part on a queued device without starting it: `next` is
/// skipped or missed, for `reason`.
async fn leave_out(
    executor: &mut impl Executor,
    job: &JobRow,
    device_id: &str,
    next: DeviceState,
    reason: &str,
    now: i64,
) -> db::Result<()> {
    executor
        .execute(
            &Query::update()
                .table(JobDevices::Table)
                .value(JobDevices::State, next.as_str())
                .value(JobDevices::Detail, reason)
                .value(JobDevices::UpdatedAt, now)
                .and_where(Expr::col(JobDevices::JobId).eq(job.id.as_str()))
                .and_where(Expr::col(JobDevices::DeviceId).eq(device_id))
                .and_where(Expr::col(JobDevices::State).eq(DeviceState::Queued.as_str()))
                .to_owned(),
        )
        .await?;
    Ok(())
}

/// Starts the job on a queued device: holds a place in its Agent's backlog,
/// records the run or delivery and hands it to the Agent in that place. A
/// device that went offline waits again, or is missed. One whose backlog is
/// full is online but behind: it stays queued, with nothing written, and is
/// tried again on the next pass. Its Agent catches up, or its socket stops
/// taking messages and the connection ends, after which it is offline.
/// One the job may no longer start on is missed ([`authority`]).
/// Returns whether it started.
async fn start(state: &AppState, job: &JobRow, device_id: &str, now: i64) -> anyhow::Result<bool> {
    let Some(kind) = Kind::parse(&job.kind) else {
        return Err(invalid_job());
    };
    // A scheduled run that reaches a device in maintenance skips it: one
    // that entered maintenance since the job was planned, or a waiting
    // device that connected during its window.
    if job.scheduled
        && let Some(reason) = state.maintenance_windows.skip_reason(device_id, kind, now)
    {
        let mut database = &state.database;
        leave_out(
            &mut database,
            job,
            device_id,
            DeviceState::Skipped,
            &reason,
            now,
        )
        .await?;
        return Ok(false);
    }
    let place = match state.agents.reserve(device_id) {
        Ok(place) => place,
        Err(Unsent::Full) => return Ok(false),
        Err(Unsent::Offline) => {
            unqueue(
                &mut &state.database,
                job,
                device_id,
                DeviceState::Queued,
                now,
            )
            .await?;
            return Ok(false);
        }
    };
    // A device installs one thing at a time; this waits for the install it
    // is running.
    if kind == Kind::UpdateInstall
        && update_runs::pending(&mut &state.database, device_id, UpdateKind::Install)
            .await?
            .is_some()
    {
        return Ok(false);
    }
    if kind.is_application() && crate::applications::busy(&mut &state.database, device_id).await? {
        return Ok(false);
    }
    let holds = if kind == Kind::UpdateInstall {
        update_rules::holds(
            &mut &state.database,
            device_id,
            update_runs::stored_wait(job.approval_days, job.security_approval_days),
            false,
            now,
        )
        .await?
    } else {
        UpdateHolds::default()
    };
    let starter = job.starter(kind);
    let within = match authority::reached(state, starter, now).await? {
        Ok(within) => within,
        Err(reason) => {
            let mut database = &state.database;
            leave_out(
                &mut database,
                job,
                device_id,
                DeviceState::Missed,
                &reason,
                now,
            )
            .await?;
            return Ok(false);
        }
    };
    let id = new_id();
    let mut transaction = state.database.begin().await?;
    // Before anything is read for the device, such as its company's secrets.
    let companies =
        authority::companies(&mut transaction, &job.id, &[device_id.to_owned()]).await?;
    let refused = match companies.get(device_id) {
        Some(company) => company.refused(&starter, &within),
        None => Some(DELETED.to_owned()),
    };
    if let Some(reason) = refused {
        leave_out(
            &mut transaction,
            job,
            device_id,
            DeviceState::Missed,
            &reason,
            now,
        )
        .await?;
        transaction.commit().await?;
        return Ok(false);
    }
    let command = match kind {
        Kind::Script => {
            let (Some(language), Some(body), Some(timeout_seconds), Some(run_as)) = (
                job.language.as_deref().and_then(ScriptLanguage::parse),
                &job.body,
                job.timeout_seconds,
                job.run_as.as_deref().and_then(RunAs::parse),
            ) else {
                return Err(invalid_job());
            };
            let parameters = crate::script_parameters::open_job_values(
                &state.instance_key,
                &job.id,
                job.parameters_encrypted.as_deref(),
            )
            .map_err(|error| {
                tracing::error!(job_id = job.id, %error, "a script job's parameters don't decrypt");
                Unstartable("The script's parameters can't be decrypted".to_owned())
            })?;
            toolbox::insert_run(
                &mut transaction,
                NewRun {
                    id: &id,
                    device_id,
                    script_id: &job.item_id,
                    script_name: &job.item_name,
                    language,
                    requested_by_user_id: &job.requested_by_user_id,
                    source: Source::Job,
                    run_as,
                    timeout_seconds,
                    job_id: Some(&job.id),
                    device_user: None,
                    created_at: now,
                },
            )
            .await?;
            Some(AgentCommand::RunScript {
                run: ScriptRunRequest {
                    run_id: id.clone(),
                    language,
                    body: body.clone(),
                    run_as,
                    timeout_seconds: u32::try_from(timeout_seconds)?,
                    fields: crate::custom_fields::script_fields(
                        &mut transaction,
                        &state.instance_key,
                        device_id,
                    )
                    .await
                    .map_err(|error| match error {
                        FieldsError::Unreadable(field) => {
                            anyhow::Error::from(Unstartable(format!(
                                "The secret custom field \u{201c}{field}\u{201d} can't be decrypted"
                            )))
                        }
                        error @ FieldsError::Failed(_) => error.into(),
                    })?,
                    parameters,
                    device: crate::script_parameters::script_device(&mut transaction, device_id)
                        .await?,
                    self_service: None,
                },
            })
        }
        Kind::File => {
            let Some(destination) = job
                .destination
                .as_deref()
                .and_then(FileDeliveryDestination::parse)
            else {
                return Err(invalid_job());
            };
            let file = toolbox::file_by_id(&mut transaction, &job.item_id).await?;
            toolbox::insert_delivery(
                &mut transaction,
                NewDelivery {
                    id: &id,
                    device_id,
                    file_id: &job.item_id,
                    file_name: file.as_ref().map_or(&job.item_name, |file| &file.name),
                    size_bytes: file.as_ref().map_or(0, |file| file.size_bytes),
                    requested_by_user_id: &job.requested_by_user_id,
                    destination,
                    job_id: Some(&job.id),
                    created_at: now,
                },
            )
            .await?;
            match file {
                Some(file) => Some(AgentCommand::DeliverFile {
                    delivery: FileDeliveryRequest {
                        delivery_id: id.clone(),
                        file_name: file.name.clone(),
                        size_bytes: file.size_bytes(),
                        sha256: file.sha256.clone(),
                        destination,
                    },
                }),
                None => {
                    transaction
                        .execute(
                            &Query::update()
                                .table(FileDeliveries::Table)
                                .value(FileDeliveries::Status, "failed")
                                .value(FileDeliveries::Error, FILE_GONE)
                                .value(FileDeliveries::CompletedAt, now)
                                .and_where(Expr::col(FileDeliveries::Id).eq(id.as_str()))
                                .to_owned(),
                        )
                        .await?;
                    None
                }
            }
        }
        Kind::UpdateScan | Kind::UpdateInstall => {
            let (update_kind, install) = if kind == Kind::UpdateInstall {
                let Some(reboot) = job.reboot.as_deref().and_then(RebootBehavior::parse) else {
                    return Err(invalid_job());
                };
                (
                    UpdateKind::Install,
                    Some(Install {
                        update_ids: Vec::new(),
                        categories: Install::parse_categories(job.update_categories.as_deref()),
                        reboot,
                        reboot_delay_minutes: u32::try_from(job.reboot_delay_minutes.unwrap_or(5))
                            .unwrap_or(5),
                        postpone: update_runs::stored_postpone(
                            job.reboot_postpones,
                            job.reboot_postpone_minutes,
                        ),
                        holds,
                    }),
                )
            } else {
                (UpdateKind::Scan, None)
            };
            update_runs::insert(
                &mut transaction,
                &update_runs::NewRun {
                    id: &id,
                    device_id,
                    kind: update_kind,
                    requested_by_user_id: &job.requested_by_user_id,
                    policy_name: job.policy_name.as_deref(),
                    job_id: Some(&job.id),
                    install: install.as_ref(),
                    created_at: now,
                },
            )
            .await?;
            if install.is_some() && job.maintenance_during_install {
                install_window(&mut transaction, job, device_id, &id, now).await?;
            }
            Some(update_runs::command(&id, update_kind, install.as_ref()))
        }
        // Started together by `start_wakes`.
        Kind::Wake => return Ok(false),
        Kind::AppInstall | Kind::AppUpdate | Kind::AppUninstall => {
            let started = crate::applications::start_job_run(
                &mut transaction,
                &crate::applications::Start {
                    run_id: &id,
                    device_id,
                    requested_by_user_id: &job.requested_by_user_id,
                    policy_name: job.policy_name.as_deref(),
                    job_id: Some(&job.id),
                    asked: None,
                    now,
                },
            )
            .await;
            match started {
                Ok(crate::applications::JobStart::Run(command)) => command.map(|command| *command),
                // Nothing in it is for the device: skipped, not failed.
                Ok(crate::applications::JobStart::Skip(reason)) => {
                    leave_out(
                        &mut transaction,
                        job,
                        device_id,
                        DeviceState::Skipped,
                        &reason,
                        now,
                    )
                    .await?;
                    transaction.commit().await?;
                    // Skipped, not started: the device is free for the next job.
                    return Ok(false);
                }
                // A run started on the device since `busy` looked; the
                // device's part waits for it.
                Err(error) if crate::applications::runs::is_already_pending(&error) => {
                    transaction.rollback().await?;
                    return Ok(false);
                }
                Err(error) => return Err(error.into()),
            }
        }
    };
    let claimed = jobs::claim(
        &mut transaction,
        &job.id,
        device_id,
        RunTable::of(kind),
        &id,
        now,
    )
    .await?;
    if !claimed {
        // Cancelled meanwhile.
        transaction.rollback().await?;
        return Ok(false);
    }
    transaction.commit().await?;
    if kind == Kind::UpdateInstall && job.maintenance_during_install {
        crate::maintenance_windows::changed(state, &[device_id.to_owned()], now).await;
    }
    let Some(command) = command else {
        return Ok(true);
    };
    if place.send(command) {
        if matches!(kind, Kind::UpdateScan | Kind::UpdateInstall) {
            crate::updates::publish_run(state, &id).await;
            crate::updates::publish_device(state, device_id).await;
        }
        return Ok(true);
    }
    // The Agent went away before it got it: the run never existed.
    let mut transaction = state.database.begin().await?;
    match kind {
        Kind::Script => {
            transaction
                .execute(
                    &Query::delete()
                        .from_table(ScriptRuns::Table)
                        .and_where(Expr::col(ScriptRuns::Id).eq(id.as_str()))
                        .and_where(Expr::col(ScriptRuns::Status).eq("pending"))
                        .to_owned(),
                )
                .await?;
        }
        Kind::File => {
            transaction
                .execute(
                    &Query::delete()
                        .from_table(FileDeliveries::Table)
                        .and_where(Expr::col(FileDeliveries::Id).eq(id.as_str()))
                        .and_where(Expr::col(FileDeliveries::Status).eq("pending"))
                        .to_owned(),
                )
                .await?;
        }
        Kind::UpdateScan | Kind::UpdateInstall => {
            update_runs::discard(&mut transaction, &id).await?;
            if job.maintenance_during_install {
                crate::maintenance_windows::store::delete_for_install(&mut transaction, &id)
                    .await?;
            }
        }
        Kind::AppInstall | Kind::AppUpdate | Kind::AppUninstall => {
            crate::applications::runs::discard(&mut transaction, &id).await?;
        }
        Kind::Wake => {}
    }
    unqueue(&mut transaction, job, device_id, DeviceState::Started, now).await?;
    transaction.commit().await?;
    if kind == Kind::UpdateInstall && job.maintenance_during_install {
        crate::maintenance_windows::changed(state, &[device_id.to_owned()], now).await;
    }
    Ok(false)
}

/// Puts the device in maintenance for the update install `run_id` it is
/// starting: from now until its report ends it, at most as long as the
/// server waits for that report. Set by the job's policy, or by the user
/// who started the job.
async fn install_window(
    transaction: &mut crate::db::Transaction,
    job: &JobRow,
    device_id: &str,
    run_id: &str,
    now: i64,
) -> db::Result<()> {
    use crate::maintenance_windows::{Automation, INSTALL_WINDOW_MS, store};
    let (created_by, reason) = match &job.policy_name {
        Some(name) => (
            format!("policy \u{201c}{name}\u{201d}"),
            format!("Installing updates for the policy \u{201c}{name}\u{201d}"),
        ),
        None => (
            crate::users::by_id(&mut *transaction, &job.requested_by_user_id)
                .await?
                .map_or_else(
                    || "A removed user".to_owned(),
                    |user| {
                        if user.display_name.trim().is_empty() {
                            user.email
                        } else {
                            user.display_name
                        }
                    },
                ),
            "Installing updates".to_owned(),
        ),
    };
    // The restart may be put off after the install finishes; each time the
    // Agent warns again, for at least its shortest warning.
    let warning = Ord::max(
        job.reboot_delay_minutes.unwrap_or(0),
        i64::from(MIN_RESTART_POSTPONE_MINUTES),
    );
    let postponed = job.reboot_postpones * (job.reboot_postpone_minutes + warning) * MINUTE_MS;
    let window = store::NewWindow {
        id: crate::users::new_id(),
        device_id,
        starts_at: now,
        ends_at: Some(now + INSTALL_WINDOW_MS + postponed),
        reason: &reason,
        automation: Automation::Skip,
        created_by_user_id: Some(&job.requested_by_user_id),
        created_by: &created_by,
        policy: job.policy_id.as_deref().zip(job.policy_name.as_deref()),
        update_run_id: Some(run_id),
    };
    store::insert(&mut *transaction, std::slice::from_ref(&window), now).await?;
    let actor = crate::audit::Actor {
        user_id: job
            .policy_id
            .is_none()
            .then(|| job.requested_by_user_id.clone()),
        label: created_by.clone(),
        ip: None,
        api_token: None,
    };
    crate::audit::record(
        &mut *transaction,
        &actor,
        "maintenance_window.start",
        crate::audit::Target::device(device_id),
        serde_json::json!({
            "window_id": window.id,
            "reason": reason,
            "starts_at": now,
            "ends_at": window.ends_at,
            "automation": Automation::Skip,
            "policy_id": job.policy_id,
            "job_id": job.id,
            "update_run_id": run_id,
        }),
    )
    .await
}

/// A device in state `from` turned out to be offline: it waits again, or is
/// missed.
async fn unqueue(
    executor: &mut impl Executor,
    job: &JobRow,
    device_id: &str,
    from: DeviceState,
    now: i64,
) -> db::Result<()> {
    let waits = Offline::parse(&job.offline) == Some(Offline::Wait) && job.expires_at > now;
    let (next, detail) = if waits {
        (DeviceState::Waiting, None)
    } else {
        (DeviceState::Missed, Some("The device was offline"))
    };
    executor
        .execute(
            &Query::update()
                .table(JobDevices::Table)
                .value(JobDevices::State, next.as_str())
                .value(JobDevices::Detail, detail)
                // Its run never existed, so neither did its result.
                .value(JobDevices::Result, Option::<&str>::None)
                .value(JobDevices::ReportBy, Option::<i64>::None)
                .value(JobDevices::UpdatedAt, now)
                .and_where(Expr::col(JobDevices::JobId).eq(job.id.as_str()))
                .and_where(Expr::col(JobDevices::DeviceId).eq(device_id))
                .and_where(Expr::col(JobDevices::State).eq(from.as_str()))
                .to_owned(),
        )
        .await?;
    Ok(())
}

/// Misses the device's queued and waiting parts of jobs, now it is deleted,
/// and takes it out of the policies that chose it. Returns the jobs whose
/// parts it missed.
/// Jobs still being created are covered too: their batches written before
/// the deletion hold the device, and those after leave it out.
pub async fn device_removed(
    executor: &mut impl Executor,
    device_id: &str,
    now: i64,
) -> db::Result<Vec<String>> {
    let unstarted = || {
        Expr::col(JobDevices::State)
            .is_in([DeviceState::Waiting.as_str(), DeviceState::Queued.as_str()])
    };
    let jobs: Vec<(String,)> = executor
        .fetch_all(
            &Query::select()
                .column(JobDevices::JobId)
                .from(JobDevices::Table)
                .and_where(Expr::col(JobDevices::DeviceId).eq(device_id))
                .and_where(unstarted())
                .to_owned(),
        )
        .await?;
    executor
        .execute(
            &Query::update()
                .table(JobDevices::Table)
                .value(JobDevices::State, DeviceState::Missed.as_str())
                .value(JobDevices::Detail, DELETED)
                .value(JobDevices::UpdatedAt, now)
                .and_where(Expr::col(JobDevices::DeviceId).eq(device_id))
                .and_where(unstarted())
                .to_owned(),
        )
        .await?;
    executor
        .execute(
            &Query::delete()
                .from_table(AutomationPolicyDevices::Table)
                .and_where(Expr::col(AutomationPolicyDevices::DeviceId).eq(device_id))
                .to_owned(),
        )
        .await?;
    Ok(jobs.into_iter().map(|(id,)| id).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_leave_room_on_each_device() {
        // An Agent refuses a ninth script; jobs leave room for runs by hand.
        const { assert!(MAX_PER_DEVICE < 8) };
        const { assert!(MAX_BATCH as i64 <= MIN_IN_FLIGHT) };
    }

    #[test]
    fn limits_grow_with_the_connected_agents() {
        let at = |connected| {
            let limits = limits(connected);
            (limits.batch, limits.in_flight)
        };
        // A small server works as it always has.
        assert_eq!(at(0), (25, 500));
        assert_eq!(at(100), (25, 500));
        assert_eq!(at(1_000), (25, 500));
        assert_eq!(at(2_600), (26, 650));
        assert_eq!(at(10_000), (100, 2_500));
        assert_eq!(at(100_000), (250, 5_000));
        assert_eq!(at(usize::MAX), (MAX_BATCH, MAX_IN_FLIGHT));
    }

    #[test]
    fn every_kind_but_a_wake_has_a_class() {
        for kind in [
            Kind::Script,
            Kind::File,
            Kind::UpdateScan,
            Kind::UpdateInstall,
            Kind::Wake,
            Kind::AppInstall,
            Kind::AppUpdate,
            Kind::AppUninstall,
        ] {
            match Class::of(kind) {
                Some(class) => assert!(class.kinds().contains(&kind), "{kind:?}"),
                None => assert_eq!(kind, Kind::Wake),
            }
        }
        assert_eq!(Class::of(Kind::Script), Some(Class::Quick));
        assert_eq!(Class::of(Kind::UpdateInstall), Some(Class::Long));
        assert_eq!(Class::of(Kind::AppUninstall), Some(Class::Long));
    }
}
