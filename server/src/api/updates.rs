//! Operating system updates: each device's pending updates and status,
//! asking it to scan or install, the history of scans and installs, and the
//! fleet's summary. Seeing them and asking for scans needs `updates.view`;
//! installing needs `updates.install`. Installs and scans on many devices
//! are jobs (`POST /v1/jobs`).
use axum::{
    Json,
    extract::{Path, Query as QueryParameters, State, rejection::QueryRejection},
    http::StatusCode,
};
use meshrmm_protocol_types::{
    DevicePlatform, MAX_REBOOT_DELAY_MINUTES, RebootBehavior, UpdateCategory,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    agents::parse_id,
    audit::{self, Target as AuditTarget},
    auth::Authorized,
    http::{ApiError, AppState, JsonBody},
    rbac::Permission,
    time::now_ms,
    updates::{
        self, rules,
        runs::{self, Filter, Install, Kind, NewRun, Run},
        store::{self, FleetFilter, FleetPage, FleetStatus, Pending},
    },
    users::new_id,
};

const DEFAULT_LIMIT: u64 = 50;
const MAX_LIMIT: u64 = 200;
/// The most updates an install may choose one by one.
const MAX_CHOSEN_UPDATES: usize = 5_000;

/// The active device named by a path, if `permission` reaches it.
async fn device(
    state: &AppState,
    actor: &Authorized,
    permission: Permission,
    id: &str,
) -> Result<String, ApiError> {
    let id = parse_id(id, "device")?;
    actor
        .require_device(&mut &state.database, permission, &id)
        .await?;
    Ok(id)
}

#[derive(Debug, Serialize)]
pub struct DeviceUpdates {
    device_id: String,
    /// The device's summary, with `scanning` the scan the server is waiting
    /// for and `installing` the install in progress, or null.
    status: Value,
    updates: Vec<Pending>,
}

