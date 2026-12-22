//! Help requests from devices' users: the queue technicians claim, work on
//! and close, and what Agents post. Seeing requests needs
//! `help_requests.view`, their screenshots `help_requests.screenshots`, and
//! claiming, releasing and closing them `help_requests.respond`, each in
//! the device's company: a request out of reach is `404`, as a missing one
//! is. See docs/request-help.md.
use axum::{
    Json,
    body::Body,
    extract::{Path, Query as QueryParameters, State, rejection::QueryRejection},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use meshrmm_protocol_types::HelpRequestReport;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::agent::{read_report, reporting_agent};
use crate::{
    agents::parse_id,
    audit::{self, Target},
    auth::Authorized,
    db::Executor,
    http::{ApiError, AppState},
    rbac::Permission,
    support::help_requests::{self, Filter, HelpRequest, Step},
};

/// The most requests one answer lists.
const MAX_LISTED: u64 = 200;

fn not_found() -> ApiError {
    ApiError::not_found("no such help request").with_code("help_request_not_found")
}

/// The request `id`, when `permission` reaches its device's company.
async fn reached(
    executor: &mut impl Executor,
    actor: &Authorized,
    permission: Permission,
    id: &str,
) -> Result<HelpRequest, ApiError> {
    actor.require(permission)?;
    let id = parse_id(id, "help request")?;
    help_requests::get(executor, &id)
        .await?
        .filter(|request| actor.covers(permission, request.company_id.as_deref()))
        .ok_or_else(not_found)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListFilter {
    /// `true` for the ones that are over, `false` for the others.
    ended: Option<bool>,
    device_id: Option<String>,
}

#[derive(Serialize)]
pub struct Requests {
    requests: Vec<HelpRequest>,
}

/// `GET /v1/help-requests?ended=&device_id=`: requests, newest first.
pub async fn list(
    State(state): State<AppState>,
    actor: Authorized,
    filter: Result<QueryParameters<ListFilter>, QueryRejection>,
) -> Result<Json<Requests>, ApiError> {
    actor.require(Permission::HelpRequestsView)?;
    let QueryParameters(filter) =
        filter.map_err(|error| ApiError::bad_request(error.body_text()))?;
    let filter = Filter {
        ended: filter.ended,
        device_id: filter
            .device_id
            .map(|id| parse_id(&id, "device"))
            .transpose()?,
        within: actor.companies(Permission::HelpRequestsView),
    };
    Ok(Json(Requests {
        requests: help_requests::list(&mut &state.database, &filter, MAX_LISTED).await?,
    }))
}

/// `GET /v1/help-requests/{id}`
pub async fn get(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<Json<HelpRequest>, ApiError> {
    reached(
        &mut &state.database,
        &actor,
        Permission::HelpRequestsView,
        &id,
    )
    .await
    .map(Json)
}

async fn step(
    state: &AppState,
    actor: &Authorized,
    id: &str,
    step: Step,
) -> Result<Json<HelpRequest>, ApiError> {
    let request = reached(
        &mut &state.database,
        actor,
        Permission::HelpRequestsRespond,
        id,
    )
    .await?;
    help_requests::step(state, actor, &request, step)
        .await
        .map(Json)
}

/// `POST /v1/help-requests/{id}/claim`: takes an open request, whose user
/// is told by whom.
pub async fn claim(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<Json<HelpRequest>, ApiError> {
    step(&state, &actor, &id, Step::Claim).await
}

/// `POST /v1/help-requests/{id}/release`: puts a claimed request, the
/// caller's or another technician's, back in the queue, and ends the
/// session started from it.
pub async fn release(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<Json<HelpRequest>, ApiError> {
    step(&state, &actor, &id, Step::Release).await
}

/// `POST /v1/help-requests/{id}/close`: finishes a request, and ends the
/// session started from it.
pub async fn close(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<Json<HelpRequest>, ApiError> {
    step(&state, &actor, &id, Step::Close).await
}

/// `GET /v1/help-requests/{id}/screenshot`: the screen its user chose to
/// send, a JPEG, or `404` without one. Each look is in the audit log.
pub async fn screenshot(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let mut transaction = state.database.begin().await?;
    let request = reached(
        &mut transaction,
        &actor,
        Permission::HelpRequestsScreenshots,
        &id,
    )
    .await?;
    let jpeg = help_requests::open_screenshot(&state, &mut transaction, &request.id)
        .await?
        .ok_or_else(|| {
            ApiError::not_found("the request has no screenshot").with_code("no_screenshot")
        })?;
    audit::record(
        &mut transaction,
        &actor.actor(),
        "help_request.screenshot_view",
        Target::help_request(&request.id),
        json!({
            "device_id": request.device_id,
            "device_name": request.device_name,
            "user_name": request.user_name,
        }),
    )
    .await?;
    transaction.commit().await?;
    Ok((
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg")),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
        ],
        jpeg,
    )
        .into_response())
}

/// `POST /v1/agents/{id}/help-requests/{request_id}`: a request one of the
/// device's users made from the tray, or took back.
pub async fn report(
    State(state): State<AppState>,
    Path((device_id, request_id)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Result<StatusCode, ApiError> {
    let (agent, request_id) =
        reporting_agent(&state, &headers, &device_id, &request_id, "help request").await?;
    let report: HelpRequestReport = read_report(&state, &headers, body).await?;
    help_requests::reported(&state, &agent.device_id, &request_id, report).await?;
    Ok(StatusCode::NO_CONTENT)
}
