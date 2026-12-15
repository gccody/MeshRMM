//! Devices' security posture: each device's latest posture, asking an Agent
//! to check it now, revealing a recovery key, and the fleet's devices by
//! their antivirus, firewall and encryption. Seeing a posture needs
//! `devices.view`, and so does asking for a check, which only makes the
//! Agent check again; revealing a recovery key needs `recovery_keys.reveal`
//! in the device's company, and is recorded in the audit log. The Agent
//! escrows the recovery keys it makes with its own credential.
use axum::{
    Json,
    body::Body,
    extract::{Path, Query, State, rejection::QueryRejection},
    http::{HeaderMap, StatusCode},
};
use meshrmm_protocol_types::{AgentCommand, RecoveryKeyEscrow};
use serde::Deserialize;
use serde_json::{Value, json};

use super::agent::read_report;
use super::system_info::{company_filter, parameters, search_text};
use crate::{
    agents::{self, parse_id},
    audit::{self, Target},
    auth::Authorized,
    http::{ApiError, AppState},
    rbac::Permission,
    security::{self, DevicePage, DevicePosture, Escrowed, Filter, RevealedKey, StateFilter},
    time::{DAY_MS, now_ms},
};

/// The most devices one page returns.
const MAX_DEVICES: u64 = 500;
const DEFAULT_DEVICES: u64 = 100;
/// The longest definitions age a filter takes, in days.
const MAX_DEFINITIONS_DAYS: i64 = 365;

/// `GET /v1/agents/{id}/security`: the device's latest security posture,
/// with its recovery keys listed but not their values. 404 with
/// `not_reported` until the device reported one.
pub async fn get(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<Json<DevicePosture>, ApiError> {
    actor.require(Permission::DevicesView)?;
    let id = parse_id(&id, "device")?;
    actor
        .require_device(&mut &state.database, Permission::DevicesView, &id)
        .await?;
    security::load(&state.database, &id)
        .await?
        .map(Json)
        .ok_or_else(|| {
            ApiError::not_found("the device hasn't reported its security posture yet")
                .with_code("not_reported")
        })
}

/// `POST /v1/agents/{id}/security/check`: asks the online Agent to check
/// its security posture now. It reports within seconds.
pub async fn check(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    actor.require(Permission::DevicesView)?;
    let id = parse_id(&id, "device")?;
    actor
        .require_device(&mut &state.database, Permission::DevicesView, &id)
        .await?;
    state
        .agents
        .send(&id, AgentCommand::CheckSecurity)
        .map_err(|unsent| {
            unsent.answer(
                ApiError::conflict(
                    "the device is offline; it reports its security posture when it next connects",
                )
                .with_code("device_offline"),
            )
        })?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "device_id": id, "status": "requested" })),
    ))
}