/// `GET /v1/agents/{id}/updates`: the device's update status and pending
/// updates.
pub async fn get(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<Json<DeviceUpdates>, ApiError> {
    actor.require(Permission::UpdatesView)?;
    let id = device(&state, &actor, Permission::UpdatesView, &id).await?;
    let mut database = &state.database;
    let summary = store::summary(&mut database, &id, state.agents.is_connected(&id))
        .await?
        .ok_or_else(|| ApiError::not_found("Device not found"))?;
    let scanning = match runs::pending(&mut database, &id, Kind::Scan).await? {
        Some(run_id) => runs::get(&mut database, &run_id, false)
            .await?
            .map(|run| json!({ "run_id": run.id, "created_at": run.created_at })),
        None => None,
    };
    let installing = match runs::pending(&mut database, &id, Kind::Install).await? {
        Some(run_id) => runs::get(&mut database, &run_id, false).await?,
        None => None,
    };
    let mut status = json!(summary);
    status["scanning"] = json!(scanning);
    status["installing"] = json!(installing);
    let updates = store::pending(&mut database, &id).await?;
    Ok(Json(DeviceUpdates {
        device_id: id,
        status,
        updates,
    }))
}

fn offline() -> ApiError {
    ApiError::conflict("the device is offline; try again when it is online")
        .with_code("device_offline")
}

/// Records a run and asks the online Agent for it. A place in the Agent's
/// backlog is held first, so a device too far behind to take the run
/// records nothing; a run the Agent never got, because it went offline
/// since, is removed again. `blocked` are the blocked updates the user chose
/// to install, for the audit log.
async fn start(
    state: &AppState,
    actor: &Authorized,
    device_id: &str,
    kind: Kind,
    install: Option<&Install>,
    blocked: &[BlockedUpdate],
) -> Result<Run, ApiError> {
    let place = state
        .agents
        .reserve(device_id)
        .map_err(|unsent| unsent.answer(offline()))?;
    let id = new_id();
    let now = now_ms();
    let mut transaction = state.database.begin().await?;
    runs::insert(
        &mut transaction,
        &NewRun {
            id: &id,
            device_id,
            kind,
            requested_by_user_id: &actor.user.id,
            policy_name: None,
            job_id: None,
            install,
            created_at: now,
        },
    )
    .await?;
    let mut metadata = json!({ "run_id": id });
    if let Some(install) = install {
        metadata["updates"] = json!(install.update_ids);
        metadata["categories"] = json!(install.categories);
        metadata["what"] = Install::describe(&install.update_ids, &install.categories).into();
        metadata["reboot"] = install.reboot.as_str().into();
        metadata["reboot_delay_minutes"] = install.reboot_delay_minutes.into();
        metadata["reboot_postpones"] = install.postpone.times.into();
        metadata["reboot_postpone_minutes"] = install.postpone.minutes.into();
        if !blocked.is_empty() {
            metadata["include_blocked"] = true.into();
            metadata["blocked"] = json!(blocked);
        }
    }
    audit::record(
        &mut transaction,
        &actor.actor(),
        match kind {
            Kind::Scan => "update.scan",
            Kind::Install => "update.install",
        },
        AuditTarget::device(device_id),
        metadata,
    )
    .await?;
    transaction.commit().await?;
    if !place.send(runs::command(&id, kind, install)) {
        let mut transaction = state.database.begin().await?;
        runs::discard(&mut transaction, &id).await?;
        transaction.commit().await?;
        return Err(offline());
    }
    updates::publish_run(state, &id).await;
    updates::publish_device(state, device_id).await;
    runs::get(&mut &state.database, &id, true)
        .await?
        .ok_or_else(ApiError::internal)
}

/// `POST /v1/agents/{id}/updates/scan`: asks the online Agent to scan now.
/// A scan already asked for is returned instead.
pub async fn scan(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<Run>), ApiError> {
    actor.require(Permission::UpdatesView)?;
    let id = device(&state, &actor, Permission::UpdatesView, &id).await?;
    if !state.agents.is_connected(&id) {
        return Err(offline());
    }
    let mut database = &state.database;
    if let Some(run_id) = runs::pending(&mut database, &id, Kind::Scan).await?
        && let Some(run) = runs::get(&mut database, &run_id, false).await?
    {
        return Ok((StatusCode::ACCEPTED, Json(run)));
    }
    let run = start(&state, &actor, &id, Kind::Scan, None, &[]).await?;
    Ok((StatusCode::ACCEPTED, Json(run)))
}

fn default_reboot_delay() -> u32 {
    crate::automation::policies::DEFAULT_REBOOT_DELAY_MINUTES
}

/// An install as the website asks for it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstallRequest {
    /// Chosen updates; empty for `categories`.
    #[serde(default)]
    update_ids: Vec<String>,
    /// Chosen categories; both empty for every pending update.
    #[serde(default)]
    categories: Vec<UpdateCategory>,
    reboot: RebootBehavior,
    #[serde(default = "default_reboot_delay")]
    reboot_delay_minutes: u32,
    /// How many times a signed-in user may postpone the restart, and for how
    /// long each time.
    #[serde(default)]
    reboot_postpones: u32,
    #[serde(default)]
    reboot_postpone_minutes: Option<u32>,
    /// Install the blocked updates among them too. Without it, blocked
    /// updates in the categories, or among all, are left alone, and choosing
    /// one by ID is refused.
    #[serde(default)]
    include_blocked: bool,
}

/// A blocked update a user installs anyway, as the audit log keeps it.
#[derive(Debug, Serialize)]
struct BlockedUpdate {
    id: String,
    title: String,
    rule_id: String,
    note: String,
}

fn invalid(message: impl Into<std::borrow::Cow<'static, str>>) -> ApiError {
    ApiError::bad_request(message).with_code("invalid_install")
}

