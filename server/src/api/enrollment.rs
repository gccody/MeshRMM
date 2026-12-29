//! Enrollment: a user issues a short-lived Agent installer, and the Agent it
//! installs redeems it for the device's credential.
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use meshrmm_protocol_types::DevicePlatform;
use sea_query::{Expr, ExprTrait, Func, Query};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{TokenAttempt, companies, deployment_tokens};
use crate::{
    agent_rollout,
    agents::{self, bearer_token, enrollment_token, hashes_match},
    audit::{self, Actor, Target},
    auth::Authorized,
    db::{
        Executor,
        tables::{AgentInstallTokens, Agents},
    },
    http::{ApiError, AppState, JsonBody},
    rbac::Permission,
    secrets::{new_token, token_hash},
    time::{MINUTE_MS, now_ms},
    users::new_id,
};

/// An installer works this long after it is issued, and an interrupted
/// install can redeem it again until then.
pub const INSTALLER_TTL_MS: i64 = 30 * MINUTE_MS;
pub(crate) const PLATFORMS: &[&str] = &["windows-x64", "windows-arm64", "macos", "linux"];
const MIN_REDEMPTION_KEY_LENGTH: usize = 32;
const MAX_REDEMPTION_KEY_LENGTH: usize = 128;
/// The capture settings a new Agent starts with.
const FRAMES_PER_SECOND: u32 = 60;
// The most an Agent uses (`MAX_VIDEO_BITRATE_BITS_PER_SECOND`); each session
// uses what its picture size and quality need, within it.
const BITRATE_BITS_PER_SECOND: u32 = 40_000_000;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstallerRequest {
    platform: String,
    /// The company the enrolled device joins, if any.
    #[serde(default)]
    company_id: Option<String>,
}

/// What the website embeds in the installer it downloads.
#[derive(Debug, Serialize)]
pub struct InstallerBootstrap {
    pub(crate) server: String,
    pub(crate) install_token: String,
    pub(crate) expires_at_unix_ms: i64,
}

/// The website can follow exactly this installer in its existing inventory
/// stream, even when several computers with the same name enroll together.
#[derive(Debug, Serialize)]
pub struct IssuedInstaller {
    device_id: String,
    issued_at_unix_ms: i64,
    #[serde(flatten)]
    pub(crate) bootstrap: InstallerBootstrap,
}

/// `POST /v1/agent-installers`: issues an installer token for one device.
pub async fn create(
    State(state): State<AppState>,
    actor: Authorized,
    JsonBody(request): JsonBody<InstallerRequest>,
) -> Result<(StatusCode, Json<IssuedInstaller>), ApiError> {
    actor.require(Permission::DevicesEnroll)?;
    if !PLATFORMS.contains(&request.platform.as_str()) {
        return Err(ApiError::bad_request(format!(
            "platform must be one of: {}",
            PLATFORMS.join(", ")
        )));
    }
    let mut transaction = state.database.begin().await?;
    let company_id = company_for(
        &actor,
        &mut transaction,
        Permission::DevicesEnroll,
        request.company_id.as_deref(),
    )
    .await?;
    let installer = issue(
        &state,
        &mut transaction,
        &actor.actor(),
        &actor.user.id,
        &request.platform,
        company_id.as_deref(),
        None,
    )
    .await?;
    transaction.commit().await?;
    Ok((StatusCode::CREATED, Json(installer)))
}

/// The company to act in under `permission`, which must exist and be in
/// reach. Someone limited to some companies acts only in them: what is in no
/// company is out of their reach.
pub(super) async fn company_for(
    actor: &Authorized,
    executor: &mut impl Executor,
    permission: Permission,
    company_id: Option<&str>,
) -> Result<Option<String>, ApiError> {
    match company_id {
        Some(company_id) => {
            let company_id = companies::ensure_exists(executor, company_id).await?;
            actor.require_company(permission, &company_id)?;
            Ok(Some(company_id))
        }
        None if !actor.everywhere(permission) => {
            Err(ApiError::bad_request("choose one of your companies").with_code("company_required"))
        }
        None => Ok(None),
    }
}

