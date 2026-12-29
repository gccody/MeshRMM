//! Remote sessions. The viewer redeems the website's handoff for a session,
//! signals through it, resumes and ends it, and uses its technician's
//! toolbox and fills stored credentials with the session's token. The
//! website can close a device's session. The website's own viewer redeems a
//! handoff the same way, and signals like any other.
use axum::{
    Json,
    extract::{Path, Query as QueryParameters, State, WebSocketUpgrade, ws::Message as WsMessage},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use meshrmm_protocol_types::{
    CredentialFill, CredentialOwner, DevicePlatform, FileDelivery, FileDeliveryDestination,
    RemoteSessionId, ScriptRun, SessionBootstrap, SessionCapability, SessionCredential,
    SessionCredentials, StartFileDelivery, StartScriptRun, ToolOperation, ToolReply, ToolboxFile,
    ToolboxListing, ToolboxScript,
};
use sea_query::{Expr, ExprTrait, Query};
use serde::Deserialize;
use serde_json::{Value, json};

use super::require_any;
use crate::{
    access,
    agents::{self, bearer_token, parse_id},
    api_tokens,
    audit::{self, Actor, Target},
    auth::Authorized,
    credentials::{self, Credential},
    db::tables::{FileDeliveries, RemoteHandoffs, ScriptRuns},
    http::{ApiError, AppState, JsonBody, client_ip::ClientIp},
    local_admin, quick_support,
    rbac::Permission,
    realtime::{
        close_frame, send,
        sessions::{
            self, MAX_SIGNAL_BYTES, NewSession, Refusal, Remote, Role, SessionHandle, ended,
            user_access,
        },
    },
    secrets::token_hash,
    support::help_requests,
    time::now_ms,
    toolbox::{self, DeliveryRow, RunRow, Source, ToolboxUser},
    turn, users,
};

fn invalid_handoff() -> ApiError {
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        "the remote handoff is invalid, expired, or already used",
    )
    .with_code("handoff_invalid")
}

fn unauthenticated() -> ApiError {
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        "remote session authentication failed",
    )
    .with_code("session_unauthenticated")
}

#[derive(sqlx::FromRow)]
struct HandoffRow {
    device_id: Option<String>,
    quick_support_id: Option<String>,
    user_id: String,
    start_in_background: bool,
    reason: String,
    help_request_id: Option<String>,
    api_token_id: Option<String>,
}

