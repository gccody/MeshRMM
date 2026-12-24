//! Website sessions: an HttpOnly cookie holding a random token whose hash is
//! a `user_sessions` row.
use std::net::IpAddr;

use axum::{
    extract::FromRequestParts,
    http::{HeaderMap, HeaderValue, StatusCode, header, request::Parts},
};
use sea_query::{Expr, ExprTrait, Query};

use crate::{
    access::Access,
    api_tokens,
    audit::{Actor, TokenRef},
    auth::{
        accounts::{ACCESS_RECHECK, DueCheck, Lost},
        oidc,
    },
    db::{
        Executor,
        tables::{UserSessions, Users},
    },
    http::{ApiError, AppState, client_ip::ClientIp},
    rbac::{Permission, Permissions, Role},
    secrets::{new_token, token_hash},
    settings,
    time::{HOUR_MS, MINUTE_MS, SECOND_MS, now_ms},
    users::{self, User, new_id},
};

/// `__Host-` makes browsers insist on Secure, Path=/ and no Domain, so no
/// other host or path can set or read it.
pub const COOKIE_NAME: &str = "__Host-meshrmm-session";
/// `last_seen_at` is written at most this often.
const TOUCH_INTERVAL_MS: i64 = MINUTE_MS;
const MAX_USER_AGENT_LENGTH: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMethod {
    Password,
    Passkey,
    Oidc,
}

impl AuthMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Password => "password",
            Self::Passkey => "passkey",
            Self::Oidc => "oidc",
        }
    }
}

/// Where a sign-in came from, recorded on the session.
#[derive(Debug, Clone)]
pub struct Client {
    pub ip: IpAddr,
    pub user_agent: Option<String>,
}

impl Client {
    pub fn new(ip: IpAddr, headers: &HeaderMap) -> Self {
        let user_agent = headers
            .get(header::USER_AGENT)
            .and_then(|value| value.to_str().ok())
            .map(|agent| agent.chars().take(MAX_USER_AGENT_LENGTH).collect());
        Self { ip, user_agent }
    }
}

/// Starts a session for `user_id` and returns its `Set-Cookie` value.
/// `verified` records that a second factor (or passkey) was just used.
pub async fn start(
    executor: &mut impl Executor,
    user_id: &str,
    method: AuthMethod,
    verified: bool,
    client: &Client,
) -> Result<HeaderValue, ApiError> {
    let settings = settings::load(executor).await?;
    let now = now_ms();
    let lifetime_ms = settings.session_lifetime_hours * HOUR_MS;
    let token = new_token();
    executor
        .execute(
            &Query::insert()
                .into_table(UserSessions::Table)
                .columns([
                    UserSessions::Id,
                    UserSessions::TokenHash,
                    UserSessions::UserId,
                    UserSessions::AuthMethod,
                    UserSessions::CreatedAt,
                    UserSessions::LastSeenAt,
                    UserSessions::ExpiresAt,
                    UserSessions::VerifiedAt,
                    UserSessions::Ip,
                    UserSessions::UserAgent,
                ])
                .values_panic([
                    new_id().into(),
                    token_hash(&token).into(),
                    user_id.into(),
                    method.as_str().into(),
                    now.into(),
                    now.into(),
                    (now + lifetime_ms).into(),
                    verified.then_some(now).into(),
                    client.ip.to_string().into(),
                    client.user_agent.clone().into(),
                ])
                .to_owned(),
        )
        .await?;
    if method != AuthMethod::Oidc {
        // Roles from SSO groups last only while the provider vouches for
        // them, so a sign-in it didn't see drops them until the next SSO
        // sign-in. Otherwise leaving a group at the provider would never
        // take effect for someone who signs in with a password or passkey.
        oidc::replace_user_groups(executor, user_id, &[], client.ip).await?;
    }
    executor
        .execute(
            &Query::update()
                .table(Users::Table)
                .value(Users::LastSignInAt, now)
                .and_where(Expr::col(Users::Id).eq(user_id))
                .to_owned(),
        )
        .await?;
    Ok(cookie(&token, lifetime_ms / SECOND_MS))
}

fn cookie(token: &str, max_age_seconds: i64) -> HeaderValue {
    HeaderValue::from_str(&format!(
        "{COOKIE_NAME}={token}; Path=/; Max-Age={max_age_seconds}; HttpOnly; Secure; SameSite=Lax"
    ))
    .expect("a hex token is a valid header value")
}

/// A `Set-Cookie` value that removes the session cookie.
pub fn clear_cookie() -> HeaderValue {
    cookie("", 0)
}

/// The session token from the request's cookies.
pub fn token(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(name, _)| *name == COOKIE_NAME)
        .map(|(_, value)| value.to_owned())
        .filter(|value| !value.is_empty())
}