/// Makes an installer token for one device, for a user the caller checked.
/// `quick_support_id` names the support session whose computer it enrolls.
pub(crate) async fn issue(
    state: &AppState,
    transaction: &mut impl Executor,
    actor: &Actor,
    user_id: &str,
    platform: &str,
    company_id: Option<&str>,
    quick_support_id: Option<&str>,
) -> Result<IssuedInstaller, ApiError> {
    super::server_settings::require_address(state)?;
    let id = new_id();
    // Reserve the ID only. Until redemption there is no device to manage.
    let device_id = new_id();
    let token = new_token();
    let now = now_ms();
    let expires_at = now + INSTALLER_TTL_MS;
    transaction
        .execute(
            &Query::insert()
                .into_table(AgentInstallTokens::Table)
                .columns([
                    AgentInstallTokens::Id,
                    AgentInstallTokens::DeviceId,
                    AgentInstallTokens::TokenHash,
                    AgentInstallTokens::CreatedByUserId,
                    AgentInstallTokens::Platform,
                    AgentInstallTokens::CompanyId,
                    AgentInstallTokens::CreatedAt,
                    AgentInstallTokens::ExpiresAt,
                ])
                .values_panic([
                    id.as_str().into(),
                    device_id.as_str().into(),
                    token_hash(&token).into(),
                    user_id.into(),
                    platform.into(),
                    company_id.map(str::to_owned).into(),
                    now.into(),
                    expires_at.into(),
                ])
                .to_owned(),
        )
        .await?;
    let mut metadata = json!({ "platform": platform, "company_id": company_id });
    if let Some(quick_support_id) = quick_support_id {
        metadata["quick_support_id"] = json!(quick_support_id);
    }
    audit::record(
        transaction,
        actor,
        "agent_installer.issue",
        Target::agent_installer(&id),
        metadata,
    )
    .await?;
    Ok(IssuedInstaller {
        device_id,
        issued_at_unix_ms: now,
        bootstrap: InstallerBootstrap {
            server: state.config.public_origin(),
            install_token: token,
            expires_at_unix_ms: expires_at,
        },
    })
}

#[derive(Debug, Deserialize)]
pub struct RedeemRequest {
    /// The computer's name.
    name: String,
    /// A random secret the endpoint generated and keeps, so only it can
    /// redeem the installer again after an interrupted install.
    redemption_key: String,
    /// The operating system the Agent runs on.
    platform: DevicePlatform,
}

/// The Agent's configuration file.
#[derive(Debug, Serialize)]
pub struct AgentConfig {
    server: String,
    device_id: String,
    agent_token: String,
    frames_per_second: u32,
    bitrate_bits_per_second: u32,
    json_logs: bool,
}

#[derive(sqlx::FromRow)]
struct ClaimRow {
    id: String,
    created_by_user_id: String,
    device_id: String,
    company_id: Option<String>,
}

/// The device a redemption enrolls or recovers, and what it redeemed.
struct Claim {
    device_id: String,
    created_by_user_id: String,
    company_id: Option<String>,
    source: Source,
}

enum Source {
    Installer { id: String },
    DeploymentToken { id: String, name: String },
}

impl From<ClaimRow> for Claim {
    fn from(row: ClaimRow) -> Self {
        Self {
            device_id: row.device_id,
            created_by_user_id: row.created_by_user_id,
            company_id: row.company_id,
            source: Source::Installer { id: row.id },
        }
    }
}

impl From<deployment_tokens::Claim> for Claim {
    fn from(claim: deployment_tokens::Claim) -> Self {
        Self {
            device_id: claim.device_id,
            created_by_user_id: claim.created_by_user_id,
            company_id: Some(claim.company_id),
            source: Source::DeploymentToken {
                id: claim.token_id,
                name: claim.token_name,
            },
        }
    }
}