/// `POST /v1/remote/handoffs/redeem`: the viewer trades the website's
/// one-time handoff token for a session with the device.
pub async fn redeem(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    headers: HeaderMap,
) -> Result<Json<SessionBootstrap>, ApiError> {
    let hash = token_hash(bearer_token(&headers).ok_or_else(invalid_handoff)?);
    let now = now_ms();
    let mut transaction = state.database.begin().await?;
    let handoff: HandoffRow = transaction
        .fetch_optional(
            &Query::select()
                .columns([
                    RemoteHandoffs::DeviceId,
                    RemoteHandoffs::QuickSupportId,
                    RemoteHandoffs::UserId,
                    RemoteHandoffs::StartInBackground,
                    RemoteHandoffs::Reason,
                    RemoteHandoffs::HelpRequestId,
                    RemoteHandoffs::ApiTokenId,
                ])
                .from(RemoteHandoffs::Table)
                .and_where(Expr::col(RemoteHandoffs::TokenHash).eq(hash.as_str()))
                .and_where(Expr::col(RemoteHandoffs::UsedAt).is_null())
                .and_where(Expr::col(RemoteHandoffs::ExpiresAt).gt(now))
                .to_owned(),
        )
        .await?
        .ok_or_else(invalid_handoff)?;
    let claimed = transaction
        .execute(
            &Query::update()
                .table(RemoteHandoffs::Table)
                .value(RemoteHandoffs::UsedAt, now)
                .and_where(Expr::col(RemoteHandoffs::TokenHash).eq(hash.as_str()))
                .and_where(Expr::col(RemoteHandoffs::UsedAt).is_null())
                .to_owned(),
        )
        .await?;
    if claimed == 0 {
        return Err(invalid_handoff());
    }
    transaction.commit().await?;
    let mut database = &state.database;
    let remote = match (handoff.device_id, handoff.quick_support_id) {
        (Some(device_id), _) => Remote::Device(device_id),
        (None, Some(id)) => Remote::Guest(id),
        (None, None) => return Err(invalid_handoff()),
    };
    let gone = || match &remote {
        Remote::Device(_) => access::device_not_found(),
        Remote::Guest(_) => quick_support::ended(),
    };
    let company_id = remote.company(&state).await?.map_err(|_| gone())?;
    let user = users::by_id(&mut database, &handoff.user_id)
        .await?
        .filter(|user| !user.disabled)
        .ok_or_else(|| {
            ApiError::forbidden("the technician's account is disabled").with_code("user_disabled")
        })?;
    // The website checked when it made the handoff; roles may have changed
    // since.
    let mut access = user_access(&mut database, &user.id).await?;
    if let Some(id) = &handoff.api_token_id {
        access = api_tokens::access(&state, id, &access)
            .await?
            .unwrap_or_default();
    }
    let for_help = handoff.help_request_id.is_some();
    let required = remote.required_permissions(handoff.start_in_background, for_help);
    if let Some(missing) = required
        .iter()
        .find(|permission| !access.holds(**permission))
    {
        return Err(
            ApiError::forbidden(format!("you don't have the {missing} permission"))
                .with_code("permission_denied"),
        );
    }
    // The device may have moved out of the technician's companies since.
    if !required
        .iter()
        .all(|permission| access.covers(*permission, company_id.as_deref()))
    {
        return Err(gone());
    }
    // It may have been closed or released since.
    if let Some(id) = &handoff.help_request_id {
        help_requests::check_approval(&mut database, id, remote.id(), &user.id).await?;
    }
    let bootstrap = state
        .sessions
        .create(
            &state,
            NewSession {
                grant: remote.grant(&access, company_id.as_deref(), for_help),
                remote: remote.clone(),
                user: &user,
                start_in_background: handoff.start_in_background,
                reason: &handoff.reason,
                help_request_id: handoff.help_request_id.as_deref(),
                api_token_id: handoff.api_token_id.as_deref(),
                actor: Actor::user(&user.id, &user.email, Some(ip)),
            },
        )
        .await?;
    // One that ended while the session was starting didn't find it to end.
    if let Some(id) = &handoff.help_request_id
        && !help_requests::held_by(&mut database, id, remote.id(), &user.id).await?
    {
        state
            .sessions
            .end_for_help_request(&state, remote.id(), id, "the help request is over")
            .await?;
        return Err(
            ApiError::conflict("the help request is over").with_code("help_request_unavailable")
        );
    }
    Ok(Json(bootstrap))
}

/// The subprotocol the website's viewer asks for on its signaling socket.
/// A browser can't put a token in a WebSocket's `Authorization` header, so it
/// offers a second subprotocol, this prefix and its session token, which
/// the server never echoes.
const SIGNAL_PROTOCOL: &str = "meshrmm.signal";
const TOKEN_PROTOCOL_PREFIX: &str = "meshrmm.token.";

/// The session token a browser offered as a subprotocol.
fn subprotocol_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .find_map(|protocol| protocol.trim().strip_prefix(TOKEN_PROTOCOL_PREFIX))
        .filter(|token| !token.is_empty())
}

/// The session's actor, for a viewer or Agent presenting its token.
async fn session<'a>(
    state: &AppState,
    session_id: &str,
    token: Option<&'a str>,
) -> Result<(SessionHandle, &'a str), ApiError> {
    let session_id = parse_id(session_id, "session")?;
    let token = token.ok_or_else(unauthenticated)?;
    let handle = state
        .sessions
        .get(state, &session_id)
        .await?
        .ok_or_else(ended)?;
    Ok((handle, token))
}