/// Ends the session the request's cookie names, if any. Returns its user.
pub async fn end(
    executor: &mut impl Executor,
    headers: &HeaderMap,
) -> Result<Option<String>, ApiError> {
    let Some(token) = token(headers) else {
        return Ok(None);
    };
    let hash = token_hash(&token);
    let session: Option<(String,)> = executor
        .fetch_optional(
            &Query::select()
                .column(UserSessions::UserId)
                .from(UserSessions::Table)
                .and_where(Expr::col(UserSessions::TokenHash).eq(hash.as_str()))
                .to_owned(),
        )
        .await?;
    executor
        .execute(
            &Query::delete()
                .from_table(UserSessions::Table)
                .and_where(Expr::col(UserSessions::TokenHash).eq(hash))
                .to_owned(),
        )
        .await?;
    Ok(session.map(|(user_id,)| user_id))
}

#[derive(sqlx::FromRow)]
struct SessionRow {
    id: String,
    user_id: String,
    auth_method: String,
    created_at: i64,
    last_seen_at: i64,
    expires_at: i64,
}

/// A website request with a live session, even one whose user must still
/// set up a second factor. API tokens are refused. Most routes take
/// [`Authorized`] instead.
#[derive(Debug, Clone)]
pub struct SignedIn {
    pub session_id: String,
    pub auth_method: String,
    pub session_created_at: i64,
    pub session_expires_at: i64,
    pub user: User,
    pub roles: Vec<Role>,
    pub permissions: Permissions,
    /// The companies each permission reaches.
    pub access: Access,
    pub two_factor_enabled: bool,
    pub second_factors: users::SecondFactors,
    /// The instance requires a second factor and this password session's
    /// user has none: only account security routes are open to it.
    pub must_enroll_two_factor: bool,
    pub idle_timeout_minutes: i64,
    pub ip: IpAddr,
}

impl SignedIn {
    pub fn actor(&self) -> Actor {
        Actor::user(&self.user.id, &self.user.email, Some(self.ip))
    }

    pub fn has(&self, permission: Permission) -> bool {
        self.permissions.contains(&permission)
    }

    pub fn is_administrator(&self) -> bool {
        self.roles.iter().any(Role::is_administrator)
    }

    /// Fails if the session has ended since the request was authenticated.
    /// Call it first in the transaction that adds something the user can
    /// sign in or act with: it locks their row, so a password reset, or
    /// another password change, that commits before is seen, and one that
    /// commits after also ends what this adds.
    pub async fn ensure_live(&self, executor: &mut impl Executor) -> Result<(), ApiError> {
        users::lock(executor, &self.user.id).await?;
        executor
            .fetch_optional::<(String,), _>(
                &Query::select()
                    .column(UserSessions::Id)
                    .from(UserSessions::Table)
                    .and_where(Expr::col(UserSessions::Id).eq(self.session_id.as_str()))
                    .to_owned(),
            )
            .await?
            .map(|_| ())
            .ok_or_else(unauthenticated)
    }

    /// Refuses a user who must still set up a second factor.
    pub fn require_full_access(&self) -> Result<(), ApiError> {
        if self.must_enroll_two_factor {
            return Err(
                ApiError::forbidden("set up two-factor authentication to continue")
                    .with_code("two_factor_enrollment_required"),
            );
        }
        Ok(())
    }
}

fn unauthenticated() -> ApiError {
    ApiError::new(StatusCode::UNAUTHORIZED, "sign in to continue").with_code("unauthenticated")
}

impl FromRequestParts<AppState> for SignedIn {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let Some(token) = token(&parts.headers) else {
            if api_tokens::bearer(&parts.headers).is_some() {
                return Err(api_token_not_allowed());
            }
            return Err(unauthenticated());
        };
        let ClientIp(ip) = ClientIp::from_request_parts(parts, state)
            .await
            .unwrap_or_else(|never| match never {});
        load(state, &token, ip, true).await
    }
}

