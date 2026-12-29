//! Backups of the server: how they stand, their schedule, and backing up
//! now. Where they go and their passphrase are on the Server page. See
//! docs/self-hosting.md, "Backups".
use axum::{Json, extract::State, http::StatusCode};
use sea_query::{Order, Query};
use serde_json::{Value, json};

use crate::{
    auth::Authorized,
    automation::schedule,
    backups::{self, MAX_RETENTION_DAYS, ScheduleInput, Trigger, destination},
    db::tables::NotificationChannels,
    http::{ApiError, AppState, JsonBody},
    rbac::Permission,
    time::now_ms,
};

const LISTED_RUNS: u64 = 20;

fn internal(error: anyhow::Error) -> ApiError {
    tracing::error!(error = format!("{error:#}"), "could not handle backups");
    ApiError::internal()
}

/// `GET /v1/backups`: how backups stand, the latest ones, and the settings.
pub async fn get(
    State(state): State<AppState>,
    actor: Authorized,
) -> Result<Json<Value>, ApiError> {
    actor.require(Permission::BackupsManage)?;
    // First, so that a backup that finishes meanwhile is among `runs`.
    let running = state.backups.running();
    let mut database = &state.database;
    let schedule = backups::load_schedule(&mut database)
        .await
        .map_err(internal)?;
    let runs = backups::runs(&mut database, LISTED_RUNS).await?;
    let last_success = backups::last_success(&mut database).await?;
    let channels: Vec<(String, String, bool)> = database
        .fetch_all(
            &Query::select()
                .columns([
                    NotificationChannels::Id,
                    NotificationChannels::Name,
                    NotificationChannels::Enabled,
                ])
                .from(NotificationChannels::Table)
                .order_by(NotificationChannels::Name, Order::Asc)
                .to_owned(),
        )
        .await?;
    let settings = state.settings.get(database).await?;
    let config = state.config.backups.as_ref();
    let destinations: Vec<String> = config
        .map(|config| {
            destination::all(config)
                .into_iter()
                .map(|(label, _)| label)
                .collect()
        })
        .unwrap_or_default();
    Ok(Json(json!({
        "standing": backups::standing(
            config.is_some(),
            &schedule,
            runs.first(),
            last_success.as_ref(),
            now_ms(),
        ),
        "destinations": destinations,
        "running": running,
        "last_success": last_success,
        "runs": runs,
        "max_retention_days": MAX_RETENTION_DAYS,
        "channels": channels
            .into_iter()
            .map(|(id, name, enabled)| json!({ "id": id, "name": name, "enabled": enabled }))
            .collect::<Vec<_>>(),
        "email_configured": settings.smtp_host.is_some() && settings.smtp_from.is_some(),
        "settings": {
            "enabled": schedule.enabled,
            "frequency": schedule.when.kind(),
            "time": schedule::format_time_of_day(schedule.when.time),
            "weekday": schedule.when.weekday(),
            "day_of_month": schedule.when.day_of_month(),
            "time_zone": schedule.when.zone.name(),
            "retention_days": schedule.retention_days,
            "channel_ids": schedule.channel_ids,
            "next_run_at": schedule.next_run_at,
        },
    })))
}

/// `PUT /v1/backups/settings`: when backups run, how long they are kept and
/// who hears of failures.
pub async fn put_settings(
    State(state): State<AppState>,
    actor: Authorized,
    JsonBody(input): JsonBody<ScheduleInput>,
) -> Result<StatusCode, ApiError> {
    actor.require(Permission::BackupsManage)?;
    let mut transaction = state.database.begin().await?;
    backups::save_schedule(&mut transaction, input, &actor.actor(), now_ms()).await?;
    transaction.commit().await?;
    state.backups.wake();
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/backups/run`: backs up the server in the background. Follow
/// `running` and `runs`.
pub async fn run(State(state): State<AppState>, actor: Authorized) -> Result<StatusCode, ApiError> {
    actor.require(Permission::BackupsManage)?;
    if state.config.backups.is_none() {
        return Err(ApiError::conflict(
            "backups have no destination yet; set one on the website's Server page",
        )
        .with_code("backups_not_configured"));
    }
    let ready = backups::begin(&state, Trigger::Manual, actor.actor())
        .map_err(internal)?
        .ok_or_else(|| {
            ApiError::conflict("a backup is being made or checked already")
                .with_code("backup_running")
        })?;
    // On its own, so that it goes on when the browser leaves.
    tokio::spawn(async move {
        if let Err(error) = ready.run().await {
            tracing::error!(error = format!("{error:#}"), "could not finish the backup");
        }
    });
    Ok(StatusCode::ACCEPTED)
}