#[derive(Debug, Deserialize)]
pub struct SignalQuery {
    role: String,
}

/// `GET /v1/remote/sessions/{id}/signal?role=client|agent`: the viewer's or
/// Agent's signaling socket. A browser authenticates with subprotocols; see
/// [`SIGNAL_PROTOCOL`].
pub async fn signal(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    QueryParameters(query): QueryParameters<SignalQuery>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let role =
        Role::parse(&query.role).ok_or_else(|| ApiError::bad_request("invalid peer role"))?;
    let token = bearer_token(&headers).or_else(|| subprotocol_token(&headers));
    let (handle, token) = session(&state, &session_id, token).await?;
    match handle.check(role, token).await {
        Ok(()) => {}
        Err(Refusal::Unauthorized) => return Err(unauthenticated()),
        Err(Refusal::Gone) => return Err(ended()),
    }
    let token = token.to_owned();
    Ok(super::limit_messages(upgrade, MAX_SIGNAL_BYTES * 2)
        .protocols([SIGNAL_PROTOCOL])
        .on_upgrade(move |socket| sessions::serve_peer(socket, handle, role, token)))
}

/// `GET /v1/remote/sessions/{id}/relay?role=client|agent`: the viewer's or
/// Agent's way to the TURN relay through this HTTPS port, when its network
/// blocks UDP. See [`crate::turn`].
pub async fn relay(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    QueryParameters(query): QueryParameters<SignalQuery>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let role =
        Role::parse(&query.role).ok_or_else(|| ApiError::bad_request("invalid peer role"))?;
    let (handle, token) = session(&state, &session_id, bearer_token(&headers)).await?;
    match handle.check(role, token).await {
        Ok(()) => {}
        Err(Refusal::Unauthorized) => return Err(unauthenticated()),
        Err(Refusal::Gone) => return Err(ended()),
    }
    let session_id = parse_id(&session_id, "session")?;
    let tunnel = state
        .turn
        .open_tunnel(&session_id, role.as_str())
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "the TURN relay is not running",
            )
            .with_code("relay_unavailable")
        })?;
    Ok(super::limit_messages(upgrade, turn::MAX_DATAGRAM)
        .on_upgrade(move |socket| state.turn.serve_tunnel(socket, tunnel)))
}

