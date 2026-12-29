//! Quick Support: a technician's support sessions with computers that aren't
//! enrolled, and the two routes those computers call. See
//! [`crate::quick_support`].
use axum::{
    Json,
    extract::{FromRequestParts, Path, State, WebSocketUpgrade},
    http::{HeaderMap, StatusCode, request::Parts},
    response::Response,
};
use meshrmm_protocol_types::{JoinQuickSupport, JoinedQuickSupport, valid_connection_reason};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{
    enrollment,
    handoffs::{self, Handoff},
    require_any,
};
use crate::{
    agents::{bearer_token, parse_id},
    audit::{self, Target},
    auth::Authorized,
    http::{ApiError, AppState, JsonBody, client_ip::ClientIp},
    quick_support::{self, MAX_GUEST_MESSAGE_BYTES, Support, reason},
    rbac::Permission,
    realtime::sessions::Remote,
    time::now_ms,
    users,
};

#[derive(Debug, Serialize)]
pub struct SupportView {
    id: String,
    /// The technician who created it.
    technician: String,
    /// Whether that is the caller, the only one who may connect.
    mine: bool,
    company: Option<CompanyRef>,
    created_at: i64,
    /// When its code stops working or, once used, when it ends at the
    /// latest.
    expires_at: i64,
    /// The computer that used the code.
    computer: Option<Computer>,
}

#[derive(Debug, Serialize)]
struct CompanyRef {
    id: String,
    name: String,
}

