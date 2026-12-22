//! Operating system updates: what each device has pending, scans and
//! installs, and the history of installs. See docs/patch-management.md.
//!
//! Agents keep their own scan schedule. When one connects, the server tells
//! it the instance's scan interval and the last scan it received from the
//! device, and tells every connected Agent again when the interval changes;
//! the Agent scans an interval after its last scan (spread out at random),
//! soon after a restart a scan said was pending, and within the hour when
//! its last scan is too old. Users' **Scan now** and scan jobs ask for a scan
//! at once. A scan replaces the device's pending list, keeping when each
//! update was first seen, unless it lists the same updates as the stored
//! list: then only its status is written. Installs are update runs, asked
//! for by a user on one device or as a device's part of an install job; the
//! Agent reports progress and then each update's outcome, and scans again.
//!
//! Rules block updates or approve them early; every install carries those
//! that cover its device, and the Agent holds back what they block.
//!
//! An Agent says as it connects which runs it still has, and the others from
//! before are lost at once ([`activity_reported`]): the device restarted, or
//! never got them. The engine's task marks those of a device that stays away
//! as lost when their time is up.
pub mod rules;
pub mod runs;
pub mod store;

use std::time::Duration;

use meshrmm_protocol_types::{
    AgentCommand, LastUpdateScan, UpdateInstallResult, UpdateInstallStatus, UpdateScan,
    UpdateScanSchedule,
};
use serde::Serialize;
use tokio::sync::broadcast;

use self::{runs::Run, store::DeviceSummary};
use crate::{
    applications::runs::{INTERRUPTED, handed_over_before},
    db,
    http::AppState,
    realtime::{Serializations, Shared},
    time::{DAY_MS, MINUTE_MS, now_ms},
};

/// How often the engine looks for lost runs.
const INTERVAL: Duration = Duration::from_secs(60);
/// Changes a subscriber may fall behind by before it misses some.
const EVENT_BACKLOG: usize = 256;

/// What the website's event socket sends about updates, to users who may
/// see them.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UpdatesEvent {
    /// A device's update status, pending updates or runs changed.
    DeviceUpdates { device: Box<DeviceSummary> },
    /// A run was created, reported progress or finished.
    UpdateRun { run: Box<Run> },
}

#[derive(Debug, Clone)]
pub struct Engine {
    events: broadcast::Sender<Shared<UpdatesEvent>>,
    /// The JSON made of its events, once each for every event socket.
    serializations: Serializations,
}

impl Default for Engine {
    fn default() -> Self {
        Self {
            events: broadcast::channel(EVENT_BACKLOG).0,
            serializations: Serializations::default(),
        }
    }
}

impl Engine {
    /// Update events from now on, each serialised once for every event
    /// socket that sends it.
    pub fn subscribe(&self) -> broadcast::Receiver<Shared<UpdatesEvent>> {
        self.events.subscribe()
    }

    /// How many update events had their JSON made.
    pub fn serializations(&self) -> u64 {
        self.serializations.count()
    }

    fn publish(&self, event: UpdatesEvent) {
        // Nobody listening is fine.
        let _ = self.events.send(Shared::new(event, &self.serializations));
    }

    /// Whether an event published now would reach anyone: when not, there
    /// is no need to read what it would say. A socket subscribing just after
    /// is the same as one subscribing just after the event.
    fn heard(&self) -> bool {
        self.events.receiver_count() > 0
    }
}

/// Runs the engine until the returned task is aborted.
pub fn spawn(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // A rule may have changed just before the server stopped.
        if let Err(error) = rules::reapply_now(&state, None).await {
            tracing::warn!(
                error = format!("{error:#}"),
                "could not reapply the update rules"
            );
        }
        let mut interval =
            tokio::time::interval_at(tokio::time::Instant::now() + INTERVAL, INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            if let Err(error) = pass(&state, now_ms()).await {
                tracing::warn!(error = format!("{error:#}"), "update pass failed");
            }
        }
    })
}

/// One pass of the engine at `now`: lost runs. Agents keep the scan
/// schedule themselves, so there is nothing else to do.
pub async fn pass(state: &AppState, now: i64) -> anyhow::Result<()> {
    sweep(state, now).await
}

/// Marks runs the Agent never reported as lost.
pub async fn sweep(state: &AppState, now: i64) -> anyhow::Result<()> {
    let lost = runs::sweep_lost(&state.database, now).await?;
    for (run_id, device_id, kind) in &lost {
        tracing::info!(run_id, device_id, "an update run never reported");
        run_lost(state, run_id, device_id, *kind).await;
    }
    Ok(())
}

