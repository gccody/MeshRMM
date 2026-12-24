//! Personal API tokens: users make and revoke their own on the website, and
//! holders of `api_tokens.manage` see and revoke everyone's. An API token
//! makes no tokens, and sees or revokes others only with
//! `api_tokens.manage`; it may always read and revoke itself.
use axum::{
    Json,
    extract::{Path, Query as QueryParams, State},
    http::StatusCode,
};
use sea_query::{Expr, ExprTrait, Query};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{confirm_password, double_option, ensure_within};
use crate::{
    api_tokens::{
        self, MAX_LIFETIME_DAYS, MAX_NAME_LENGTH, MAX_TOKENS_PER_USER, PermissionChoice, Token,
    },
    audit::{self, Target},
    auth::{Authorized, SignedIn},
    db::tables::ApiTokens,
    http::{ApiError, AppState, JsonBody},
    rbac::{Permission, Permissions},
    secrets::token_hash,
    settings::{self, Settings},
    time::{DAY_MS, MINUTE_MS, now_ms},
    users::new_id,
};

/// What the server allows, so the website offers only lifetimes it accepts.
#[derive(Debug, Serialize)]
pub struct Policy {
    enabled: bool,
    /// `None`: no limit, and tokens may never expire.
    max_lifetime_days: Option<i64>,
}