#[derive(sqlx::FromRow)]
struct ExistingAgent {
    auth_token_hash: String,
    deletion_requested_at: Option<i64>,
}

fn rejected() -> ApiError {
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        "the Agent installer is invalid, expired, or claimed by another computer",
    )
    .with_code("installer_rejected")
}

/// `POST /v1/agent-installers/redeem`, from the Agent installer with the
/// installer token as its bearer token. The first redemption claims the
/// installer for the computer and enrolls a device; redeeming again with the
/// same name and redemption key, until the installer expires, returns the
/// same credential.
///
/// The bearer token may instead be a deployment token, which enrolls a
/// device into its company for each computer that redeems it; see
/// [`deployment_tokens::claim`]. Every refusal, whichever token it was and
/// whyever, gets the same answer.
pub async fn redeem(
    State(state): State<AppState>,
    attempt: TokenAttempt,
    headers: HeaderMap,
    JsonBody(request): JsonBody<RedeemRequest>,
) -> Result<Json<AgentConfig>, ApiError> {
    let ip = attempt.ip;
    let install_token = bearer_token(&headers).ok_or_else(rejected)?.to_owned();
    let name = agents::normalize_name(&request.name).ok_or_else(|| {
        ApiError::bad_request(format!(
            "the computer name must be 1 to {} characters on one line",
            agents::MAX_NAME_CHARS
        ))
    })?;
    if !(MIN_REDEMPTION_KEY_LENGTH..=MAX_REDEMPTION_KEY_LENGTH)
        .contains(&request.redemption_key.len())
    {
        return Err(ApiError::bad_request(
            "the installer's redemption key is missing or invalid; download a new installer",
        ));
    }
    let installer_hash = token_hash(&install_token);
    let key_hash = token_hash(&request.redemption_key);
    let now = now_ms();
    let mut transaction = state.database.begin().await?;
    let claim: Claim =
        match claim_installer(&mut transaction, &installer_hash, &key_hash, &name, now).await? {
            Some(claim) => claim.into(),
            None => {
                deployment_tokens::claim(&mut transaction, &installer_hash, &key_hash, &name, now)
                    .await?
                    .ok_or_else(rejected)?
                    .into()
            }
        };
    let agent_token = enrollment_token(&install_token, &request.redemption_key);
    let agent_token_hash = token_hash(&agent_token);
    let recovered = enroll_device(
        &mut transaction,
        &claim,
        &name,
        request.platform,
        &agent_token_hash,
        now,
    )
    .await?;
    let (label, action, mut metadata) = match &claim.source {
        Source::Installer { id } => (
            "Agent installer",
            "agent_installer.redeem",
            json!({ "installer_id": id }),
        ),
        Source::DeploymentToken { id, name } => (
            "Deployment token",
            "deployment_token.redeem",
            json!({
                "deployment_token_id": id,
                "deployment_token_name": name,
                "company_id": claim.company_id,
            }),
        ),
    };
    metadata["issued_by_user_id"] = json!(claim.created_by_user_id);
    metadata["name"] = json!(name);
    metadata["platform"] = json!(request.platform);
    metadata["recovered"] = json!(recovered);
    audit::record(
        &mut transaction,
        &Actor {
            user_id: None,
            label: label.to_owned(),
            ip: Some(ip),
            api_token: None,
        },
        action,
        Target::device(&claim.device_id),
        metadata,
    )
    .await?;
    transaction.commit().await?;
    attempt.accepted(&state);
    tracing::info!(device_id = claim.device_id, recovered, "Agent enrolled");
    state.presence.refresh(&claim.device_id).await;
    // Also for a computer that asks again because the server stopped before
    // it got here.
    crate::automation::device_enrolled(&state, &claim.device_id).await;
    Ok(Json(AgentConfig {
        server: state.config.public_origin(),
        device_id: claim.device_id,
        agent_token,
        frames_per_second: FRAMES_PER_SECOND,
        bitrate_bits_per_second: BITRATE_BITS_PER_SECOND,
        json_logs: false,
    }))
}