/// The device's Agent, connected since `connected_at`, says which of the
/// server's scans and installs it still has: see
/// [`crate::applications::activity_reported`], which does the same for
/// applications.
pub async fn activity_reported(
    state: &AppState,
    device_id: &str,
    run_ids: &[String],
    connected_at: i64,
) {
    let now = now_ms();
    let before = handed_over_before(connected_at, now);
    let settle = async {
        // Most Agents have none to settle: looking first keeps their connect
        // from taking SQLite's write lock.
        let database = &mut &state.database;
        let unknown = runs::unknown(database, device_id, run_ids, before).await?;
        if unknown.is_empty() {
            return anyhow::Ok(Vec::new());
        }
        let mut lost = Vec::new();
        let mut transaction = state.database.begin().await?;
        for (run_id, kind) in unknown {
            if runs::mark_lost(
                &mut transaction,
                (&run_id, device_id, kind),
                INTERRUPTED,
                now,
            )
            .await?
            {
                lost.push((run_id, kind));
            }
        }
        transaction.commit().await?;
        anyhow::Ok(lost)
    };
    match settle.await {
        Ok(lost) => {
            for (run_id, kind) in &lost {
                tracing::info!(run_id, device_id, "an update run was interrupted");
                run_lost(state, run_id, device_id, *kind).await;
            }
        }
        Err(error) => {
            tracing::warn!(device_id, %error, "could not settle a device's interrupted update runs");
        }
    }
}

/// Tells the website, the alerts and the run's job that it is lost.
async fn run_lost(state: &AppState, run_id: &str, device_id: &str, kind: runs::Kind) {
    state.automation.device_changed(device_id);
    publish_run(state, run_id).await;
    publish_device(state, device_id).await;
    if kind == runs::Kind::Install {
        crate::alerts::update_install_finished(state, run_id).await;
    }
}

/// The instance's scan interval in hours, or `None` when devices scan only
/// when asked or by policies.
fn interval_hours(hours: i64) -> Option<u32> {
    u32::try_from(hours).ok().filter(|hours| *hours > 0)
}

/// What a device's Agent is told when it connects: the instance's scan
/// interval, and the last scan the server received from the device, by which
/// the Agent schedules its own scans. Only reads.
pub async fn greeting(state: &AppState, device_id: &str) -> db::Result<AgentCommand> {
    let hours = state
        .settings
        .get(&state.database)
        .await?
        .update_scan_interval_hours;
    let status = store::status(&mut &state.database, device_id).await?;
    let now = now_ms();
    Ok(AgentCommand::SetUpdateScanSchedule {
        schedule: UpdateScanSchedule {
            interval_hours: interval_hours(hours),
            last_scan: status.received_at.map(|received| LastUpdateScan {
                received_ms_ago: now.saturating_sub(received).max(0),
                reboot_pending: status.reboot_pending,
            }),
        },
    })
}

/// The instance's scan interval was saved as `hours`: every connected Agent
/// is told once, one far behind on what it was sent as soon as its
/// connection next sends anything. Each keeps the last scan it knows of, so
/// only the interval is sent, without reading any device.
pub fn interval_changed(state: &AppState, hours: i64) {
    let announced = state.agents.announce_scan_interval(interval_hours(hours));
    tracing::info!(
        hours,
        agents = announced.connected,
        behind = announced.behind,
        "telling the connected Agents the new update scan interval"
    );
}

/// Stores a scan the device's Agent reported, finishes the runs it answers
/// and tells the website.
pub async fn scan_reported(
    state: &AppState,
    device_id: &str,
    run_ids: Vec<String>,
    scan: UpdateScan,
) {
    let now = now_ms();
    let error = scan.error.clone();
    let stored = match store::store_scan(&state.database, device_id, scan, now).await {
        Ok(store::Stored::NotEnrolled) => return,
        Ok(stored) => stored,
        Err(error) => {
            tracing::warn!(device_id, %error, "could not store a device's update scan");
            return;
        }
    };
    tracing::info!(device_id, error, ?stored, "stored a device's update scan");
    // The scans and their job devices' outcomes change together. Most scans
    // are the Agent's own and answer none.
    let finish = async {
        if run_ids.is_empty() {
            return crate::db::Result::Ok(Vec::new());
        }
        let mut transaction = state.database.begin().await?;
        let finished =
            runs::finish_scans(&mut transaction, device_id, &run_ids, error.as_deref(), now)
                .await?;
        transaction.commit().await?;
        Ok(finished)
    };
    let finished = match finish.await {
        Ok(finished) => finished,
        Err(error) => {
            tracing::warn!(device_id, %error, "could not finish a device's update scans");
            Vec::new()
        }
    };
    for run_id in &finished {
        publish_run(state, run_id).await;
    }
    if !finished.is_empty() {
        state.automation.device_changed(device_id);
    }
    // The website shows when the device last scanned, so it hears of every
    // scan.
    publish_device(state, device_id).await;
    // Pending updates and restarts are what some alert rules watch; when
    // neither changed, there is nothing new to judge.
    if !matches!(
        stored,
        store::Stored::Unchanged {
            reboot_changed: false
        }
    ) {
        state.alerts.device_reported(device_id);
    }
}

