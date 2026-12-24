//! Remote handoffs: the website asks for a one-time token that the viewer it
//! opens redeems to start a remote session with a device.
use axum::{Json, extract::State};
use meshrmm_protocol_types::valid_connection_reason;
use sea_query::Query;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    agents::{self, parse_id},
    audit::{self, Target},
    auth::Authorized,
    db::{Executor, tables::RemoteHandoffs},
    http::{ApiError, AppState, JsonBody},
    realtime::sessions::Remote,
    secrets::{new_token, token_hash},
    support::help_requests,
    time::{MINUTE_MS, now_ms},
};

/// The viewer must redeem the token this soon; the website opens it at once.
pub const HANDOFF_TTL_MS: i64 = MINUTE_MS;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffRequest {
    device_id: String,
    /// Connect to the background desktop, without the user seeing it.
    #[serde(default)]
    start_in_background: bool,
    /// Why the technician is connecting, for the Agent's approval prompt.
    #[serde(default)]
    reason: String,
    /// The help request this answers, which the technician claimed: the
    /// Agent then connects them without asking the user again.
    #[serde(default)]
    help_request_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Handoff {
    handoff_token: String,
    /// The server the viewer redeems the token with.
    api_url: String,
    expires_at_unix_ms: i64,
    start_in_background: bool,
}

/// `POST /v1/remote/handoffs`.
pub async fn create(
    State(state): State<AppState>,
    actor: Authorized,
    JsonBody(request): JsonBody<HandoffRequest>,
) -> Result<Json<Handoff>, ApiError> {
    let device_id = parse_id(&request.device_id, "device")?;
    let remote = Remote::Device(device_id.clone());
    let required = remote.required_permissions(
        request.start_in_background,
        request.help_request_id.is_some(),
    );
    for permission in required {
        actor.require(*permission)?;
    }
    if !valid_connection_reason(&request.reason) {
        return Err(ApiError::bad_request(
            "the connection reason must be at most 500 bytes, without control characters except line breaks",
        ));
    }
    let help_request_id = request
        .help_request_id
        .map(|id| parse_id(&id, "help request"))
        .transpose()?;
    // The user expects to see the technician at work.
    if help_request_id.is_some() && request.start_in_background {
        return Err(ApiError::bad_request(
            "a session from a help request can't start in the background",
        ));
    }
    let reason = request.reason.trim();
    let mut transaction = state.database.begin().await?;
    for permission in required {
        actor
            .require_device(&mut transaction, *permission, &device_id)
            .await?;
    }
    if let Some(id) = &help_request_id {
        help_requests::check_approval(&mut transaction, id, &device_id, &actor.user.id).await?;
    }
    let platform = agents::active_platform(&mut transaction, &device_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Device not found"))?;
    if request.start_in_background && !platform.has_background_desktop() {
        return Err(ApiError::bad_request(format!(
            "background mode needs a Windows device; this one runs {}",
            platform.label()
        ))
        .with_code("background_unsupported"));
    }
    let handoff = issue(
        &state,
        &mut transaction,
        &remote,
        &actor,
        request.start_in_background,
        reason,
        help_request_id.as_deref(),
    )
    .await?;
    audit::record(
        &mut transaction,
        &actor.actor(),
        "remote.handoff_create",
        Target::device(&device_id),
        json!({
            "start_in_background": request.start_in_background,
            "reason": reason,
            "help_request_id": help_request_id,
        }),
    )
    .await?;
    transaction.commit().await?;
    Ok(Json(handoff))
}

/// Makes the token that starts a session with `remote` for `actor`, whom the
/// caller checked. If they use an API token, the session stays within it.
pub(super) async fn issue(
    state: &AppState,
    executor: &mut impl Executor,
    remote: &Remote,
    actor: &Authorized,
    start_in_background: bool,
    reason: &str,
    help_request_id: Option<&str>,
) -> Result<Handoff, ApiError> {
    let token = new_token();
    let now = now_ms();
    let expires_at = now + HANDOFF_TTL_MS;
    let (column, id) = match remote {
        Remote::Device(id) => (RemoteHandoffs::DeviceId, id),
        Remote::Guest(id) => (RemoteHandoffs::QuickSupportId, id),
    };
    executor
        .execute(
            &Query::insert()
                .into_table(RemoteHandoffs::Table)
                .columns([
                    RemoteHandoffs::TokenHash,
                    column,
                    RemoteHandoffs::UserId,
                    RemoteHandoffs::StartInBackground,
                    RemoteHandoffs::Reason,
                    RemoteHandoffs::HelpRequestId,
                    RemoteHandoffs::ApiTokenId,
                    RemoteHandoffs::CreatedAt,
                    RemoteHandoffs::ExpiresAt,
                ])
                .values_panic([
                    token_hash(&token).into(),
                    id.as_str().into(),
                    actor.user.id.as_str().into(),
                    start_in_background.into(),
                    reason.into(),
                    help_request_id.into(),
                    actor
                        .api_token
                        .as_ref()
                        .map(|token| token.id.as_str())
                        .into(),
                    now.into(),
                    expires_at.into(),
                ])
                .to_owned(),
        )
        .await?;
    Ok(Handoff {
        handoff_token: token,
        api_url: state.config.public_origin(),
        expires_at_unix_ms: expires_at,
        start_in_background,
    })
}
