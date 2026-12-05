//! Stored credentials for credential passthrough, as the website and the
//! API keep them: a company's and a device's. See
//! docs/credential-passthrough.md. The session's listing and fills are in
//! [`super::remote`].
//!
//! Each route finds its company or device through [`authorized_company`],
//! [`authorized_device`] or [`authorized_credential`], which check that the
//! caller's permission reaches the owner's company: one out of reach is
//! `404`, as a missing one is. Passwords go in and never come out.
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::require_any;
use crate::{
    agents::parse_id,
    audit::{self, Target},
    auth::Authorized,
    credentials::{self, Credential, CredentialChange, NewCredential, Owner},
    custom_fields::{self, DeviceRef},
    db::{Executor, Transaction},
    http::{ApiError, AppState, JsonBody},
    rbac::Permission,
    time::now_ms,
};

/// Who may see a company's or device's credentials: those who manage them
/// and those who fill them.
const VIEW: &[Permission] = &[Permission::CredentialsManage, Permission::CredentialsUse];
const MANAGE: &[Permission] = &[Permission::CredentialsManage];

fn covers_any(actor: &Authorized, permissions: &[Permission], company_id: Option<&str>) -> bool {
    permissions
        .iter()
        .any(|permission| actor.covers(*permission, company_id))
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
        .filter(|device| covers_any(actor, permissions, device.company_id.as_deref()))
        .ok_or_else(crate::access::device_not_found)
}

/// The company a request is about, and its name, once one of
/// `permissions` reaches it.
async fn authorized_company(
    executor: &mut impl Executor,
    actor: &Authorized,
    company_id: &str,
    permissions: &[Permission],
) -> Result<(String, String), ApiError> {
    require_any(actor, permissions)?;
    let company_id = parse_id(company_id, "company")?;
    if !covers_any(actor, permissions, Some(&company_id)) {
        return Err(crate::access::company_not_found());
    }
    let name = custom_fields::company_name(executor, &company_id)
        .await?
        .ok_or_else(crate::access::company_not_found)?;
    Ok((company_id, name))
}

fn credential_not_found() -> ApiError {
    ApiError::not_found("no such credential").with_code("credential_not_found")
}

/// The credential a request is about, with its owner's name, once
/// `credentials.manage` reaches its company: for a device's, the device's
/// company. A device being deleted has none.
async fn authorized_credential(
    executor: &mut impl Executor,
    actor: &Authorized,
    id: &str,
) -> Result<(Credential, String), ApiError> {
    actor.require(Permission::CredentialsManage)?;
    let id = parse_id(id, "credential")?;
    let credential = credentials::get(executor, &id)
        .await?
        .ok_or_else(credential_not_found)?;
    let (company_id, owner_name) = match credentials::owner_of(&credential) {
        Owner::Device(device_id) => {
            let Some(device) = custom_fields::device(executor, device_id).await? else {
                return Err(credential_not_found());
            };
            (device.company_id, device.name)
        }
        Owner::Company(company_id) => {
            let name = custom_fields::company_name(executor, company_id)
                .await?
                .ok_or_else(credential_not_found)?;
            (Some(company_id.to_owned()), name)
        }
    };
    if !actor.covers(Permission::CredentialsManage, company_id.as_deref()) {
        return Err(credential_not_found());
    }
    Ok((credential, owner_name))
}

/// What the audit log keeps of a credential: never its password.
fn audited(credential: &Credential, owner_name: &str) -> Value {
    json!({
        "credential_id": credential.id,
        "name": credential.name,
        "username": credential.username,
        "owner": credential.owner,
        "owner_name": owner_name,
    })
}

fn target(credential: &Credential) -> Target<'_> {
    match credentials::owner_of(credential) {
        Owner::Device(id) => Target::device(id),
        Owner::Company(id) => Target::company(id),
    }
}

#[derive(Debug, Serialize)]
pub struct Credentials {
    credentials: Vec<Credential>,
}