/// `POST /v1/remote/sessions/{id}/resume`: the viewer reconnects to its
/// session, and gets new ICE servers and a new deadline.
pub async fn resume(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<SessionBootstrap>, ApiError> {
    let (handle, token) = session(&state, &session_id, bearer_token(&headers)).await?;
    Ok(Json(handle.resume(token).await?))
}

/// `GET /v1/remote/sessions/{id}/resume`: the same for the website's viewer,
/// over a WebSocket authenticated like the one in [`signal`]. A browser opens
/// a new connection for each, while it may send a request on the very
/// connection whose loss the viewer resumes from, and wait on it for minutes.
///
/// The answer is one message, `{"status": 200, "session": …}` or the error's
/// `{"status", "error", "code"}`: a browser can't read a refused upgrade.
pub async fn resume_socket(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    super::limit_messages(upgrade, MAX_SIGNAL_BYTES)
        .protocols([SIGNAL_PROTOCOL])
        .on_upgrade(async move |mut socket| {
            let resumed = async {
                let (handle, token) =
                    session(&state, &session_id, subprotocol_token(&headers)).await?;
                handle.resume(token).await
            };
            let answer = match resumed.await {
                Ok(session) => json!({ "status": 200, "session": session }),
                Err(error) => error.to_message(),
            };
            if send(&mut socket, WsMessage::Text(answer.to_string().into())).await {
                send(&mut socket, close_frame(1000, "")).await;
            }
        })
}

/// `POST /v1/remote/sessions/{id}/end`: the viewer ends its session. Ending
/// one that already ended succeeds.
pub async fn end(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    match session(&state, &session_id, bearer_token(&headers)).await {
        Ok((handle, token)) => handle.end(token).await?,
        Err(error) if error.status() == StatusCode::GONE => {}
        Err(error) => return Err(error),
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/agents/{id}/close-session`: ends the device's session from the
/// website. Anyone may close their own session; closing someone else's
/// needs `sessions.close_any`.
pub async fn close(
    State(state): State<AppState>,
    actor: Authorized,
    Path(device_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    require_any(
        &actor,
        &[Permission::SessionsConnect, Permission::SessionsCloseAny],
    )?;
    let device_id = parse_id(&device_id, "device")?;
    let Some(company_id) = access::device_company(&mut &state.database, &device_id).await? else {
        return Err(access::device_not_found());
    };
    if ![Permission::SessionsConnect, Permission::SessionsCloseAny]
        .iter()
        .any(|permission| actor.covers(*permission, company_id.as_deref()))
    {
        return Err(access::device_not_found());
    }
    let Some(session) = state
        .sessions
        .with(&state, &Remote::device(&device_id))
        .await?
    else {
        return Ok(Json(json!({ "closed": false })));
    };
    if session.user_id != actor.user.id
        && !actor.covers(Permission::SessionsCloseAny, company_id.as_deref())
    {
        actor.require(Permission::SessionsCloseAny)?;
        return Err(ApiError::forbidden(
            "you can end other users' sessions only in some companies",
        )
        .with_code("permission_denied"));
    }
    let ended = session
        .handle
        .expire("the session was closed from the website")
        .await;
    // It was closed even if the server couldn't remove what it stored.
    let recorded = audit::record(
        &mut &state.database,
        &actor.actor(),
        "remote.session_close",
        Target::device(&device_id),
        json!({ "session_id": session.session_id, "user_id": session.user_id }),
    )
    .await;
    ended?;
    recorded?;
    Ok(Json(json!({ "closed": true })))
}

/// The technician of a live session with a device, and the device, from the
/// viewer's session token. A Quick Support guest isn't a device, so it has no
/// scripts, deliveries or stored credentials.
async fn session_user(
    state: &AppState,
    session_id: &str,
    headers: &HeaderMap,
    ip: std::net::IpAddr,
) -> Result<(ToolboxUser, String), ApiError> {
    match session_identity(state, session_id, headers, ip).await? {
        (user, Remote::Device(device_id)) => Ok((user, device_id)),
        (_, Remote::Guest(_)) => Err(ApiError::conflict(
            "this computer isn't enrolled, so only the remote session itself works on it",
        )
        .with_code("quick_support_session")),
    }
}

/// The technician of a live session, and the computer it is with, from the
/// viewer's session token. They use the toolbox with their current
/// permissions.
async fn session_identity(
    state: &AppState,
    session_id: &str,
    headers: &HeaderMap,
    ip: std::net::IpAddr,
) -> Result<(ToolboxUser, Remote), ApiError> {
    let (handle, token) = session(state, session_id, bearer_token(headers)).await?;
    let identity = handle.identity(token).await?;
    let mut database = &state.database;
    let user = users::by_id(&mut database, &identity.user_id)
        .await?
        .filter(|user| !user.disabled)
        .ok_or_else(ended)?;
    let access = user_access(&mut database, &user.id).await?;
    Ok((
        ToolboxUser {
            actor: Actor::user(&user.id, &user.email, Some(ip)),
            user_id: user.id,
            permissions: access.permissions(),
            access,
        },
        identity.remote,
    ))
}

/// `GET /v1/remote/sessions/{id}/toolbox`: the scripts and files the
/// session's technician may use, leaving out scripts the device has no
/// interpreter for.
pub async fn session_toolbox(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    Path(session_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<ToolboxListing>, ApiError> {
    let (user, remote) = session_identity(&state, &session_id, &headers, ip).await?;
    let Remote::Device(device_id) = remote else {
        return Ok(Json(ToolboxListing {
            scripts: Vec::new(),
            files: Vec::new(),
        }));
    };
    let mut database = &state.database;
    let platform = agents::active_platform(&mut database, &device_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Device not found"))?;
    let scripts = toolbox::visible_scripts(&mut database, &user)
        .await?
        .into_iter()
        .filter(|row| {
            row.language()
                .is_ok_and(|language| language.runs_on(platform))
                && meshrmm_protocol_types::runs_with_defaults(&row.parameters())
        })
        .map(|row| {
            Ok(ToolboxScript {
                language: row.language()?,
                id: row.id,
                name: row.name,
                folder: row.folder,
                description: row.description,
                shared: row.shared,
            })
        })
        .collect::<Result<_, ApiError>>()?;
    let files = toolbox::visible_files(&mut database, &user)
        .await?
        .into_iter()
        .map(|row| ToolboxFile {
            size_bytes: row.size_bytes(),
            id: row.id,
            name: row.name,
            folder: row.folder,
            shared: row.shared,
        })
        .collect();
    Ok(Json(ToolboxListing { scripts, files }))
}

/// `POST /v1/remote/sessions/{id}/script-runs`: runs one of the technician's
/// scripts on the session's device.
pub async fn session_run_script(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    JsonBody(start): JsonBody<StartScriptRun>,
) -> Result<(StatusCode, Json<ScriptRun>), ApiError> {
    let (user, device_id) = session_user(&state, &session_id, &headers, ip).await?;
    let script_id = parse_id(&start.script_id, "script")?;
    let run = toolbox::start_script_run(
        &state,
        &user,
        &device_id,
        &script_id,
        start.run_as,
        &start.parameters,
        Source::Session,
        None,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(run)))
}

/// `GET /v1/remote/sessions/{id}/script-runs/{run_id}`: a run the
/// technician started on the session's device, with its output.
pub async fn session_script_run(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    Path((session_id, run_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<ScriptRun>, ApiError> {
    let (user, device_id) = session_user(&state, &session_id, &headers, ip).await?;
    let run_id = parse_id(&run_id, "run")?;
    let row: RunRow = state
        .database
        .fetch_optional(
            &toolbox::run_select(true)
                .and_where(Expr::col(ScriptRuns::Id).eq(run_id.as_str()))
                .and_where(Expr::col(ScriptRuns::DeviceId).eq(device_id.as_str()))
                .and_where(Expr::col(ScriptRuns::RequestedByUserId).eq(user.user_id.as_str()))
                .to_owned(),
        )
        .await?
        .ok_or_else(|| ApiError::not_found("Run not found"))?;
    Ok(Json(row.into_run(now_ms())?))
}

/// `POST /v1/remote/sessions/{id}/file-deliveries`: sends one of the
/// technician's library files to the session's device.
pub async fn session_deliver_file(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    JsonBody(start): JsonBody<StartFileDelivery>,
) -> Result<(StatusCode, Json<FileDelivery>), ApiError> {
    let (user, device_id) = session_user(&state, &session_id, &headers, ip).await?;
    let file_id = parse_id(&start.file_id, "file")?;
    let destination = if start.background {
        FileDeliveryDestination::Public
    } else {
        FileDeliveryDestination::User
    };
    let delivery = toolbox::start_file_delivery(
        &state,
        &user,
        &device_id,
        &file_id,
        destination,
        Source::Session,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(delivery)))
}

/// `GET /v1/remote/sessions/{id}/file-deliveries/{delivery_id}`: a delivery
/// the technician started on the session's device.
pub async fn session_file_delivery(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    Path((session_id, delivery_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<FileDelivery>, ApiError> {
    let (user, device_id) = session_user(&state, &session_id, &headers, ip).await?;
    let delivery_id = parse_id(&delivery_id, "delivery")?;
    let row: DeliveryRow = state
        .database
        .fetch_optional(
            &toolbox::delivery_select()
                .and_where(Expr::col(FileDeliveries::Id).eq(delivery_id.as_str()))
                .and_where(Expr::col(FileDeliveries::DeviceId).eq(device_id.as_str()))
                .and_where(Expr::col(FileDeliveries::RequestedByUserId).eq(user.user_id.as_str()))
                .to_owned(),
        )
        .await?
        .ok_or_else(|| ApiError::not_found("Delivery not found"))?;
    Ok(Json(row.into_delivery(now_ms())?))
}

/// Why the session's technician can't fill stored credentials on its
/// device, if they can't: passthrough is off, or they lack
/// `credentials.use` or `sessions.control` for the device's company.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unavailable {
    Disabled,
    NoPermission,
    NoControl,
}

impl Unavailable {
    fn reason(self) -> &'static str {
        match self {
            Self::Disabled => "Credential passthrough is off in Settings.",
            Self::NoPermission => {
                "You don't have permission to use stored credentials on this device."
            }
            Self::NoControl => SessionCapability::Control.denied(),
        }
    }

    fn error(self) -> ApiError {
        match self {
            Self::Disabled => ApiError::forbidden("credential passthrough is off in Settings")
                .with_code("passthrough_disabled"),
            Self::NoPermission => {
                ApiError::forbidden("you don't have the credentials.use permission for this device")
                    .with_code("permission_denied")
            }
            Self::NoControl => ApiError::forbidden(
                "you don't have the sessions.control permission for this device",
            )
            .with_code("permission_denied"),
        }
    }
}

const PROMPT_UNAVAILABLE: &str = "prompt_unavailable";

/// The session's device's company, and whether the technician may fill
/// stored credentials on it.
async fn passthrough(
    state: &AppState,
    user: &ToolboxUser,
    device_id: &str,
) -> Result<(Option<String>, Option<Unavailable>), ApiError> {
    let mut database = &state.database;
    let Some(company_id) = access::device_company(&mut database, device_id).await? else {
        return Err(access::device_not_found());
    };
    let unavailable = if !state
        .settings
        .get(&state.database)
        .await?
        .credential_passthrough
    {
        Some(Unavailable::Disabled)
    } else if !user
        .access
        .covers(Permission::CredentialsUse, company_id.as_deref())
    {
        Some(Unavailable::NoPermission)
    } else if !user
        .access
        .covers(Permission::SessionsControl, company_id.as_deref())
    {
        Some(Unavailable::NoControl)
    } else {
        None
    };
    Ok((company_id, unavailable))
}

/// `GET /v1/remote/sessions/{id}/credentials`: the stored credentials the
/// session's technician may fill on its device, the device's own first, or
/// why there are none to fill.
pub async fn session_credentials(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    Path(session_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<SessionCredentials>, ApiError> {
    let (user, remote) = session_identity(&state, &session_id, &headers, ip).await?;
    let Remote::Device(device_id) = remote else {
        return Ok(Json(SessionCredentials {
            unavailable: Some("Stored credentials are only for enrolled devices.".to_owned()),
            credentials: Vec::new(),
        }));
    };
    let (company_id, unavailable) = passthrough(&state, &user, &device_id).await?;
    if let Some(unavailable) = unavailable {
        return Ok(Json(SessionCredentials {
            unavailable: Some(unavailable.reason().to_owned()),
            credentials: Vec::new(),
        }));
    }
    let mut database = &state.database;
    let offered = credentials::offered(&mut database, &device_id, company_id.as_deref()).await?;
    let mut credentials = offered
        .into_iter()
        .map(Credential::for_session)
        .collect::<Vec<_>>();
    // The managed local administrator's, the pending one too while it may
    // be the one in force; see docs/local-admin-passwords.md.
    let windows = !matches!(
        agents::active_platform(&mut database, &device_id).await?,
        Some(DevicePlatform::Macos | DevicePlatform::Linux)
    );
    for fillable in local_admin::fillable(&mut database, &device_id, windows).await? {
        credentials.push(SessionCredential {
            id: fillable.rotation_id,
            name: if fillable.pending {
                "Managed local administrator (unconfirmed new password)".to_owned()
            } else {
                "Managed local administrator".to_owned()
            },
            username: fillable.username,
            owner: CredentialOwner::LocalAdmin,
        });
    }
    Ok(Json(SessionCredentials {
        unavailable: None,
        credentials,
    }))
}

/// `POST /v1/remote/sessions/{id}/credentials/{credential_id}/fill`: sends
/// one of the credentials the session's device is offered to its Agent, to
/// fill into the password prompt the session shows. Recorded in the audit
/// log as it is sent; the password never leaves the server otherwise.
pub async fn session_fill_credential(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    Path((session_id, credential_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    let (user, device_id) = session_user(&state, &session_id, &headers, ip).await?;
    let session_id = parse_id(&session_id, "session")?;
    let credential_id = parse_id(&credential_id, "credential")?;
    let (company_id, unavailable) = passthrough(&state, &user, &device_id).await?;
    if let Some(unavailable) = unavailable {
        return Err(unavailable.error());
    }
    let mut database = &state.database;
    let windows = !matches!(
        agents::active_platform(&mut database, &device_id).await?,
        Some(DevicePlatform::Macos | DevicePlatform::Linux)
    );
    let credential = credentials::get(&mut database, &credential_id)
        .await?
        .filter(|credential| match credentials::owner_of(credential) {
            credentials::Owner::Device(owner) => owner == device_id,
            credentials::Owner::Company(owner) => company_id.as_deref() == Some(owner),
        });
    let not_found = || {
        ApiError::not_found("no such credential for this device").with_code("credential_not_found")
    };
    if !state.agents.is_connected(&device_id) {
        // Known or not: nothing is opened for a device that can't fill it.
        if credential.is_none()
            && local_admin::fillable(&mut database, &device_id, windows)
                .await?
                .iter()
                .all(|fillable| fillable.rotation_id != credential_id)
        {
            return Err(not_found());
        }
        return Err(crate::tools::device_offline());
    }
    let (username, password, metadata) = match credential {
        Some(credential) => {
            let password =
                credentials::open_password(&mut database, &state.instance_key, &credential.id)
                    .await?;
            let metadata = json!({
                "credential_id": credential.id,
                "name": credential.name,
                "username": credential.username,
                "owner": credential.owner,
                "session_id": session_id,
            });
            (credential.username, password, metadata)
        }
        None => {
            // The managed local administrator's password, which a fill
            // shows as a reveal does: it is rotated after, if its policy
            // says so.
            let mut transaction = state.database.begin().await?;
            let after_hours = local_admin::management(&mut transaction, &device_id)
                .await?
                .policy
                .and_then(|policy| policy.rotate_after_reveal_hours);
            let opened = local_admin::open_for_fill(
                &mut transaction,
                &state.instance_key,
                &device_id,
                &credential_id,
                windows,
                after_hours,
                now_ms(),
            )
            .await?
            .ok_or_else(not_found)?;
            transaction.commit().await?;
            let metadata = json!({
                "credential_id": credential_id,
                "name": "Managed local administrator",
                "username": opened.username,
                "owner": CredentialOwner::LocalAdmin,
                "unconfirmed": opened.pending,
                "session_id": session_id,
            });
            (opened.username, opened.password.to_string(), metadata)
        }
    };
    audit::record(
        &mut database,
        &user.actor,
        "credential.fill",
        Target::device(&device_id),
        metadata,
    )
    .await?;
    let fill = CredentialFill {
        session_id: RemoteSessionId::new(session_id),
        username,
        password,
    };
    match crate::tools::ask(&state, &device_id, ToolOperation::FillCredential { fill }).await {
        Ok(ToolReply::CredentialFilled) => Ok(StatusCode::NO_CONTENT),
        Ok(_) => {
            tracing::warn!(
                device_id,
                "an Agent answered a credential fill with another reply"
            );
            Err(ApiError::new(
                StatusCode::BAD_GATEWAY,
                "the device answered something else",
            ))
        }
        Err(error) if matches!(error.code(), Some("invalid" | "unsupported")) => {
            Err(ApiError::conflict(error.message().to_owned()).with_code(PROMPT_UNAVAILABLE))
        }
        Err(error) => Err(error),
    }
}