/// `POST /v1/agents/{id}/recovery-keys`: a recovery key the Agent made,
/// escrowed before it commits it (`{volume, key_id, key}`). The success is
/// the Agent's acknowledgement; the same key sent again is answered the
/// same way.
pub async fn escrow_recovery_key(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Result<StatusCode, ApiError> {
    let agent = agents::authenticate(&state, &headers, &device_id).await?;
    let escrowed: RecoveryKeyEscrow = read_report(&state, &headers, body).await?;
    if !escrowed.is_valid() {
        return Err(ApiError::bad_request("invalid recovery key").with_code("invalid_recovery_key"));
    }
    match security::escrow(
        &state.database,
        &state.instance_key,
        &agent.device_id,
        &escrowed,
    )
    .await?
    {
        Escrowed::Stored => {
            tracing::info!(
                device_id = agent.device_id,
                key_id = escrowed.key_id,
                volume = escrowed.volume,
                "the device escrowed a recovery key"
            );
            Ok(StatusCode::NO_CONTENT)
        }
        Escrowed::Gone => Err(crate::access::device_not_found()),
    }
}

/// A recovery key's ID as a path names it: one line of at most 256
/// characters.
fn parse_key_id(key_id: &str) -> Result<String, ApiError> {
    if key_id.is_empty() || key_id.chars().count() > 256 || key_id.chars().any(char::is_control) {
        return Err(ApiError::bad_request("invalid recovery key ID"));
    }
    Ok(key_id.to_owned())
}

fn key_not_found() -> ApiError {
    ApiError::not_found("the device never reported that recovery key")
        .with_code("recovery_key_not_found")
}

/// `POST /v1/agents/{id}/recovery-keys/{key_id}/reveal`: a recovery key's
/// value, recorded in the audit log without it.
pub async fn reveal_recovery_key(
    State(state): State<AppState>,
    actor: Authorized,
    Path((id, key_id)): Path<(String, String)>,
) -> Result<Json<RevealedKey>, ApiError> {
    actor.require(Permission::RecoveryKeysReveal)?;
    let id = parse_id(&id, "device")?;
    let key_id = parse_key_id(&key_id)?;
    let mut transaction = state.database.begin().await?;
    let device = crate::custom_fields::device(&mut transaction, &id)
        .await?
        .filter(|device| {
            actor.covers(Permission::DevicesView, device.company_id.as_deref())
                && actor.covers(Permission::RecoveryKeysReveal, device.company_id.as_deref())
        })
        .ok_or_else(crate::access::device_not_found)?;
    let revealed = security::reveal(&mut transaction, &state.instance_key, &id, &key_id)
        .await
        .map_err(|error| {
            // The error says why it didn't open, never what it holds.
            tracing::error!(
                device_id = id,
                key_id,
                error = format!("{error:#}"),
                "could not open a recovery key"
            );
            ApiError::internal()
        })?
        .ok_or_else(key_not_found)?;
    audit::record(
        &mut transaction,
        &actor.actor(),
        "recovery_key.reveal",
        Target::device(&device.id),
        json!({
            "name": device.name,
            "key_id": revealed.key_id,
            "volume": revealed.volume,
        }),
    )
    .await?;
    transaction.commit().await?;
    Ok(Json(revealed))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceParameters {
    q: Option<String>,
    company: Option<String>,
    tag: Option<String>,
    /// `protected`, `unprotected` or `unknown`.
    antivirus: Option<String>,
    /// `on`, `off` or `unknown`.
    firewall: Option<String>,
    /// `encrypted`, `unencrypted` or `unknown`.
    encryption: Option<String>,
    /// Devices whose protecting antivirus has definitions older than this
    /// many days.
    definitions_older_than_days: Option<i64>,
    /// 0 for only the counts.
    limit: Option<u64>,
    offset: Option<u64>,
}

fn state_filter(
    text: Option<String>,
    name: &str,
    values: [&'static str; 2],
) -> Result<Option<StateFilter>, ApiError> {
    match text.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some(text) => StateFilter::parse(text, values).map(Some).ok_or_else(|| {
            ApiError::bad_request(format!(
                "{name} must be {}, {} or unknown",
                values[0], values[1]
            ))
        }),
    }
}

/// `GET /v1/security?q=&company=&tag=&antivirus=&firewall=&encryption=&definitions_older_than_days=&limit=&offset=`:
/// a page of the enrolled devices that match every given filter, by name,
/// with their security states, how many match, and how many of the devices
/// in the company, tag and name scope are in each state.
pub async fn devices(
    State(state): State<AppState>,
    actor: Authorized,
    query: Result<Query<DeviceParameters>, QueryRejection>,
) -> Result<Json<DevicePage>, ApiError> {
    actor.require(Permission::DevicesView)?;
    let parameters = parameters(query)?;
    let definitions_before = match parameters.definitions_older_than_days {
        None => None,
        Some(days) if (1..=MAX_DEFINITIONS_DAYS).contains(&days) => Some(now_ms() - days * DAY_MS),
        Some(_) => {
            return Err(ApiError::bad_request(format!(
                "definitions_older_than_days must be 1 to {MAX_DEFINITIONS_DAYS}"
            )));
        }
    };
    let filter = Filter {
        query: search_text(parameters.q, "q")?,
        company: company_filter(parameters.company)?,
        tag: parameters
            .tag
            .as_deref()
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
            .map(|tag| parse_id(tag, "tag"))
            .transpose()?,
        within: actor.companies(Permission::DevicesView),
        antivirus: state_filter(
            parameters.antivirus,
            "antivirus",
            ["protected", "unprotected"],
        )?,
        firewall: state_filter(parameters.firewall, "firewall", ["on", "off"])?,
        encryption: state_filter(
            parameters.encryption,
            "encryption",
            ["encrypted", "unencrypted"],
        )?,
        definitions_before,
    };
    let limit = parameters.limit.unwrap_or(DEFAULT_DEVICES).min(MAX_DEVICES);
    Ok(Json(
        security::devices(
            &state.database,
            &filter,
            limit,
            parameters.offset.unwrap_or(0),
        )
        .await?,
    ))
}