/// Notes an install's progress and tells the website.
pub async fn progress_reported(
    state: &AppState,
    device_id: &str,
    run_id: &str,
    message: &str,
    percent: Option<u8>,
) {
    match runs::progress(&mut &state.database, device_id, run_id, message, percent).await {
        Ok(true) => publish_run(state, run_id).await,
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(device_id, run_id, %error, "could not note an install's progress")
        }
    }
}

/// Notes that the user put off the restart after an install, or that the
/// Agent took it up again after its own restart: the restart is due in
/// `restart_in_ms`, after `postponed` postponements. The device's
/// maintenance for the install lasts until it has restarted.
pub async fn restart_reported(
    state: &AppState,
    device_id: &str,
    run_id: &str,
    restart_in_ms: i64,
    postponed: u32,
) {
    // The longest the Agent waits: a postponement, and the warning after it.
    const LONGEST_MS: i64 = (meshrmm_protocol_types::MAX_RESTART_POSTPONE_MINUTES
        + meshrmm_protocol_types::MAX_REBOOT_DELAY_MINUTES) as i64
        * MINUTE_MS;
    let now = now_ms();
    let restart_at = now + restart_in_ms.clamp(0, LONGEST_MS);
    let moved = async {
        let mut transaction = state.database.begin().await?;
        if !runs::restart_moved(
            &mut transaction,
            device_id,
            run_id,
            restart_at,
            postponed.into(),
        )
        .await?
        {
            return crate::db::Result::Ok(None);
        }
        let window = crate::maintenance_windows::store::restart_moved(
            &mut transaction,
            device_id,
            run_id,
            restart_at,
            now,
        )
        .await?;
        transaction.commit().await?;
        Ok(Some(window))
    };
    match moved.await {
        Ok(None) => {}
        Ok(Some(window)) => {
            tracing::info!(device_id, run_id, postponed, "a restart was postponed");
            publish_run(state, run_id).await;
            if window {
                crate::maintenance_windows::changed(state, &[device_id.to_owned()], now).await;
            }
        }
        Err(error) => {
            tracing::warn!(device_id, run_id, %error, "could not note a postponed restart")
        }
    }
}

/// Records how an install went, tells the website, and checks a failed one
/// against the alert rules.
///
/// Returns whether the server has the result: just recorded, or recorded
/// before, as when the Agent sends it again because the answer never reached
/// it. A result for a run already marked lost replaces that, since the
/// install did run. False when the device has no such install.
pub async fn install_reported(
    state: &AppState,
    device_id: &str,
    run_id: &str,
    result: UpdateInstallResult,
) -> anyhow::Result<bool> {
    let failed = result.status != UpdateInstallStatus::Succeeded;
    let mut transaction = state.database.begin().await?;
    let recorded =
        runs::finish_install(&mut transaction, device_id, run_id, result, now_ms()).await?;
    transaction.commit().await?;
    if !recorded {
        return Ok(runs::install_exists(&mut &state.database, device_id, run_id).await?);
    }
    tracing::info!(device_id, run_id, failed, "recorded an update install");
    publish_run(state, run_id).await;
    publish_device(state, device_id).await;
    state.automation.device_changed(device_id);
    if failed {
        crate::alerts::update_install_finished(state, run_id).await;
    }
    Ok(true)
}

/// Tells event sockets about a run.
pub async fn publish_run(state: &AppState, run_id: &str) {
    if !state.updates.heard() {
        return;
    }
    match runs::get(&mut &state.database, run_id, false).await {
        Ok(Some(run)) => state
            .updates
            .publish(UpdatesEvent::UpdateRun { run: Box::new(run) }),
        Ok(None) => {}
        Err(error) => tracing::warn!(run_id, %error, "could not read an update run"),
    }
}

/// Tells event sockets about a device's updates.
pub async fn publish_device(state: &AppState, device_id: &str) {
    if !state.updates.heard() {
        return;
    }
    let connected = state.agents.is_connected(device_id);
    match store::summary(&mut &state.database, device_id, connected).await {
        Ok(Some(device)) => state.updates.publish(UpdatesEvent::DeviceUpdates {
            device: Box::new(device),
        }),
        Ok(None) => {}
        Err(error) => tracing::warn!(device_id, %error, "could not summarize a device's updates"),
    }
}

/// The device was deleted: its status and pending updates go with it.
pub async fn device_removed(state: &AppState, device_id: &str) {
    if let Err(error) = store::forget(&state.database, device_id).await {
        tracing::warn!(device_id, %error, "could not remove a deleted device's updates");
    }
}

/// How long update runs are kept: installs, the update history, for a
/// year; scans like jobs.
pub const INSTALL_HISTORY_MS: i64 = 365 * DAY_MS;
pub const SCAN_HISTORY_MS: i64 = 30 * DAY_MS;
/// How long the server remembers when it first saw an update without a
/// release date, after a device last reported it.
pub const SEEN_RETENTION_MS: i64 = 365 * DAY_MS;