/// Claims the installer for this computer, or finds the claim this computer
/// made earlier. `None` when no live installer has this hash and key.
async fn claim_installer(
    executor: &mut impl Executor,
    installer_hash: &str,
    key_hash: &str,
    name: &str,
    now: i64,
) -> Result<Option<ClaimRow>, ApiError> {
    executor
        .execute(
            &Query::update()
                .table(AgentInstallTokens::Table)
                .value(AgentInstallTokens::UsedAt, now)
                // An installer issued before the server upgrade can still
                // be valid, with no ID reserved yet.
                .value(
                    AgentInstallTokens::DeviceId,
                    Func::coalesce([Expr::col(AgentInstallTokens::DeviceId), Expr::val(new_id())]),
                )
                .value(AgentInstallTokens::ComputerName, name)
                .value(AgentInstallTokens::RedemptionKeyHash, key_hash)
                .and_where(Expr::col(AgentInstallTokens::TokenHash).eq(installer_hash))
                .and_where(Expr::col(AgentInstallTokens::ExpiresAt).gt(now))
                .and_where(Expr::col(AgentInstallTokens::UsedAt).is_null())
                .to_owned(),
        )
        .await?;
    // Claimed by this request just now, or earlier by this computer.
    Ok(executor
        .fetch_optional(
            &Query::select()
                .columns([
                    AgentInstallTokens::Id,
                    AgentInstallTokens::CreatedByUserId,
                    AgentInstallTokens::DeviceId,
                    AgentInstallTokens::CompanyId,
                ])
                .from(AgentInstallTokens::Table)
                .and_where(Expr::col(AgentInstallTokens::TokenHash).eq(installer_hash))
                .and_where(Expr::col(AgentInstallTokens::ExpiresAt).gt(now))
                .and_where(Expr::col(AgentInstallTokens::RedemptionKeyHash).eq(key_hash))
                .and_where(Expr::col(AgentInstallTokens::ComputerName).eq(name))
                .to_owned(),
        )
        .await?)
}

/// Adds the claimed device, or confirms the installer's credential still
/// belongs to it. Returns whether the device already existed.
async fn enroll_device(
    executor: &mut impl Executor,
    claim: &Claim,
    name: &str,
    platform: DevicePlatform,
    agent_token_hash: &str,
    now: i64,
) -> Result<bool, ApiError> {
    let existing: Option<ExistingAgent> = executor
        .fetch_optional(
            &Query::select()
                .columns([Agents::AuthTokenHash, Agents::DeletionRequestedAt])
                .from(Agents::Table)
                .and_where(Expr::col(Agents::Id).eq(claim.device_id.as_str()))
                .to_owned(),
        )
        .await?;
    let recovered = match existing {
        None => {
            executor
                .execute(
                    &Query::insert()
                        .into_table(Agents::Table)
                        .columns([
                            Agents::Id,
                            Agents::Name,
                            Agents::Platform,
                            Agents::AuthTokenHash,
                            Agents::CreatedByUserId,
                            Agents::CompanyId,
                            Agents::CreatedAt,
                            Agents::UpdatedAt,
                            Agents::RolloutBucket,
                        ])
                        .values_panic([
                            claim.device_id.as_str().into(),
                            name.into(),
                            platform.as_str().into(),
                            agent_token_hash.into(),
                            claim.created_by_user_id.as_str().into(),
                            claim.company_id.clone().into(),
                            now.into(),
                            now.into(),
                            i64::from(agent_rollout::bucket(&claim.device_id)).into(),
                        ])
                        .to_owned(),
                )
                .await?;
            crate::automation::policies::device_enrolling(executor, &claim.device_id, now).await?;
            false
        }
        // The credential was rotated or the device deleted since, so the
        // installer's credential no longer works.
        Some(agent)
            if agent.deletion_requested_at.is_none()
                && hashes_match(&agent.auth_token_hash, agent_token_hash) =>
        {
            true
        }
        Some(_) => return Err(rejected()),
    };
    Ok(recovered)
}