/// `POST /v1/agents/{id}/updates/install`: asks the online Agent to install
/// the chosen updates, then restart as asked.
pub async fn install(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
    JsonBody(request): JsonBody<InstallRequest>,
) -> Result<(StatusCode, Json<Run>), ApiError> {
    actor.require(Permission::UpdatesInstall)?;
    let id = device(&state, &actor, Permission::UpdatesInstall, &id).await?;
    if !(1..=MAX_REBOOT_DELAY_MINUTES).contains(&request.reboot_delay_minutes) {
        return Err(invalid(format!(
            "the restart can wait 1 to {MAX_REBOOT_DELAY_MINUTES} minutes"
        )));
    }
    let mut update_ids = request.update_ids;
    update_ids.sort();
    update_ids.dedup();
    if update_ids.len() > MAX_CHOSEN_UPDATES
        || update_ids.iter().any(|update| {
            update.is_empty()
                || update.chars().count() > meshrmm_protocol_types::MAX_UPDATE_ID_CHARS
        })
    {
        return Err(invalid("the chosen updates aren't valid"));
    }
    let mut categories = request.categories;
    categories.sort();
    categories.dedup();
    let mut database = &state.database;
    let status = store::status(&mut database, &id).await?;
    if status.scanned_at.is_none() {
        return Err(
            ApiError::bad_request("the device hasn't reported a scan yet; scan it first")
                .with_code("not_scanned"),
        );
    }
    if !status.supported {
        return Err(ApiError::bad_request(
            "the device has no update service or package manager MeshRMM supports",
        )
        .with_code("unsupported"));
    }
    if !status.can_select() && (!update_ids.is_empty() || !categories.is_empty()) {
        let manager = status
            .manager()
            .map_or("This device's package manager", |manager| manager.label());
        return Err(ApiError::bad_request(format!(
            "{manager} installs every pending update at once; install all of them"
        ))
        .with_code("selection_unsupported"));
    }
    if !state.agents.is_connected(&id) {
        return Err(offline());
    }
    if runs::pending(&mut database, &id, Kind::Install)
        .await?
        .is_some()
    {
        return Err(ApiError::conflict(
            "the device is already installing updates; wait for it to finish",
        )
        .with_code("install_running"));
    }
    let postpone = runs::postpone(
        request.reboot,
        request.reboot_postpones,
        request.reboot_postpone_minutes,
    )
    .map_err(invalid)?;
    let mut blocked = store::pending(&mut database, &id)
        .await?
        .into_iter()
        .filter(|update| {
            if update_ids.is_empty() {
                categories.is_empty()
                    || UpdateCategory::parse(&update.category)
                        .is_some_and(|category| categories.contains(&category))
            } else {
                update_ids.contains(&update.id)
            }
        })
        .filter_map(|update| {
            let block = update.blocked?;
            Some(BlockedUpdate {
                id: update.id,
                title: update.title,
                rule_id: block.rule_id,
                note: block.note,
            })
        })
        .collect::<Vec<_>>();
    if !request.include_blocked {
        if !update_ids.is_empty()
            && let Some(first) = blocked.first()
        {
            let what = match blocked.len() {
                1 => format!("\u{201c}{}\u{201d} is blocked", first.title),
                count => format!(
                    "\u{201c}{}\u{201d} and {} more are blocked",
                    first.title,
                    count - 1
                ),
            };
            return Err(ApiError::conflict(format!(
                "{what} on this device; confirm to install blocked updates too"
            ))
            .with_code("update_blocked"));
        }
        blocked.clear();
    }
    // One blocked since the user looked isn't among those they chose to
    // install, so nothing is lifted unless one of them is blocked.
    let holds = rules::holds(
        &mut database,
        &id,
        rules::Wait::default(),
        !blocked.is_empty(),
        now_ms(),
    )
    .await?;
    let install = Install {
        update_ids,
        categories,
        reboot: request.reboot,
        reboot_delay_minutes: request.reboot_delay_minutes,
        postpone,
        holds,
    };
    let run = start(&state, &actor, &id, Kind::Install, Some(&install), &blocked).await?;
    Ok((StatusCode::ACCEPTED, Json(run)))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunFilter {
    device_id: Option<String>,
    kind: Option<Kind>,
    limit: Option<u64>,
}

/// `GET /v1/update-runs?device_id=&kind=&limit=`: scans and installs, newest
/// first, installs with each update's outcome.
pub async fn list_runs(
    State(state): State<AppState>,
    actor: Authorized,
    QueryParameters(filter): QueryParameters<RunFilter>,
) -> Result<Json<Value>, ApiError> {
    actor.require(Permission::UpdatesView)?;
    let device_id = filter
        .device_id
        .as_deref()
        .map(|id| parse_id(id, "device"))
        .transpose()?;
    let limit = filter.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let runs = runs::list(
        &mut &state.database,
        &Filter {
            device_id,
            kind: filter.kind,
            within: actor.companies(Permission::UpdatesView),
        },
        limit,
    )
    .await?;
    Ok(Json(json!({ "runs": runs })))
}

/// `GET /v1/update-runs/{id}`.
pub async fn get_run(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<Json<Run>, ApiError> {
    actor.require(Permission::UpdatesView)?;
    let id = parse_id(&id, "update run")?;
    let run = runs::get(&mut &state.database, &id, true)
        .await?
        .ok_or_else(|| ApiError::not_found("Update run not found"))?;
    if !actor.everywhere(Permission::UpdatesView) {
        let company = crate::access::device_company(&mut &state.database, &run.device_id).await?;
        if !company.is_some_and(|company| actor.covers(Permission::UpdatesView, company.as_deref()))
        {
            return Err(ApiError::not_found("Update run not found"));
        }
    }
    Ok(Json(run))
}

const DEFAULT_FLEET_LIMIT: u64 = 100;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetParameters {
    /// Part of the device's name, in any case.
    query: Option<String>,
    /// A company ID, or `none` for devices in no company.
    company: Option<String>,
    tag: Option<String>,
    platform: Option<DevicePlatform>,
    status: Option<FleetStatus>,
    /// 0 for only the counts.
    limit: Option<u64>,
    offset: Option<u64>,
}

/// `GET /v1/updates/devices?query=&company=&tag=&platform=&status=&limit=&offset=`:
/// a page of the devices' updates at a glance, most urgent first, with how
/// many devices match and the totals of every device the user sees.
pub async fn devices(
    State(state): State<AppState>,
    actor: Authorized,
    parameters: Result<QueryParameters<FleetParameters>, QueryRejection>,
) -> Result<Json<FleetPage>, ApiError> {
    actor.require(Permission::UpdatesView)?;
    // Refused, like any other mistake, as an error the website can show.
    let QueryParameters(parameters) =
        parameters.map_err(|rejection| ApiError::bad_request(rejection.body_text()))?;
    let filter = FleetFilter {
        query: parameters.query,
        company_id: match parameters.company.as_deref() {
            None | Some("") => None,
            Some("none") => Some(None),
            Some(id) => Some(Some(parse_id(id, "company")?)),
        },
        tag_id: match parameters.tag.as_deref() {
            None | Some("") => None,
            Some(id) => Some(parse_id(id, "tag")?),
        },
        platform: parameters.platform,
        status: parameters.status,
        within: actor.companies(Permission::UpdatesView),
    };
    let limit = parameters
        .limit
        .unwrap_or(DEFAULT_FLEET_LIMIT)
        .min(MAX_LIMIT);
    let page = store::fleet_page(
        &mut &state.database,
        &filter,
        now_ms(),
        limit,
        parameters.offset.unwrap_or(0),
        |id| state.agents.is_connected(id),
    )
    .await?;
    Ok(Json(page))
}