/// What is known of a guest's computer. Its names are what it said of
/// itself.
#[derive(Debug, Serialize)]
struct Computer {
    joined_at: i64,
    online: bool,
    /// Both people see it, to notice when someone else used the code.
    check_number: String,
    /// The address the server saw it connect from.
    ip: String,
    platform: String,
    reported_name: String,
    reported_user: String,
    reported_system: String,
    /// It runs with administrator rights, through a temporary service.
    elevated: bool,
    /// A remote session with it is running.
    in_session: bool,
    /// `offered`, `accepted` or `declined`.
    enrollment: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SupportList {
    sessions: Vec<SupportView>,
}

/// Whether the caller sees `support`: their own, and in the companies whose
/// sessions they may end, everyone's.
fn visible(actor: &Authorized, support: &Support) -> bool {
    support.created_by_user_id == actor.user.id
        || actor.covers(Permission::SessionsCloseAny, support.company_id.as_deref())
}

fn not_found() -> ApiError {
    ApiError::not_found("no such support session")
}

/// The support session `id`, if the caller sees it.
async fn find(state: &AppState, actor: &Authorized, id: &str) -> Result<Support, ApiError> {
    let id = parse_id(id, "support session")?;
    quick_support::by_id(&mut &state.database, &id)
        .await?
        .filter(|support| support.expires_at > now_ms() && visible(actor, support))
        .ok_or_else(not_found)
}

/// The caller's own support session `id`, that a computer joined.
async fn own_joined(state: &AppState, actor: &Authorized, id: &str) -> Result<Support, ApiError> {
    actor.require(Permission::SessionsQuickSupport)?;
    quick_support::ensure_enabled(state).await?;
    let support = find(state, actor, id).await?;
    if support.created_by_user_id != actor.user.id {
        return Err(ApiError::forbidden(
            "only the technician who gave the code may connect to the computer",
        )
        .with_code("permission_denied"));
    }
    if !actor.covers(
        Permission::SessionsQuickSupport,
        support.company_id.as_deref(),
    ) {
        return Err(not_found());
    }
    if support.joined_at.is_none() {
        return Err(ApiError::conflict("nobody has used the code yet").with_code("not_joined"));
    }
    Ok(support)
}

/// `GET /v1/quick-support`: the open support sessions the caller sees, the
/// newest first, without their codes.
pub async fn list(
    State(state): State<AppState>,
    actor: Authorized,
) -> Result<Json<SupportList>, ApiError> {
    require_any(
        &actor,
        &[
            Permission::SessionsQuickSupport,
            Permission::SessionsCloseAny,
        ],
    )?;
    let mut database = &state.database;
    let now = now_ms();
    let supports: Vec<Support> = quick_support::all(&mut database)
        .await?
        .into_iter()
        .filter(|support| support.expires_at > now && visible(&actor, support))
        .collect();
    let companies = quick_support::company_names(&mut database, &supports).await?;
    let mut sessions = Vec::with_capacity(supports.len());
    for support in supports {
        let technician = users::by_id(&mut database, &support.created_by_user_id)
            .await?
            .map(|user| user.display_name)
            .unwrap_or_default();
        let computer = match support.joined_at {
            None => None,
            Some(joined_at) => Some(Computer {
                joined_at,
                online: state.quick_support.guests.is_connected(&support.id),
                in_session: state
                    .sessions
                    .with(&state, &Remote::guest(&support.id))
                    .await?
                    .is_some(),
                check_number: support.check_number.unwrap_or_default(),
                ip: support.ip.unwrap_or_default(),
                platform: support.platform.unwrap_or_default(),
                reported_name: support.computer_name.unwrap_or_default(),
                reported_user: support.user_name.unwrap_or_default(),
                reported_system: support.system.unwrap_or_default(),
                elevated: support.elevated,
                enrollment: support.enrollment,
            }),
        };
        sessions.push(SupportView {
            mine: support.created_by_user_id == actor.user.id,
            company: support.company_id.and_then(|id| {
                let name = companies.get(&id)?.clone();
                Some(CompanyRef { id, name })
            }),
            id: support.id,
            technician,
            created_at: support.created_at,
            expires_at: support.expires_at,
            computer,
        });
    }
    Ok(Json(SupportList { sessions }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRequest {
    /// The company the person belongs to, if any. It decides who may see
    /// the support session, and where the computer goes if it is enrolled.
    #[serde(default)]
    company_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CreatedView {
    id: String,
    /// Shown once; the server keeps only its hash.
    code: String,
    /// Opens the public page with the code filled in.
    link: String,
    expires_at: i64,
}

/// `POST /v1/quick-support`: a new code, good for one computer.
pub async fn create(
    State(state): State<AppState>,
    actor: Authorized,
    JsonBody(request): JsonBody<CreateRequest>,
) -> Result<(StatusCode, Json<CreatedView>), ApiError> {
    actor.require(Permission::SessionsQuickSupport)?;
    super::server_settings::require_address(&state)?;
    quick_support::ensure_enabled(&state).await?;
    let company_id = enrollment::company_for(
        &actor,
        &mut &state.database,
        Permission::SessionsQuickSupport,
        request.company_id.as_deref(),
    )
    .await?;
    let created = quick_support::create(
        &state,
        &actor.actor(),
        &actor.user.id,
        company_id.as_deref(),
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(CreatedView {
            // In the fragment, so it reaches no server's or proxy's log.
            link: format!(
                "{}/support#code={}",
                state.config.public_origin(),
                created.code
            ),
            id: created.id,
            code: created.code,
            expires_at: created.expires_at,
        }),
    ))
}

/// `DELETE /v1/quick-support/{id}`: ends a support session, or takes back a
/// code nobody used. Ending someone else's needs `sessions.close_any`.
pub async fn end(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    require_any(
        &actor,
        &[
            Permission::SessionsQuickSupport,
            Permission::SessionsCloseAny,
        ],
    )?;
    let support = find(&state, &actor, &id).await?;
    quick_support::end(&state, &support.id, &actor.actor(), reason::TECHNICIAN).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffRequest {
    /// Why the technician is connecting, for the program's question.
    #[serde(default)]
    reason: String,
}

/// `POST /v1/quick-support/{id}/handoff`: what a viewer redeems to start a
/// remote session with the computer, like `POST /v1/remote/handoffs` for a
/// device. There is no background desktop: the person always sees it.
pub async fn handoff(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
    JsonBody(request): JsonBody<HandoffRequest>,
) -> Result<Json<Handoff>, ApiError> {
    let support = own_joined(&state, &actor, &id).await?;
    if !valid_connection_reason(&request.reason) {
        return Err(ApiError::bad_request(
            "the connection reason must be at most 500 bytes, without control characters except line breaks",
        ));
    }
    if !state.quick_support.guests.is_connected(&support.id) {
        return Err(quick_support::guest_offline());
    }
    let reason = request.reason.trim();
    let mut transaction = state.database.begin().await?;
    let handoff = handoffs::issue(
        &state,
        &mut transaction,
        &Remote::guest(&support.id),
        &actor,
        false,
        reason,
        None,
    )
    .await?;
    audit::record(
        &mut transaction,
        &actor.actor(),
        "remote.handoff_create",
        Target::quick_support(&support.id),
        json!({ "start_in_background": false, "reason": reason }),
    )
    .await?;
    transaction.commit().await?;
    Ok(Json(handoff))
}

/// `POST /v1/quick-support/{id}/enrollment`: asks the person at the computer
/// to keep it managed. The server makes the enrollment credential only once
/// they agree.
pub async fn offer_enrollment(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let support = own_joined(&state, &actor, &id).await?;
    actor.require(Permission::DevicesEnroll)?;
    if !actor.covers(Permission::DevicesEnroll, support.company_id.as_deref()) {
        return Err(
            ApiError::forbidden("you may not enroll devices in this company")
                .with_code("permission_denied"),
        );
    }
    quick_support::offer_enrollment(&state, &support, &actor.actor()).await?;
    Ok(StatusCode::ACCEPTED)
}

/// An attempt to join with the code in the request's `Authorization` header,
/// counted before the body is read.
pub struct JoinAttempt {
    ip: std::net::IpAddr,
    code: String,
}

impl FromRequestParts<AppState> for JoinAttempt {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let ClientIp(ip) = ClientIp::from_request_parts(parts, state)
            .await
            .unwrap_or_else(|never| match never {});
        let code = bearer_token(&parts.headers).unwrap_or_default();
        let code = quick_support::begin_join(state, ip, code).await?;
        Ok(Self { ip, code })
    }
}

/// `POST /v1/quick-support/join`: the program on the other person's computer
/// trades the code they typed, its bearer token, for its credential. Open to
/// anyone.
pub async fn join(
    State(state): State<AppState>,
    JoinAttempt { ip, code }: JoinAttempt,
    JsonBody(request): JsonBody<JoinQuickSupport>,
) -> Result<Json<JoinedQuickSupport>, ApiError> {
    Ok(Json(quick_support::join(&state, ip, &code, request).await?))
}

/// `GET /v1/quick-support/{id}/connect`: the guest's connection, with its
/// credential as the bearer token.
pub async fn connect(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    Path(id): Path<String>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let support = quick_support::authenticate(&state, &id, bearer_token(&headers)).await?;
    Ok(super::limit_messages(upgrade, MAX_GUEST_MESSAGE_BYTES)
        .on_upgrade(move |socket| quick_support::serve(state, support.id, ip, socket)))
}
