//! Toolbox script runs and file deliveries started from the website. Users
//! see what they started; users who may read the audit log see everyone's.
//! A job's runs and deliveries are listed on the job, and in a device's
//! history; whoever may see the job may read them.
use axum::{
    Json,
    extract::{Path, Query as QueryParameters, State},
    http::StatusCode,
};
use meshrmm_protocol_types::{FileDeliveryDestination, ParameterValues, RunAs};
use sea_query::{Expr, ExprTrait};
use serde::{Deserialize, Serialize};

use super::{require_any, toolbox::toolbox_user};
use crate::{
    access::CompanySet,
    agents::parse_id,
    auth::Authorized,
    automation::jobs::{self, Viewer},
    db::tables::{FileDeliveries, ScriptRuns},
    http::{ApiError, AppState, JsonBody},
    rbac::Permission,
    time::now_ms,
    toolbox::{self, DeliveryRow, DeliveryView, RunRow, RunView, Source},
};

/// How many recent runs or deliveries a list returns.
const LIST_LIMIT: u64 = 50;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartRun {
    script_id: String,
    run_as: RunAs,
    /// Values for the script's parameters, by name.
    #[serde(default)]
    parameters: ParameterValues,
}

/// `POST /v1/agents/{id}/script-runs`: runs one of the user's scripts on the
/// device.
pub async fn start_run(
    State(state): State<AppState>,
    actor: Authorized,
    Path(device_id): Path<String>,
    JsonBody(request): JsonBody<StartRun>,
) -> Result<(StatusCode, Json<RunView>), ApiError> {
    let device_id = parse_id(&device_id, "device")?;
    let script_id = parse_id(&request.script_id, "script")?;
    let run = toolbox::start_script_run(
        &state,
        &toolbox_user(&actor),
        &device_id,
        &script_id,
        request.run_as,
        &request.parameters,
        Source::Dashboard,
        None,
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(RunView {
            run,
            source: Source::Dashboard.as_str().to_owned(),
            job_id: None,
            device_user: None,
            requested_by_you: true,
        }),
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListFilter {
    device_id: Option<String>,
}

/// Users see their own runs and deliveries, or everyone's with `audit.view`.
/// Users who manage automation read those of policies' jobs.
fn require_history(actor: &Authorized, permission: Permission) -> Result<bool, ApiError> {
    require_any(
        actor,
        &[
            permission,
            Permission::AuditView,
            Permission::AutomationManage,
        ],
    )?;
    Ok(actor.has(Permission::AuditView))
}

/// The companies whose devices' runs or deliveries the actor reads, when
/// they don't read everyone's.
fn history_reach(actor: &Authorized, permission: Permission) -> CompanySet {
    actor.access.companies_of_any(&[
        permission,
        Permission::AuditView,
        Permission::AutomationManage,
    ])
}

/// Whether the user may read a run or delivery: everyone's, or on a device
/// in their companies theirs or one of a job they may see.
async fn visible(
    state: &AppState,
    actor: &Authorized,
    permission: Permission,
    everyone: bool,
    device_id: &str,
    requested_by_user_id: &str,
    job_id: Option<&str>,
) -> Result<bool, ApiError> {
    if everyone {
        return Ok(true);
    }
    let reach = history_reach(actor, permission);
    if !reach.is_all() {
        let company = crate::access::device_company(&mut &state.database, device_id).await?;
        if !company.is_some_and(|company| reach.covers(company.as_deref())) {
            return Ok(false);
        }
    }
    if requested_by_user_id == actor.user.id {
        return Ok(true);
    }
    let Some(job_id) = job_id else {
        return Ok(false);
    };
    let viewer = Viewer::new(&actor.user.id, &actor.access);
    Ok(jobs::sees_job(&mut &state.database, &viewer, job_id).await?)
}

#[derive(Debug, Serialize)]
pub struct RunList {
    runs: Vec<RunView>,
}

/// `GET /v1/script-runs?device_id=`: recent runs, newest first, without
/// their output. Jobs' runs are left out unless a device is chosen.
pub async fn list_runs(
    State(state): State<AppState>,
    actor: Authorized,
    QueryParameters(filter): QueryParameters<ListFilter>,
) -> Result<Json<RunList>, ApiError> {
    let everyone = require_history(&actor, Permission::ScriptsRun)?;
    let mut select = toolbox::run_select(false);
    select.limit(LIST_LIMIT);
    match &filter.device_id {
        Some(device_id) => {
            select.and_where(Expr::col(ScriptRuns::DeviceId).eq(parse_id(device_id, "device")?));
        }
        None => {
            select.and_where(Expr::col(ScriptRuns::JobId).is_null());
        }
    }
    if !everyone {
        select.and_where(Expr::col(ScriptRuns::RequestedByUserId).eq(actor.user.id.as_str()));
        select.and_where_option(
            history_reach(&actor, Permission::ScriptsRun)
                .device_condition((ScriptRuns::Table, ScriptRuns::DeviceId)),
        );
    }
    let rows: Vec<RunRow> = state.database.fetch_all(&select).await?;
    let now = now_ms();
    let runs = rows
        .into_iter()
        .map(|row| row.into_view(&actor.user.id, now))
        .collect::<Result<_, _>>()?;
    Ok(Json(RunList { runs }))
}

/// `GET /v1/script-runs/{id}`, with the run's output.
pub async fn get_run(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<Json<RunView>, ApiError> {
    let everyone = require_history(&actor, Permission::ScriptsRun)?;
    let id = parse_id(&id, "run")?;
    let row: Option<RunRow> = state
        .database
        .fetch_optional(
            &toolbox::run_select(true)
                .and_where(Expr::col(ScriptRuns::Id).eq(id.as_str()))
                .to_owned(),
        )
        .await?;
    let row = match row {
        Some(row)
            if visible(
                &state,
                &actor,
                Permission::ScriptsRun,
                everyone,
                &row.device_id,
                &row.requested_by_user_id,
                row.job_id.as_deref(),
            )
            .await? =>
        {
            row
        }
        _ => return Err(ApiError::not_found("Run not found")),
    };
    Ok(Json(row.into_view(&actor.user.id, now_ms())?))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartDelivery {
    file_id: String,
    /// `user` saves to the signed-in user's Downloads folder, `public` to
    /// the shared Public Documents folder.
    destination: FileDeliveryDestination,
}

/// `POST /v1/agents/{id}/file-deliveries`: sends one of the user's library
/// files to the device.
pub async fn start_delivery(
    State(state): State<AppState>,
    actor: Authorized,
    Path(device_id): Path<String>,
    JsonBody(request): JsonBody<StartDelivery>,
) -> Result<(StatusCode, Json<DeliveryView>), ApiError> {
    let device_id = parse_id(&device_id, "device")?;
    let file_id = parse_id(&request.file_id, "file")?;
    let delivery = toolbox::start_file_delivery(
        &state,
        &toolbox_user(&actor),
        &device_id,
        &file_id,
        request.destination,
        Source::Dashboard,
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(DeliveryView {
            delivery,
            destination: request.destination.as_str().to_owned(),
            job_id: None,
            requested_by_you: true,
        }),
    ))
}

#[derive(Debug, Serialize)]
pub struct DeliveryList {
    deliveries: Vec<DeliveryView>,
}

/// `GET /v1/file-deliveries?device_id=`: recent deliveries, newest first.
pub async fn list_deliveries(
    State(state): State<AppState>,
    actor: Authorized,
    QueryParameters(filter): QueryParameters<ListFilter>,
) -> Result<Json<DeliveryList>, ApiError> {
    let everyone = require_history(&actor, Permission::FilesDeliver)?;
    let mut select = toolbox::delivery_select();
    select.limit(LIST_LIMIT);
    if let Some(device_id) = &filter.device_id {
        select.and_where(Expr::col(FileDeliveries::DeviceId).eq(parse_id(device_id, "device")?));
    }
    if !everyone {
        select.and_where(Expr::col(FileDeliveries::RequestedByUserId).eq(actor.user.id.as_str()));
        select.and_where_option(
            history_reach(&actor, Permission::FilesDeliver)
                .device_condition((FileDeliveries::Table, FileDeliveries::DeviceId)),
        );
    }
    let rows: Vec<DeliveryRow> = state.database.fetch_all(&select).await?;
    let now = now_ms();
    let deliveries = rows
        .into_iter()
        .map(|row| row.into_view(&actor.user.id, now))
        .collect::<Result<_, _>>()?;
    Ok(Json(DeliveryList { deliveries }))
}

/// `GET /v1/file-deliveries/{id}`.
pub async fn get_delivery(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<Json<DeliveryView>, ApiError> {
    let everyone = require_history(&actor, Permission::FilesDeliver)?;
    let id = parse_id(&id, "delivery")?;
    let row: Option<DeliveryRow> = state
        .database
        .fetch_optional(
            &toolbox::delivery_select()
                .and_where(Expr::col(FileDeliveries::Id).eq(id.as_str()))
                .to_owned(),
        )
        .await?;
    let row = match row {
        Some(row)
            if visible(
                &state,
                &actor,
                Permission::FilesDeliver,
                everyone,
                &row.device_id,
                &row.requested_by_user_id,
                row.job_id.as_deref(),
            )
            .await? =>
        {
            row
        }
        _ => return Err(ApiError::not_found("Delivery not found")),
    };
    Ok(Json(row.into_view(&actor.user.id, now_ms())?))
}