impl From<&Settings> for Policy {
    fn from(settings: &Settings) -> Self {
        Self {
            enabled: settings.api_tokens_enabled,
            max_lifetime_days: settings.api_token_max_lifetime_days,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct TokenList {
    tokens: Vec<Token>,
    policy: Policy,
    /// The permissions the caller may limit a new token to: their own.
    permissions: Vec<PermissionChoice>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListQuery {
    /// Every user's tokens, for `api_tokens.manage`.
    #[serde(default)]
    all: bool,
    /// One user's tokens: the caller's own, or anyone's with
    /// `api_tokens.manage`.
    #[serde(default)]
    user_id: Option<String>,
}

/// `GET /v1/api-tokens`: the caller's tokens, or with `all=true` or
/// `user_id`, other users' too. An API token lists tokens, its own user's
/// included, only with `api_tokens.manage`, so a token limited to other
/// permissions can't find its user's other tokens.
pub async fn list(
    State(state): State<AppState>,
    actor: Authorized,
    QueryParams(query): QueryParams<ListQuery>,
) -> Result<Json<TokenList>, ApiError> {
    let user_id = match (query.all, query.user_id) {
        (true, Some(_)) => {
            return Err(ApiError::bad_request("pass all or user_id, not both"));
        }
        (true, None) => None,
        (false, user_id) => Some(user_id.unwrap_or_else(|| actor.user.id.clone())),
    };
    if actor.api_token.is_some() || user_id.as_deref() != Some(actor.user.id.as_str()) {
        actor.require(Permission::ApiTokensManage)?;
    }
    let mut database = &state.database;
    let settings = settings::load(&mut database).await?;
    Ok(Json(TokenList {
        tokens: api_tokens::list(&mut database, user_id.as_deref()).await?,
        policy: Policy::from(&settings),
        permissions: api_tokens::choices(&actor.permissions),
    }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewToken {
    name: String,
    /// Days until it expires; `null` for never, if the server allows it.
    /// Required, so a token never lasts forever by omission.
    #[serde(default, deserialize_with = "double_option")]
    expires_in_days: Option<Option<u32>>,
    /// The permissions to limit it to; missing or `null` for all of the
    /// user's.
    #[serde(default)]
    permissions: Option<Permissions>,
    /// The user's password, if they have one.
    #[serde(default)]
    password: Option<String>,
}

/// How recently a user with no password must have signed in to make a
/// token.
const RECENT_SIGN_IN_MS: i64 = 10 * MINUTE_MS;

/// Checks that it is the user making a token, which outlasts the session, and
/// not someone who got hold of their browser or its session: with their
/// password, or for a user who has none and signs in only through the
/// identity provider, with a sign-in just now.
async fn confirm_user(
    state: &AppState,
    signed_in: &SignedIn,
    password: Option<&str>,
) -> Result<(), ApiError> {
    if signed_in.user.password_hash.is_some() {
        let password = password.ok_or_else(|| {
            ApiError::bad_request("enter your password to make an API token")
                .with_code("password_required")
        })?;
        return confirm_password(state, &signed_in.user, password).await;
    }
    if now_ms() - signed_in.session_created_at > RECENT_SIGN_IN_MS {
        return Err(ApiError::forbidden(
            "sign out and in again first: without a password, you can make an API token only \
             within 10 minutes of signing in",
        )
        .with_code("recent_sign_in_required"));
    }
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct CreatedToken {
    #[serde(flatten)]
    token: Token,
    /// The bearer token. Shown once; only its hash is kept.
    secret: String,
}

/// `POST /v1/api-tokens`: makes a token for the signed-in user, who confirms
/// it with their password. Only the website can, so a leaked token can't make
/// more of itself.
pub async fn create(
    State(state): State<AppState>,
    signed_in: SignedIn,
    JsonBody(request): JsonBody<NewToken>,
) -> Result<(StatusCode, Json<CreatedToken>), ApiError> {
    let actor = Authorized::new(signed_in.clone())?;
    let name = request.name.trim();
    if name.is_empty()
        || name.chars().count() > MAX_NAME_LENGTH
        || name.chars().any(char::is_control)
    {
        return Err(ApiError::bad_request(format!(
            "the token name must be 1 to {MAX_NAME_LENGTH} characters"
        )));
    }
    let Some(lifetime_days) = request.expires_in_days else {
        return Err(ApiError::bad_request(
            "set expires_in_days, or null for a token that never expires",
        ));
    };
    if let Some(permissions) = &request.permissions {
        if permissions.is_empty() {
            return Err(ApiError::bad_request(
                "choose at least one permission, or null for all of yours",
            ));
        }
        ensure_within(&actor, permissions, "limit a token to these permissions")?;
    }
    confirm_user(&state, &signed_in, request.password.as_deref()).await?;
    let mut transaction = state.database.begin().await?;
    signed_in.ensure_live(&mut transaction).await?;
    let settings = settings::load(&mut transaction).await?;
    if !settings.api_tokens_enabled {
        return Err(
            ApiError::forbidden("API tokens are turned off on this server")
                .with_code("api_tokens_disabled"),
        );
    }
    check_lifetime(lifetime_days, settings.api_token_max_lifetime_days)?;
    if api_tokens::list(&mut transaction, Some(&actor.user.id))
        .await?
        .len()
        >= MAX_TOKENS_PER_USER
    {
        return Err(ApiError::conflict(format!(
            "you can have at most {MAX_TOKENS_PER_USER} API tokens; revoke one first"
        ))
        .with_code("too_many_tokens"));
    }
    let secret = api_tokens::new_secret();
    let id = new_id();
    let now = now_ms();
    let expires_at = lifetime_days.map(|days| now + i64::from(days) * DAY_MS);
    transaction
        .execute(
            &Query::insert()
                .into_table(ApiTokens::Table)
                .columns([
                    ApiTokens::Id,
                    ApiTokens::UserId,
                    ApiTokens::Name,
                    ApiTokens::TokenHash,
                    ApiTokens::PermissionsJson,
                    ApiTokens::CreatedAt,
                    ApiTokens::ExpiresAt,
                ])
                .values_panic([
                    id.as_str().into(),
                    actor.user.id.as_str().into(),
                    name.into(),
                    token_hash(&secret).into(),
                    request
                        .permissions
                        .as_ref()
                        .map(api_tokens::scope_json)
                        .into(),
                    now.into(),
                    expires_at.into(),
                ])
                .to_owned(),
        )
        .await?;
    audit::record(
        &mut transaction,
        &actor.actor(),
        "api_token.create",
        Target::api_token(&id),
        json!({
            "name": name,
            "permissions": request.permissions,
            "expires_at": expires_at,
        }),
    )
    .await?;
    let token = api_tokens::by_id(&mut transaction, &id)
        .await?
        .ok_or_else(ApiError::internal)?;
    transaction.commit().await?;
    Ok((StatusCode::CREATED, Json(CreatedToken { token, secret })))
}

fn check_lifetime(days: Option<u32>, max_days: Option<i64>) -> Result<(), ApiError> {
    match (days, max_days) {
        (Some(days), _) if days == 0 || days > MAX_LIFETIME_DAYS => Err(ApiError::bad_request(
            format!("a token lasts 1 to {MAX_LIFETIME_DAYS} days"),
        )),
        (Some(days), Some(max)) if i64::from(days) > max => Err(ApiError::bad_request(format!(
            "this server allows tokens of at most {max} days"
        ))
        .with_code("lifetime_too_long")),
        (None, Some(max)) => Err(ApiError::bad_request(format!(
            "this server requires tokens to expire within {max} days"
        ))
        .with_code("lifetime_too_long")),
        _ => Ok(()),
    }
}

/// `DELETE /v1/api-tokens/{id}`: revokes one of the caller's tokens, or
/// anyone's with `api_tokens.manage`. It stops working at once. An API
/// token may always revoke itself, but any other token, its own user's
/// included, only with `api_tokens.manage`.
pub async fn revoke(
    State(state): State<AppState>,
    actor: Authorized,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let itself = actor.api_token.as_ref().is_some_and(|token| token.id == id);
    if actor.api_token.is_some() && !itself {
        actor.require(Permission::ApiTokensManage)?;
    }
    let mut transaction = state.database.begin().await?;
    let token = api_tokens::by_id(&mut transaction, &id)
        .await?
        .filter(|token| {
            itself || token.user.id == actor.user.id || actor.has(Permission::ApiTokensManage)
        })
        .ok_or_else(|| ApiError::not_found("no such token"))?;
    transaction
        .execute(
            &Query::delete()
                .from_table(ApiTokens::Table)
                .and_where(Expr::col(ApiTokens::Id).eq(id.as_str()))
                .to_owned(),
        )
        .await?;
    audit::record(
        &mut transaction,
        &actor.actor(),
        "api_token.revoke",
        Target::api_token(&id),
        json!({
            "name": token.name,
            "user_id": token.user.id,
            "user_email": token.user.email,
        }),
    )
    .await?;
    transaction.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Serialize)]
pub struct Current {
    token: Token,
    /// What the token may do now: its scope and the user's roles together.
    permissions: Permissions,
}

/// `GET /v1/api-tokens/current`: the token the request carries and what it
/// may do, for checking an integration's setup.
pub async fn current(
    State(state): State<AppState>,
    actor: Authorized,
) -> Result<Json<Current>, ApiError> {
    let Some(reference) = &actor.api_token else {
        return Err(
            ApiError::bad_request("this request didn't use an API token")
                .with_code("not_an_api_token"),
        );
    };
    let token = api_tokens::by_id(&mut &state.database, &reference.id)
        .await?
        .ok_or_else(|| ApiError::not_found("no such token"))?;
    Ok(Json(Current {
        token,
        permissions: actor.permissions,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifetimes_follow_the_cap() {
        assert!(check_lifetime(Some(30), Some(90)).is_ok());
        assert!(check_lifetime(Some(90), Some(90)).is_ok());
        assert!(check_lifetime(Some(91), Some(90)).is_err());
        assert!(check_lifetime(None, Some(90)).is_err());
        assert!(check_lifetime(None, None).is_ok());
        assert!(check_lifetime(Some(0), None).is_err());
        assert!(check_lifetime(Some(MAX_LIFETIME_DAYS + 1), None).is_err());
    }
}