/// `GET /v1/companies/{id}/credentials`: the company's credentials, by name.
pub async fn company_list(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<Json<Credentials>, ApiError> {
    let mut database = &state.database;
    let (company_id, _) = authorized_company(&mut database, &actor, &id, VIEW).await?;
    Ok(Json(Credentials {
        credentials: credentials::list(&mut database, Owner::Company(&company_id)).await?,
    }))
}

/// `GET /v1/agents/{id}/credentials`: the device's own credentials by
/// name, then its company's: those it is offered.
pub async fn device_list(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<Json<Credentials>, ApiError> {
    let mut database = &state.database;
    let device = authorized_device(&mut database, &actor, &id, VIEW).await?;
    Ok(Json(Credentials {
        credentials: credentials::offered(&mut database, &device.id, device.company_id.as_deref())
            .await?,
    }))
}

/// A new credential. No `Debug`, so the password can't be logged.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewCredentialRequest {
    name: String,
    username: String,
    password: String,
}

/// A new credential's checked name and username.
fn checked(request: &NewCredentialRequest) -> Result<(String, String), ApiError> {
    let name = credentials::check_name(&request.name)?;
    let username = credentials::check_username(&request.username)?;
    credentials::check_password(&request.password)?;
    Ok((name, username))
}

/// Adds the checked credential to `owner`, found in `transaction`, and
/// commits.
async fn create(
    state: &AppState,
    actor: &Authorized,
    mut transaction: Transaction,
    owner: Owner<'_>,
    owner_name: &str,
    (name, username): (String, String),
    password: &str,
) -> Result<(StatusCode, Json<Credential>), ApiError> {
    let credential = credentials::create(
        &mut transaction,
        &state.instance_key,
        owner,
        NewCredential {
            name: &name,
            username: &username,
            password,
        },
        &actor.user.id,
        now_ms(),
    )
    .await?;
    audit::record(
        &mut transaction,
        &actor.actor(),
        "credential.create",
        target(&credential),
        audited(&credential, owner_name),
    )
    .await?;
    transaction.commit().await?;
    Ok((StatusCode::CREATED, Json(credential)))
}

/// `POST /v1/companies/{id}/credentials`: adds a credential the company's
/// devices are offered.
pub async fn company_create(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
    JsonBody(request): JsonBody<NewCredentialRequest>,
) -> Result<(StatusCode, Json<Credential>), ApiError> {
    actor.require(Permission::CredentialsManage)?;
    let fields = checked(&request)?;
    let mut transaction = state.database.begin().await?;
    let (company_id, name) = authorized_company(&mut transaction, &actor, &id, MANAGE).await?;
    create(
        &state,
        &actor,
        transaction,
        Owner::Company(&company_id),
        &name,
        fields,
        &request.password,
    )
    .await
}

/// `POST /v1/agents/{id}/credentials`: adds one of the device's own.
pub async fn device_create(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
    JsonBody(request): JsonBody<NewCredentialRequest>,
) -> Result<(StatusCode, Json<Credential>), ApiError> {
    actor.require(Permission::CredentialsManage)?;
    let fields = checked(&request)?;
    let mut transaction = state.database.begin().await?;
    let device = authorized_device(&mut transaction, &actor, &id, MANAGE).await?;
    create(
        &state,
        &actor,
        transaction,
        Owner::Device(&device.id),
        &device.name,
        fields,
        &request.password,
    )
    .await
}

/// A change to a credential: `password` a string sets it, `null` or
/// leaving it out keeps it. No `Debug`, so the password can't be logged.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialChangeRequest {
    name: String,
    username: String,
    #[serde(default)]
    password: Option<String>,
}

/// `PUT /v1/credentials/{id}`: changes a credential's name and username,
/// and its password when one is given.
pub async fn update(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
    JsonBody(request): JsonBody<CredentialChangeRequest>,
) -> Result<Json<Credential>, ApiError> {
    actor.require(Permission::CredentialsManage)?;
    let name = credentials::check_name(&request.name)?;
    let username = credentials::check_username(&request.username)?;
    if let Some(password) = &request.password {
        credentials::check_password(password)?;
    }
    let mut transaction = state.database.begin().await?;
    let (credential, owner_name) = authorized_credential(&mut transaction, &actor, &id).await?;
    let changed = credentials::update(
        &mut transaction,
        &state.instance_key,
        &credential,
        CredentialChange {
            name: &name,
            username: &username,
            password: request.password.as_deref(),
        },
        &actor.user.id,
        now_ms(),
    )
    .await?;
    let mut metadata = audited(&changed, &owner_name);
    metadata["password_changed"] = request.password.is_some().into();
    if credential.name != changed.name {
        metadata["previous_name"] = credential.name.as_str().into();
    }
    if credential.username != changed.username {
        metadata["previous_username"] = credential.username.as_str().into();
    }
    audit::record(
        &mut transaction,
        &actor.actor(),
        "credential.update",
        target(&changed),
        metadata,
    )
    .await?;
    transaction.commit().await?;
    Ok(Json(changed))
}

/// `DELETE /v1/credentials/{id}`
pub async fn delete(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let mut transaction = state.database.begin().await?;
    let (credential, owner_name) = authorized_credential(&mut transaction, &actor, &id).await?;
    credentials::delete(&mut transaction, &credential.id).await?;
    audit::record(
        &mut transaction,
        &actor.actor(),
        "credential.delete",
        target(&credential),
        audited(&credential, &owner_name),
    )
    .await?;
    transaction.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
