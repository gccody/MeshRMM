//! Update rules: blocked updates, and those approved early for policies that
//! wait. A rule can reach every company's devices, so everything here needs
//! `updates.block`, which only roles over every company grant. Whoever sees a
//! device's updates (`updates.view`) sees which are blocked on it and why.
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
    time::now_ms,
    updates::rules::{self, Rule, RuleInput},
};

fn not_found() -> ApiError {
    ApiError::not_found("no such update rule").with_code("rule_not_found")
}

/// What the audit log keeps of a rule.
fn audited(rule: &Rule) -> Value {
    json!({
        "rule_id": rule.id,
        "action": rule.action,
        "name": rule.matching().label(),
        "match": rule.kind,
        "pattern": rule.pattern,
        "version": rule.version,
        "note": rule.note,
        "target": rule.target,
        "target_names": rule.target_names,
    })
}

#[derive(Serialize)]
pub struct Rules {
    rules: Vec<Rule>,
}

/// `GET /v1/update-rules`: every rule, oldest first.
pub async fn list(
    State(state): State<AppState>,
    actor: Authorized,
) -> Result<Json<Rules>, ApiError> {
    actor.require(Permission::UpdatesBlock)?;
    Ok(Json(Rules {
        rules: rules::load(&mut &state.database, None, true).await?,
    }))
}

/// `POST /v1/update-rules`: blocks updates or approves them early.
pub async fn create(
    State(state): State<AppState>,
    actor: Authorized,
    JsonBody(input): JsonBody<RuleInput>,
) -> Result<(StatusCode, Json<Rule>), ApiError> {
    actor.require(Permission::UpdatesBlock)?;
    let valid = input.validate()?;
    let mut transaction = state.database.begin().await?;
    let rule = rules::create(&mut transaction, &valid, &actor.user.id, now_ms()).await?;
    audit::record(
        &mut transaction,
        &actor.actor(),
        "update_rule.create",
        Target::update_rule(&rule.id),
        audited(&rule),
    )
    .await?;
    transaction.commit().await?;
    rules::reapply(&state, None).await;
    Ok((StatusCode::CREATED, Json(rule)))
}

/// `PUT /v1/update-rules/{id}`: replaces a rule.
pub async fn update(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
    JsonBody(input): JsonBody<RuleInput>,
) -> Result<Json<Rule>, ApiError> {
    actor.require(Permission::UpdatesBlock)?;
    let id = parse_id(&id, "rule")?;
    let valid = input.validate()?;
    let mut transaction = state.database.begin().await?;
    let before = rules::get(&mut transaction, &id)
        .await?
        .ok_or_else(not_found)?;
    let rule = rules::update(&mut transaction, &id, &valid, &actor.user.id, now_ms()).await?;
    let mut metadata = audited(&rule);
    metadata["previous"] = audited(&before);
    audit::record(
        &mut transaction,
        &actor.actor(),
        "update_rule.update",
        Target::update_rule(&rule.id),
        metadata,
    )
    .await?;
    transaction.commit().await?;
    rules::reapply(&state, None).await;
    Ok(Json(rule))
}

/// `DELETE /v1/update-rules/{id}`: policies install what it blocked again,
/// or wait for what it approved.
pub async fn delete(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    actor.require(Permission::UpdatesBlock)?;
    let id = parse_id(&id, "rule")?;
    let mut transaction = state.database.begin().await?;
    let rule = rules::get(&mut transaction, &id)
        .await?
        .ok_or_else(not_found)?;
    rules::delete(&mut transaction, &rule.id).await?;
    audit::record(
        &mut transaction,
        &actor.actor(),
        "update_rule.delete",
        Target::update_rule(&rule.id),
        audited(&rule),
    )
    .await?;
    transaction.commit().await?;
    rules::reapply(&state, None).await;
    Ok(StatusCode::NO_CONTENT)
}