/// The live session `token` names. `touch` counts the request as activity,
/// which a check that the user is still signed in should not.
///
/// The session row is read every time, so an ended or expired session stops
/// working at once. The settings come from [`settings::Cache`] and the user,
/// their roles and second factors from [`Accounts`](crate::auth::accounts::Accounts),
/// so a warm request runs that one statement (and, once a minute, the
/// `last_seen_at` write).
pub async fn load(
    state: &AppState,
    token: &str,
    ip: IpAddr,
    touch: bool,
) -> Result<SignedIn, ApiError> {
    let database = &state.database;
    let session: SessionRow = database
        .fetch_optional(
            &Query::select()
                .columns([
                    UserSessions::Id,
                    UserSessions::UserId,
                    UserSessions::AuthMethod,
                    UserSessions::CreatedAt,
                    UserSessions::LastSeenAt,
                    UserSessions::ExpiresAt,
                ])
                .from(UserSessions::Table)
                .and_where(Expr::col(UserSessions::TokenHash).eq(token_hash(token)))
                .to_owned(),
        )
        .await?
        .ok_or_else(unauthenticated)?;
    let settings = state.settings.get(database).await?;
    let now = now_ms();
    let idle_ms = settings.dashboard_idle_timeout_minutes * MINUTE_MS;
    if now >= session.expires_at || now >= session.last_seen_at + idle_ms {
        database
            .execute(
                &Query::delete()
                    .from_table(UserSessions::Table)
                    .and_where(Expr::col(UserSessions::Id).eq(session.id.as_str()))
                    .to_owned(),
            )
            .await?;
        return Err(unauthenticated());
    }
    let account = state
        .accounts
        .get(database, &session.user_id)
        .await?
        .filter(|account| !account.user.disabled)
        .ok_or_else(unauthenticated)?;
    if touch && now - session.last_seen_at >= TOUCH_INTERVAL_MS {
        database
            .execute(
                &Query::update()
                    .table(UserSessions::Table)
                    .value(UserSessions::LastSeenAt, now)
                    .and_where(Expr::col(UserSessions::Id).eq(session.id.as_str()))
                    .to_owned(),
            )
            .await?;
    }
    let second_factors = account.second_factors;
    let two_factor_enabled = second_factors.any();
    Ok(SignedIn {
        must_enroll_two_factor: settings.require_two_factor
            && session.auth_method == AuthMethod::Password.as_str()
            && !two_factor_enabled,
        session_id: session.id,
        auth_method: session.auth_method,
        session_created_at: session.created_at,
        session_expires_at: session.expires_at,
        permissions: account.permissions.clone(),
        access: account.access.clone(),
        roles: account.roles.clone(),
        user: account.user.clone(),
        two_factor_enabled,
        second_factors,
        idle_timeout_minutes: settings.dashboard_idle_timeout_minutes,
        ip,
    })
}

/// A caller with full access to the routes their permissions allow: a
/// website session, or a personal API token acting for its user.
#[derive(Debug, Clone)]
pub struct Authorized {
    pub user: User,
    pub roles: Vec<Role>,
    /// What the caller may do somewhere. For a token, only what its scope
    /// allows of what the user's roles grant.
    pub permissions: Permissions,
    /// The companies each of `permissions` reaches; see [`crate::access`].
    /// A token reaches what its user does.
    pub access: Access,
    pub ip: IpAddr,
    /// The token the request carries; `None` for the website.
    pub api_token: Option<TokenRef>,
    administrator: bool,
}

impl Authorized {
    /// Full access, unless the user must still set up a second factor.
    pub fn new(signed_in: SignedIn) -> Result<Self, ApiError> {
        signed_in.require_full_access()?;
        Ok(Self {
            administrator: signed_in.is_administrator(),
            user: signed_in.user,
            roles: signed_in.roles,
            permissions: signed_in.permissions,
            access: signed_in.access,
            ip: signed_in.ip,
            api_token: None,
        })
    }

    /// A request authenticated by [`crate::api_tokens::authenticate`].
    pub fn for_token(
        user: User,
        roles: Vec<Role>,
        access: Access,
        administrator: bool,
        ip: IpAddr,
        token: TokenRef,
    ) -> Self {
        Self {
            user,
            roles,
            permissions: access.permissions(),
            access,
            ip,
            api_token: Some(token),
            administrator,
        }
    }

    /// The user, and the token if they used one.
    pub fn actor(&self) -> Actor {
        Actor {
            api_token: self.api_token.clone(),
            ..Actor::user(&self.user.id, &self.user.email, Some(self.ip))
        }
    }

    pub fn has(&self, permission: Permission) -> bool {
        self.permissions.contains(&permission)
    }

    /// The user holds the Administrator role, and this isn't a token limited
    /// to some permissions.
    pub fn is_administrator(&self) -> bool {
        self.administrator
    }

    pub fn require(&self, permission: Permission) -> Result<(), ApiError> {
        if self.has(permission) {
            Ok(())
        } else {
            Err(
                ApiError::forbidden(format!("you don't have the {permission} permission"))
                    .with_code("permission_denied"),
            )
        }
    }

    /// Refuses API tokens, for what only the website may do.
    pub fn require_website(&self) -> Result<(), ApiError> {
        match self.api_token {
            Some(_) => Err(api_token_not_allowed()),
            None => Ok(()),
        }
    }
}

/// The error for an API token on a route only the website may use.
pub fn api_token_not_allowed() -> ApiError {
    ApiError::forbidden("API tokens can't be used for this; sign in to the website instead")
        .with_code("api_token_not_allowed")
}

