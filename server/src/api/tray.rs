//! What devices' trays show: the settings for every company and companies'
//! own, and the self-service items. Both need `tray.manage`; an item also
//! runs with the access of whoever saves it. See docs/request-help.md.
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    agents::parse_id,
    audit::{self, Target},
    auth::Authorized,
    http::{ApiError, AppState, JsonBody},
    rbac::Permission,
    support::{
        self_service::{self, Item},
        settings::{self, TraySettings},
    },
    time::now_ms,
};

#[derive(Serialize)]
pub struct Settings {
    /// The default, first, then companies' own.
    settings: Vec<TraySettings>,
}

/// `GET /v1/tray/settings`
pub async fn settings(
    State(state): State<AppState>,
    actor: Authorized,
) -> Result<Json<Settings>, ApiError> {
    actor.require(Permission::TrayManage)?;
    Ok(Json(Settings {
        settings: settings::load(&mut &state.database).await?,
    }))
}

async fn save_settings(
    state: &AppState,
    actor: &Authorized,
    company_id: Option<&str>,
    input: settings::Input,
) -> Result<Json<Settings>, ApiError> {
    actor.require(Permission::TrayManage)?;
    let input = input.validate()?;
    let mut transaction = state.database.begin().await?;
    settings::save(
        &mut transaction,
        company_id,
        &input,
        &actor.user.id,
        now_ms(),
    )
    .await?;
    audit::record(
        &mut transaction,
        &actor.actor(),
        "tray_settings.update",
        Target::tray_settings(company_id.unwrap_or("default")),
        json!({
            "company_id": company_id,
            "help_requests": input.help_requests,
            "screenshots": input.screenshots,
            "show_device": input.show_device,
            "links": input.links,
            "channel_ids": input.channel_ids,
        }),
    )
    .await?;
    let settings = settings::load(&mut transaction).await?;
    transaction.commit().await?;
    state.support.wake();
    Ok(Json(Settings { settings }))
}

/// `PUT /v1/tray/settings`: changes the default.
pub async fn update_default(
    State(state): State<AppState>,
    actor: Authorized,
    JsonBody(input): JsonBody<settings::Input>,
) -> Result<Json<Settings>, ApiError> {
    save_settings(&state, &actor, None, input).await
}

/// `PUT /v1/tray/settings/{company_id}`: gives the company its own, which
/// replace the default for its devices.
pub async fn update_company(
    State(state): State<AppState>,
    actor: Authorized,
    Path(company_id): Path<String>,
    JsonBody(input): JsonBody<settings::Input>,
) -> Result<Json<Settings>, ApiError> {
    let company_id = parse_id(&company_id, "company")?;
    save_settings(&state, &actor, Some(&company_id), input).await
}

/// `DELETE /v1/tray/settings/{company_id}`: the default applies to the
/// company again.
pub async fn reset_company(
    State(state): State<AppState>,
    actor: Authorized,
    Path(company_id): Path<String>,
) -> Result<Json<Settings>, ApiError> {
    actor.require(Permission::TrayManage)?;
    let company_id = parse_id(&company_id, "company")?;
    let mut transaction = state.database.begin().await?;
    if !settings::reset(&mut transaction, &company_id).await? {
        return Err(ApiError::not_found(
            "the company has no tray settings of its own",
        ));
    }
    audit::record(
        &mut transaction,
        &actor.actor(),
        "tray_settings.delete",
        Target::tray_settings(&company_id),
        json!({ "company_id": company_id }),
    )
    .await?;
    let settings = settings::load(&mut transaction).await?;
    transaction.commit().await?;
    state.support.wake();
    Ok(Json(Settings { settings }))
}

fn item_not_found() -> ApiError {
    ApiError::not_found("no such self-service item").with_code("self_service_item_not_found")
}

/// What the audit log keeps of an item.
fn audited(item: &Item) -> Value {
    json!({
        "name": item.name,
        "enabled": item.enabled,
        "action": item.action,
        "action_name": item.action_name,
        "target": item.target,
    })
}

#[derive(Serialize)]
pub struct Items {
    items: Vec<Item>,
}

/// `GET /v1/tray/items`: every self-service item, by name.
pub async fn items(
    State(state): State<AppState>,
    actor: Authorized,
) -> Result<Json<Items>, ApiError> {
    actor.require(Permission::TrayManage)?;
    Ok(Json(Items {
        items: self_service::list(&mut &state.database).await?,
    }))
}

/// `POST /v1/tray/items`
pub async fn create_item(
    State(state): State<AppState>,
    actor: Authorized,
    JsonBody(input): JsonBody<self_service::Input>,
) -> Result<(StatusCode, Json<Item>), ApiError> {
    actor.require(Permission::TrayManage)?;
    let valid = input.validate()?;
    valid.require(&actor)?;
    let mut transaction = state.database.begin().await?;
    let item = self_service::save(&mut transaction, None, valid, &actor.user.id, now_ms()).await?;
    audit::record(
        &mut transaction,
        &actor.actor(),
        "self_service_item.create",
        Target::self_service_item(&item.id),
        audited(&item),
    )
    .await?;
    transaction.commit().await?;
    state.support.wake();
    Ok((StatusCode::CREATED, Json(item)))
}

/// `PUT /v1/tray/items/{id}`: replaces the item, which then runs with the
/// caller's access. Who couldn't run it may still turn it off, which only
/// takes power away: it keeps its owner, and nothing else may change.
pub async fn update_item(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
    JsonBody(input): JsonBody<self_service::Input>,
) -> Result<Json<Item>, ApiError> {
    actor.require(Permission::TrayManage)?;
    let id = parse_id(&id, "self-service item")?;
    let valid = input.validate()?;
    let only_turning_off = !valid.enabled && !valid.allowed(&actor.access);
    if !only_turning_off {
        valid.require(&actor)?;
    }
    let mut transaction = state.database.begin().await?;
    let before = self_service::get(&mut transaction, &id)
        .await?
        .ok_or_else(item_not_found)?;
    let owner = if only_turning_off {
        &before.owner_user_id
    } else {
        &actor.user.id
    };
    let item =
        self_service::save(&mut transaction, Some(&id), valid.clone(), owner, now_ms()).await?;
    if only_turning_off && !item.same_but_off(&before) {
        // Dropping the transaction undoes the save.
        valid.require(&actor)?;
    }
    let mut metadata = audited(&item);
    if before.name != item.name {
        metadata["previous_name"] = before.name.as_str().into();
    }
    audit::record(
        &mut transaction,
        &actor.actor(),
        "self_service_item.update",
        Target::self_service_item(&item.id),
        metadata,
    )
    .await?;
    transaction.commit().await?;
    state.support.wake();
    Ok(Json(item))
}

/// `DELETE /v1/tray/items/{id}`
pub async fn delete_item(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    actor.require(Permission::TrayManage)?;
    let id = parse_id(&id, "self-service item")?;
    let mut transaction = state.database.begin().await?;
    let item = self_service::get(&mut transaction, &id)
        .await?
        .ok_or_else(item_not_found)?;
    self_service::delete(&mut transaction, &id).await?;
    audit::record(
        &mut transaction,
        &actor.actor(),
        "self_service_item.delete",
        Target::self_service_item(&id),
        audited(&item),
    )
    .await?;
    transaction.commit().await?;
    state.support.wake();
    Ok(StatusCode::NO_CONTENT)
}
