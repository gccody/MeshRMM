//! Local administrator passwords as the website and the API see them: the
//! policies, each device's status, reveals and manual rotations, and the
//! Agent's results. See docs/local-admin-passwords.md.
//!
//! A device's routes find it through [`authorized_device`], which checks
//! that the caller's permission reaches its company: one out of reach is
//! `404`, as a missing one is.
use axum::{
    Json,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use meshrmm_protocol_types::LocalAdminPasswordResult;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{agent::read_report, require_any};
use crate::{
    agents::{self, parse_id},
    audit::{self, Target},
    auth::Authorized,
    custom_fields::{self, DeviceRef},
    db::Executor,
    http::{ApiError, AppState, JsonBody},
    local_admin::{
        self, Revealed, Status,
        policies::{self, Policy, PolicyInput},
    },
    rbac::Permission,
    time::now_ms,
};

/// Who may see the policies and a device's status, and rotate it now.
const VIEW: &[Permission] = &[
    Permission::LocalAdminPasswordsReveal,
    Permission::LocalAdminPasswordsManage,
];

fn policy_not_found() -> ApiError {
    ApiError::not_found("no such local admin password policy").with_code("policy_not_found")
}

/// The device a request is about, once one of `permissions` reaches its
/// company.
async fn authorized_device(
    executor: &mut impl Executor,
    actor: &Authorized,
    device_id: &str,
    permissions: &[Permission],
) -> Result<DeviceRef, ApiError> {
    require_any(actor, permissions)?;
    let device_id = parse_id(device_id, "device")?;
    custom_fields::device(executor, &device_id)
        .await?
        .filter(|device| {
            permissions
                .iter()
                .any(|permission| actor.covers(*permission, device.company_id.as_deref()))
        })
        .ok_or_else(crate::access::device_not_found)
}

/// What the audit log keeps of a policy.
fn audited(policy: &Policy) -> Value {
    json!({
        "policy_id": policy.id,
        "name": policy.name,
        "enabled": policy.enabled,
        "target": policy.target,
        "windows_account": policy.windows_account,
        "unix_account": policy.unix_account,
        "create_account": policy.create_account,
        "enable_account": policy.enable_account,
        "password_length": policy.password_length,
        "character_set": policy.character_set,
        "rotation_days": policy.rotation_days,
        "rotate_after_reveal_hours": policy.rotate_after_reveal_hours,
    })
}

#[derive(Serialize)]
pub struct Policies {
    policies: Vec<Policy>,
}

/// `GET /v1/local-admin-passwords/policies`: every policy, in order.
pub async fn list_policies(
    State(state): State<AppState>,
    actor: Authorized,
) -> Result<Json<Policies>, ApiError> {
    require_any(&actor, VIEW)?;
    Ok(Json(Policies {
        policies: policies::load(&mut &state.database, None, true).await?,
    }))
}

/// `POST /v1/local-admin-passwords/policies`: adds a policy, last in the
/// order.
pub async fn create_policy(
    State(state): State<AppState>,
    actor: Authorized,
    JsonBody(input): JsonBody<PolicyInput>,
) -> Result<(StatusCode, Json<Policy>), ApiError> {
    actor.require(Permission::LocalAdminPasswordsManage)?;
    let valid = input.validate()?;
    let mut transaction = state.database.begin().await?;
    let policy = policies::create(&mut transaction, &valid, &actor.user.id, now_ms()).await?;
    audit::record(
        &mut transaction,
        &actor.actor(),
        "local_admin_policy.create",
        Target::local_admin_policy(&policy.id),
        audited(&policy),
    )
    .await?;
    transaction.commit().await?;
    Ok((StatusCode::CREATED, Json(policy)))
}

/// `PUT /v1/local-admin-passwords/policies/{id}`: changes a policy. A
/// change to what it sets on devices rotates the devices it covers.
pub async fn update_policy(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
    JsonBody(input): JsonBody<PolicyInput>,
) -> Result<Json<Policy>, ApiError> {
    actor.require(Permission::LocalAdminPasswordsManage)?;
    let id = parse_id(&id, "policy")?;
    let valid = input.validate()?;
    let mut transaction = state.database.begin().await?;
    let before = policies::get(&mut transaction, &id)
        .await?
        .ok_or_else(policy_not_found)?;
    let policy =
        policies::update(&mut transaction, &before, &valid, &actor.user.id, now_ms()).await?;
    let mut metadata = audited(&policy);
    metadata["rotates_devices"] = (policy.revision != before.revision).into();
    if before.name != policy.name {
        metadata["previous_name"] = before.name.as_str().into();
    }
    audit::record(
        &mut transaction,
        &actor.actor(),
        "local_admin_policy.update",
        Target::local_admin_policy(&policy.id),
        metadata,
    )
    .await?;
    transaction.commit().await?;
    Ok(Json(policy))
}

/// `DELETE /v1/local-admin-passwords/policies/{id}`
pub async fn delete_policy(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    actor.require(Permission::LocalAdminPasswordsManage)?;
    let id = parse_id(&id, "policy")?;
    let mut transaction = state.database.begin().await?;
    let policy = policies::get(&mut transaction, &id)
        .await?
        .ok_or_else(policy_not_found)?;
    policies::delete(&mut transaction, &policy.id).await?;
    audit::record(
        &mut transaction,
        &actor.actor(),
        "local_admin_policy.delete",
        Target::local_admin_policy(&policy.id),
        audited(&policy),
    )
    .await?;
    transaction.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Order {
    ids: Vec<String>,
}

/// `PUT /v1/local-admin-passwords/policies/order`: puts the policies in
/// the order of `ids`, which names each once. A device covered by several
/// takes the first.
pub async fn reorder_policies(
    State(state): State<AppState>,
    actor: Authorized,
    JsonBody(order): JsonBody<Order>,
) -> Result<Json<Policies>, ApiError> {
    actor.require(Permission::LocalAdminPasswordsManage)?;
    let mut transaction = state.database.begin().await?;
    policies::reorder(&mut transaction, &order.ids, now_ms()).await?;
    audit::record(
        &mut transaction,
        &actor.actor(),
        "local_admin_policy.reorder",
        Target {
            kind: "local_admin_policy",
            id: "order",
        },
        json!({ "policy_ids": order.ids }),
    )
    .await?;
    let policies = policies::load(&mut transaction, None, true).await?;
    transaction.commit().await?;
    Ok(Json(Policies { policies }))
}

/// `GET /v1/agents/{id}/local-admin-password`: the device's managed
/// account, when its password was set and will be rotated, a rotation in
/// flight, and the latest rotations. Never a password.
pub async fn device_status(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<Json<Status>, ApiError> {
    let mut database = &state.database;
    let device = authorized_device(&mut database, &actor, &id, VIEW).await?;
    Ok(Json(local_admin::status(&mut database, &device.id).await?))
}

/// `POST /v1/agents/{id}/local-admin-password/reveal`: the device's
/// password, the one sent to it but not confirmed while it may be in force,
/// and the last ones of accounts its policy managed before. Recorded in the
/// audit log; with its policy's after-reveal rotation, the password is
/// rotated that long after. The website only: API tokens are refused.
pub async fn reveal(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<Json<Revealed>, ApiError> {
    let mut transaction = state.database.begin().await?;
    let device = authorized_device(
        &mut transaction,
        &actor,
        &id,
        &[Permission::LocalAdminPasswordsReveal],
    )
    .await?;
    let managed = local_admin::management(&mut transaction, &device.id).await?;
    let after_hours = managed
        .policy
        .as_ref()
        .and_then(|policy| policy.rotate_after_reveal_hours);
    let revealed = local_admin::reveal(
        &mut transaction,
        &state.instance_key,
        &device.id,
        after_hours,
        now_ms(),
    )
    .await?
    .ok_or_else(|| {
        ApiError::not_found("the device has no managed local administrator password yet")
            .with_code("no_password")
    })?;
    audit::record(
        &mut transaction,
        &actor.actor(),
        "local_admin_password.reveal",
        Target::device(&device.id),
        json!({
            "device_name": device.name,
            "accounts": revealed.passwords.iter().map(|password| &password.account).collect::<Vec<_>>(),
            "rotation_ids": revealed.passwords.iter().map(|password| &password.rotation_id).collect::<Vec<_>>(),
            "in_doubt": revealed.in_doubt,
            "rotate_at": revealed.rotate_at,
        }),
    )
    .await?;
    transaction.commit().await?;
    Ok(Json(revealed))
}

/// `DELETE /v1/agents/{id}/local-admin-password/former/{rotation_id}`:
/// forgets the last password of an account the device's policy managed
/// before, such as once the account was deleted. The account is unchanged.
pub async fn dismiss_former(
    State(state): State<AppState>,
    actor: Authorized,
    Path((id, rotation_id)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let mut transaction = state.database.begin().await?;
    let device = authorized_device(
        &mut transaction,
        &actor,
        &id,
        &[Permission::LocalAdminPasswordsManage],
    )
    .await?;
    let rotation_id = parse_id(&rotation_id, "rotation")?;
    if !local_admin::forget_former(&mut transaction, &device.id, &rotation_id).await? {
        return Err(
            ApiError::not_found("no former account of the device has this password")
                .with_code("no_password"),
        );
    }
    audit::record(
        &mut transaction,
        &actor.actor(),
        "local_admin_password.dismiss",
        Target::device(&device.id),
        json!({ "device_name": device.name, "rotation_id": rotation_id }),
    )
    .await?;
    transaction.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/agents/{id}/local-admin-password/rotate`: rotates the
/// device's password now, or as soon as it connects. A rotation whose
/// outcome is unknown is sent again instead. `202` with the status.
pub async fn rotate(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<Status>), ApiError> {
    let mut transaction = state.database.begin().await?;
    let device = authorized_device(&mut transaction, &actor, &id, VIEW).await?;
    let managed = local_admin::management(&mut transaction, &device.id).await?;
    if managed.account.is_none() {
        return Err(ApiError::conflict(
            "no local admin password policy manages an account on this device",
        )
        .with_code("not_managed"));
    }
    let now = now_ms();
    local_admin::request_rotation(&mut transaction, &device.id, &actor.user.id, now).await?;
    audit::record(
        &mut transaction,
        &actor.actor(),
        "local_admin_password.rotate",
        Target::device(&device.id),
        json!({
            "device_name": device.name,
            "policy_id": managed.policy.as_ref().map(|policy| &policy.id),
        }),
    )
    .await?;
    transaction.commit().await?;
    if let Err(error) = local_admin::evaluate(&state, &device.id, now).await {
        tracing::warn!(
            device_id = device.id,
            error = format!("{error:#}"),
            "could not start a rotation someone asked for"
        );
    }
    Ok((
        StatusCode::ACCEPTED,
        Json(local_admin::status(&mut &state.database, &device.id).await?),
    ))
}

/// `POST /v1/agents/{id}/local-admin-rotations/{rotation_id}/result`: how
/// the Agent's attempt to set a password went. A result the server already
/// has is answered with a success, as the Agent sends one again whose
/// answer it never got.
pub async fn report_result(
    State(state): State<AppState>,
    Path((device_id, rotation_id)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Result<StatusCode, ApiError> {
    let agent = agents::authenticate(&state, &headers, &device_id).await?;
    let rotation_id = parse_id(&rotation_id, "rotation")?;
    let result: LocalAdminPasswordResult = read_report(&state, &headers, body).await?;
    if local_admin::result_reported(&state, &agent.device_id, &rotation_id, result, now_ms())
        .await?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::not_found("no rotation has this ID"))
    }
}