impl FromRequestParts<AppState> for Authorized {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        Credential::from_request_parts(parts, state)
            .await?
            .authorize(state, true)
            .await
    }
}

/// What a request authenticates with, for what goes on after it was
/// authorized and has to end when it no longer would be.
pub struct Credential {
    secret: Secret,
    ip: IpAddr,
}

enum Secret {
    Session(String),
    ApiToken(String),
}

impl Credential {
    /// The website session `token`, used from `ip`.
    pub fn session(token: String, ip: IpAddr) -> Self {
        Self {
            secret: Secret::Session(token),
            ip,
        }
    }

    /// The caller, if they may use the server now. `touch` counts as a
    /// session's activity; see [`load`].
    async fn authorize(&self, state: &AppState, touch: bool) -> Result<Authorized, ApiError> {
        match &self.secret {
            Secret::Session(token) => Authorized::new(load(state, token, self.ip, touch).await?),
            Secret::ApiToken(secret) => api_tokens::authenticate(state, secret, self.ip).await,
        }
    }

    /// Returns why the caller may no longer do what takes all of `needed` on
    /// the device, once that is so. Checks it now, after every change that
    /// can take access away, and every [`ACCESS_RECHECK`]; `active` says
    /// whether the caller did anything since the last check. An outage takes
    /// nothing away by itself, only when a change just before it may have.
    pub async fn lost(
        &self,
        state: &AppState,
        needed: &[Permission],
        device_id: &str,
        active: impl Fn() -> bool,
    ) -> Lost {
        let mut changes = state.presence.access_changes();
        let mut recheck = tokio::time::interval(ACCESS_RECHECK);
        recheck.tick().await;
        let mut due = DueCheck::default();
        // For a change since the request was authorized.
        due.begin();
        loop {
            tokio::select! {
                // The sender lives in the state, so this never fails.
                Ok(()) = changes.changed() => due.begin(),
                () = due.wait() => {}
                _ = recheck.tick() => {}
            }
            let check = self.still_reaches(state, active(), needed, device_id);
            match due.within(check).await {
                Some(Ok(())) => {
                    due.answered();
                }
                Some(Err(Lost::Unknown)) | None if due.overdue() => return Lost::Unknown,
                Some(Err(Lost::Unknown)) | None => due.failed(),
                Some(Err(lost)) => return lost,
            }
        }
    }

    /// Whether the caller holds all of `needed` on the device now.
    async fn still_reaches(
        &self,
        state: &AppState,
        touch: bool,
        needed: &[Permission],
        device_id: &str,
    ) -> Result<(), Lost> {
        let unless_down = |lost| {
            move |error: ApiError| {
                if error.status().is_server_error() {
                    Lost::Unknown
                } else {
                    lost
                }
            }
        };
        let caller = self
            .authorize(state, touch)
            .await
            .map_err(unless_down(Lost::SignedOut))?;
        for permission in needed {
            // The device may have moved out of the caller's companies.
            caller
                .require_device(&mut &state.database, *permission, device_id)
                .await
                .map_err(unless_down(Lost::PermissionRemoved))?;
        }
        Ok(())
    }
}

impl FromRequestParts<AppState> for Credential {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let secret = match api_tokens::bearer(&parts.headers) {
            Some(secret) => Secret::ApiToken(secret.to_owned()),
            None => Secret::Session(token(&parts.headers).ok_or_else(unauthenticated)?),
        };
        let ClientIp(ip) = ClientIp::from_request_parts(parts, state)
            .await
            .unwrap_or_else(|never| match never {});
        Ok(Self { secret, ip })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_session_cookie_is_found_among_others() {
        let mut headers = HeaderMap::new();
        headers.append(header::COOKIE, HeaderValue::from_static("theme=dark"));
        headers.append(
            header::COOKIE,
            HeaderValue::from_static("a=b; __Host-meshrmm-session=abc123; c=d"),
        );
        assert_eq!(token(&headers).as_deref(), Some("abc123"));
        assert_eq!(token(&HeaderMap::new()), None);
        let mut empty = HeaderMap::new();
        empty.insert(
            header::COOKIE,
            HeaderValue::from_static("__Host-meshrmm-session="),
        );
        assert_eq!(token(&empty), None);
    }

    #[test]
    fn cookies_are_host_only_secure_and_http_only() {
        let value = cookie("abc", 3600);
        assert_eq!(
            value,
            "__Host-meshrmm-session=abc; Path=/; Max-Age=3600; HttpOnly; Secure; SameSite=Lax"
        );
        assert!(clear_cookie().to_str().unwrap().contains("Max-Age=0"));
    }
}
