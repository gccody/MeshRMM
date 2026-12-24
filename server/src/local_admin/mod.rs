//! Local administrator passwords: a managed local administrator account on
//! each device a policy covers, whose password the server generates,
//! keeps sealed with the instance key and rotates. See
//! docs/local-admin-passwords.md.
//!
//! A rotation is a two-phase commit, so a password that may be in force is
//! never lost:
//!
//! 1. The server generates a password, seals it, and commits it as the
//!    device's *pending* password (state `sent`) with a history row, before
//!    anything reaches the Agent. Only then is it sent.
//! 2. The Agent sets it and posts how it went, keeping the result on disk
//!    until the server takes it. A success promotes the pending password to
//!    the current one. A failure of the only attempt discards it: the
//!    current password is still in force.
//! 3. An attempt never answered (the connection dropped, the Agent
//!    restarted before it kept the result, or it took too long) leaves the
//!    outcome unknown: the pending password may be in force or not. Both
//!    are kept, the reveal shows both and says so, and the *same* password
//!    is sent again, after a reconnect or with backoff, until the Agent
//!    confirms it. Setting a password twice is harmless; a failure no longer
//!    discards it, since an earlier attempt may have set it.
//!
//! Only one rotation is in flight per device, so there are never more than
//! two candidate passwords for the managed account.
//!
//! When a policy moves on to another account, the one it managed before
//! keeps its last password, which nothing changes any more: it is kept as a
//! *former* account's until the account is managed again or someone
//! dismisses it.
pub mod policies;

use std::{collections::HashMap, time::Duration};

use meshrmm_protocol_types::{
    AgentCommand, DevicePlatform, LocalAdminAccount, LocalAdminPasswordRequest,
    LocalAdminPasswordResult, MAX_LOCAL_ADMIN_ERROR_CHARS, PasswordCharacterSet, generate_password,
};
use sea_query::{Expr, ExprTrait, LockType, OnConflict, Order, Query, SelectStatement};
use serde::Serialize;
use zeroize::Zeroizing;

use self::policies::{Management, Policy};
use crate::{
    db::{
        self, Executor,
        tables::{Agents, LocalAdminDevices, LocalAdminFormerAccounts, LocalAdminRotations, Users},
    },
    http::{ApiError, AppState},
    secrets::InstanceKey,
    targets,
    time::now_ms,
    users::new_id,
};

const PASS_INTERVAL: Duration = Duration::from_secs(60);
pub const HOUR_MS: i64 = 60 * 60 * 1000;
pub const DAY_MS: i64 = 24 * HOUR_MS;
/// How long an attempt may go unanswered before its outcome counts as
/// unknown and the password is sent again. Setting a password takes a
/// second; this covers an Agent busy installing updates.
pub const ANSWER_TIMEOUT_MS: i64 = 10 * 60 * 1000;
/// The wait after the first failure in a row, doubling to [`LAST_RETRY_MS`].
pub const FIRST_RETRY_MS: i64 = 15 * 60 * 1000;
pub const LAST_RETRY_MS: i64 = DAY_MS;
/// How many rotations a device's status lists.
pub const HISTORY_LIMIT: u64 = 25;
const MAX_ACCOUNT_CHARS: usize = 256;

/// How long to wait after `failures` failed or unanswered attempts in a row.
pub fn backoff(failures: i64) -> i64 {
    let doublings = (failures - 1).clamp(0, 16) as u32;
    Ord::min(FIRST_RETRY_MS.saturating_mul(1 << doublings), LAST_RETRY_MS)
}

/// Why a rotation started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// The device had no managed password yet.
    Initial,
    /// The policy's interval passed.
    Schedule,
    /// Someone asked.
    Manual,
    /// The policy's time after a reveal or a fill passed.
    AfterReveal,
    /// The policy covering the device changed what it sets, or another
    /// policy covers it now.
    PolicyChange,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::Schedule => "schedule",
            Self::Manual => "manual",
            Self::AfterReveal => "after_reveal",
            Self::PolicyChange => "policy_change",
        }
    }
}

/// The pending password's state.
pub const SENT: &str = "sent";
pub const UNKNOWN: &str = "unknown";

/// A device's row, as stored.
#[derive(Debug, Clone, Default, sqlx::FromRow)]
pub struct StateRow {
    pub device_id: String,
    pub account: Option<String>,
    /// Whether `account` is Windows's built-in Administrator.
    pub builtin: Option<bool>,
    pub password_encrypted: Option<Vec<u8>>,
    pub password_rotation_id: Option<String>,
    pub password_set_at: Option<i64>,
    pub policy_id: Option<String>,
    pub policy_revision: Option<i64>,
    pub pending_rotation_id: Option<String>,
    pub pending_password_encrypted: Option<Vec<u8>>,
    pub pending_state: Option<String>,
    pub pending_sent_at: Option<i64>,
    pub pending_account: Option<String>,
    pub pending_create: Option<bool>,
    pub pending_enable: Option<bool>,
    pub pending_policy_id: Option<String>,
    pub pending_policy_revision: Option<i64>,
    pub pending_revealed: Option<bool>,
    pub requested_at: Option<i64>,
    pub requested_by_user_id: Option<String>,
    pub rotate_after_reveal_at: Option<i64>,
    pub failures: i64,
    pub retry_at: Option<i64>,
    pub last_error: Option<String>,
}

fn state_select() -> SelectStatement {
    Query::select()
        .columns([
            LocalAdminDevices::DeviceId,
            LocalAdminDevices::Account,
            LocalAdminDevices::Builtin,
            LocalAdminDevices::PasswordEncrypted,
            LocalAdminDevices::PasswordRotationId,
            LocalAdminDevices::PasswordSetAt,
            LocalAdminDevices::PolicyId,
            LocalAdminDevices::PolicyRevision,
            LocalAdminDevices::PendingRotationId,
            LocalAdminDevices::PendingPasswordEncrypted,
            LocalAdminDevices::PendingState,
            LocalAdminDevices::PendingSentAt,
            LocalAdminDevices::PendingAccount,
            LocalAdminDevices::PendingCreate,
            LocalAdminDevices::PendingEnable,
            LocalAdminDevices::PendingPolicyId,
            LocalAdminDevices::PendingPolicyRevision,
            LocalAdminDevices::PendingRevealed,
            LocalAdminDevices::RequestedAt,
            LocalAdminDevices::RequestedByUserId,
            LocalAdminDevices::RotateAfterRevealAt,
            LocalAdminDevices::Failures,
            LocalAdminDevices::RetryAt,
            LocalAdminDevices::LastError,
        ])
        .from(LocalAdminDevices::Table)
        .to_owned()
}

/// The device's row, if it has one.
pub async fn state_of(
    executor: &mut impl Executor,
    device_id: &str,
) -> db::Result<Option<StateRow>> {
    executor
        .fetch_optional(
            &state_select()
                .and_where(Expr::col(LocalAdminDevices::DeviceId).eq(device_id))
                .to_owned(),
        )
        .await
}

/// The encryption context of a device's password, so a sealed value copied
/// to another device or rotation no longer opens.
fn context(device_id: &str, rotation_id: &str) -> String {
    format!("local-admin-password:{device_id}:{rotation_id}")
}

fn open(
    key: &InstanceKey,
    device_id: &str,
    rotation_id: &str,
    sealed: &[u8],
) -> Result<Zeroizing<String>, ApiError> {
    key.decrypt(&context(device_id, rotation_id), sealed)
        .and_then(|plain| {
            let plain = Zeroizing::new(plain);
            Ok(Zeroizing::new(String::from_utf8(plain.to_vec())?))
        })
        .map_err(|error| {
            // Why it didn't open, never what it holds.
            tracing::error!(device_id, rotation_id, error = %error, "could not open a local admin password");
            ApiError::internal()
        })
}

/// What happens next for a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    Nothing,
    /// Send the pending password again: its outcome is unknown.
    Resend,
    /// Start a rotation.
    Start(Reason),
}

/// What happens next for a device with `row` (none if it never had one)
/// under `policy` (none if no policy manages an account on it), at `now`.
pub fn decide(row: Option<&StateRow>, policy: Option<&Policy>, now: i64) -> Next {
    let due = |at: Option<i64>| at.is_none_or(|at| at <= now);
    if let Some(row) = row
        && row.pending_rotation_id.is_some()
    {
        // Whatever the policies say now: the device's password may be the
        // pending one until the Agent confirms it.
        return if due(row.retry_at) {
            Next::Resend
        } else {
            Next::Nothing
        };
    }
    let Some(policy) = policy else {
        return Next::Nothing;
    };
    let Some(row) = row else {
        return Next::Start(Reason::Initial);
    };
    // Asking clears the backoff; a manual rotation that failed is asked for
    // again, and waits like any other.
    let reason = if row.requested_at.is_some() {
        Reason::Manual
    } else if row.password_encrypted.is_none() {
        Reason::Initial
    } else if row.policy_id.as_deref() != Some(policy.id.as_str())
        || row.policy_revision != Some(policy.revision)
    {
        Reason::PolicyChange
    } else if row.rotate_after_reveal_at.is_some_and(|at| at <= now) {
        Reason::AfterReveal
    } else if row
        .password_set_at
        .is_none_or(|set| set.saturating_add(policy.rotation_days * DAY_MS) <= now)
    {
        Reason::Schedule
    } else {
        return Next::Nothing;
    };
    if due(row.retry_at) {
        Next::Start(reason)
    } else {
        Next::Nothing
    }
}

/// When the device's password is next rotated, by `policy`'s schedule or
/// after a reveal; `None` without a password.
pub fn next_rotation(row: &StateRow, policy: &Policy) -> Option<i64> {
    let scheduled = row
        .password_set_at?
        .saturating_add(policy.rotation_days * DAY_MS);
    Some(match row.rotate_after_reveal_at {
        Some(after) => Ord::min(after, scheduled),
        None => scheduled,
    })
}

/// Every device's platform, or only `only`'s.
async fn platforms(
    executor: &mut impl Executor,
    only: Option<&str>,
) -> db::Result<HashMap<String, DevicePlatform>> {
    let mut select = crate::agents::active();
    select.column(Agents::Platform);
    if let Some(id) = only {
        select.and_where(Expr::col(Agents::Id).eq(id));
    }
    let rows: Vec<(String, String)> = executor.fetch_all(&select).await?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, platform)| Some((id, DevicePlatform::parse(&platform)?)))
        .collect())
}

/// How a device is managed: the policy covering it, if any, and the
/// account it manages on the device, if any.
#[derive(Debug, Clone, Default)]
pub struct DeviceManagement {
    pub policy: Option<Policy>,
    pub account: Option<LocalAdminAccount>,
    pub platform: Option<DevicePlatform>,
}

/// How the device `device_id` is managed.
pub async fn management(
    executor: &mut impl Executor,
    device_id: &str,
) -> db::Result<DeviceManagement> {
    let policies = policies::load(executor, None, false).await?;
    let Some(device) = targets::device(executor, device_id).await? else {
        return Ok(DeviceManagement::default());
    };
    let platform = platforms(executor, Some(device_id))
        .await?
        .remove(device_id);
    let Some(platform) = platform else {
        return Ok(DeviceManagement::default());
    };
    Ok(match policies::resolve(&policies, &device, platform) {
        Management::NoPolicy => DeviceManagement {
            platform: Some(platform),
            ..DeviceManagement::default()
        },
        Management::NoAccount(policy) => DeviceManagement {
            policy: Some(policy.clone()),
            account: None,
            platform: Some(platform),
        },
        Management::Managed(policy, account) => DeviceManagement {
            policy: Some(policy.clone()),
            account: Some(account),
            platform: Some(platform),
        },
    })
}

/// Runs the engine until the returned task is aborted.
pub fn spawn(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval =
            tokio::time::interval_at(tokio::time::Instant::now() + PASS_INTERVAL, PASS_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            if let Err(error) = pass(&state, now_ms()).await {
                tracing::warn!(
                    error = format!("{error:#}"),
                    "local admin password pass failed"
                );
            }
        }
    })
}

/// One pass at `now`: starts the rotations due on connected devices, and
/// sends again the pending passwords whose outcome is unknown.
pub async fn pass(state: &AppState, now: i64) -> anyhow::Result<()> {
    let connected = state.agents.connected();
    if connected.is_empty() {
        return Ok(());
    }
    let mut database = &state.database;
    let policies = policies::load(&mut database, None, false).await?;
    let rows: Vec<StateRow> = database.fetch_all(&state_select()).await?;
    let mut rows = rows
        .into_iter()
        .map(|row| (row.device_id.clone(), row))
        .collect::<HashMap<_, _>>();
    let (devices, platforms) = if policies.iter().any(|policy| policy.enabled) {
        (
            targets::devices(&mut database, None).await?,
            platforms(&mut database, None).await?,
        )
    } else {
        (Vec::new(), HashMap::new())
    };
    let devices = targets::by_id(&devices);
    for device_id in connected {
        let row = rows.remove(&device_id);
        let managed = devices
            .get(device_id.as_str())
            .zip(platforms.get(&device_id))
            .and_then(
                |(device, platform)| match policies::resolve(&policies, device, *platform) {
                    Management::Managed(policy, account) => Some((policy, account)),
                    _ => None,
                },
            );
        let next = decide(
            row.as_ref(),
            managed.as_ref().map(|(policy, _)| *policy),
            now,
        );
        let acted = match (next, row, managed) {
            (Next::Resend, Some(row), _) => resend(state, &row, false, now).await,
            (Next::Start(reason), row, Some((policy, account))) => {
                start(
                    state,
                    &device_id,
                    row.as_ref(),
                    policy,
                    account,
                    reason,
                    now,
                )
                .await
            }
            _ => Ok(false),
        };
        if let Err(error) = acted {
            tracing::warn!(
                device_id,
                error = format!("{error:#}"),
                "could not rotate a local admin password"
            );
        }
    }
    Ok(())
}

/// Does what is due for one device now, if it is connected: after a manual
/// request, for one.
pub async fn evaluate(state: &AppState, device_id: &str, now: i64) -> anyhow::Result<bool> {
    if !state.agents.is_connected(device_id) {
        return Ok(false);
    }
    let mut database = &state.database;
    let managed = management(&mut database, device_id).await?;
    let row = state_of(&mut database, device_id).await?;
    let policy = managed
        .account
        .is_some()
        .then_some(managed.policy.as_ref())
        .flatten();
    match decide(row.as_ref(), policy, now) {
        Next::Resend => resend(state, row.as_ref().expect("a pending row"), false, now).await,
        Next::Start(reason) => {
            let (Some(policy), Some(account)) = (&managed.policy, managed.account) else {
                return Ok(false);
            };
            start(state, device_id, row.as_ref(), policy, account, reason, now).await
        }
        Next::Nothing => Ok(false),
    }
}

/// A device's Agent connected at `connected_at`. A pending password sent
/// before then was sent on a connection that is gone, so the Agent may
/// never answer it: it is sent again at once. Only reads unless there is
/// one. Rotations that came due while the device was offline start on the
/// next pass, within a minute.
pub async fn device_connected(state: &AppState, device_id: &str, connected_at: i64) {
    let row = match state_of(&mut &state.database, device_id).await {
        Ok(row) => row,
        Err(error) => {
            tracing::warn!(device_id, %error, "could not read the device's local admin password");
            return;
        }
    };
    let Some(row) = row.filter(|row| {
        row.pending_rotation_id.is_some()
            && row.pending_sent_at.is_some_and(|sent| sent < connected_at)
    }) else {
        return;
    };
    if let Err(error) = resend(state, &row, true, now_ms()).await {
        tracing::warn!(
            device_id,
            error = format!("{error:#}"),
            "could not send a local admin password again"
        );
    }
}

/// The account's name as stored: the name, or `None` for Windows's
/// built-in Administrator.
fn account_name(account: &LocalAdminAccount) -> Option<&str> {
    match account {
        LocalAdminAccount::BuiltinAdministrator => None,
        LocalAdminAccount::Named { name } => Some(name),
    }
}

/// Starts a rotation of `device_id`'s password under `policy`, if its Agent
/// can take the request: generates the password, commits it as pending,
/// then sends it. Returns whether it was sent.
#[allow(clippy::too_many_arguments)]
async fn start(
    state: &AppState,
    device_id: &str,
    row: Option<&StateRow>,
    policy: &Policy,
    account: LocalAdminAccount,
    reason: Reason,
    now: i64,
) -> anyhow::Result<bool> {
    // A place in the Agent's backlog first, so nothing is recorded for an
    // Agent that can't take it.
    let Ok(slot) = state.agents.reserve(device_id) else {
        return Ok(false);
    };
    let rotation_id = new_id();
    let password = Zeroizing::new(generate_password(
        usize::try_from(policy.password_length).unwrap_or_default(),
        policy.character_set,
        |buffer| getrandom::fill(buffer).expect("the operating system's random source failed"),
    ));
    let sealed = state
        .instance_key
        .encrypt(&context(device_id, &rotation_id), password.as_bytes());
    // Windows's built-in Administrator always exists.
    let create = policy.create_account && matches!(account, LocalAdminAccount::Named { .. });
    let requested_by = row
        .filter(|_| reason == Reason::Manual)
        .and_then(|row| row.requested_by_user_id.clone());
    let mut transaction = state.database.begin().await?;
    transaction
        .execute(
            &Query::insert()
                .into_table(LocalAdminDevices::Table)
                .columns([
                    LocalAdminDevices::DeviceId,
                    LocalAdminDevices::Failures,
                    LocalAdminDevices::UpdatedAt,
                ])
                .values_panic([device_id.into(), 0i64.into(), now.into()])
                .on_conflict(
                    OnConflict::column(LocalAdminDevices::DeviceId)
                        .do_nothing()
                        .to_owned(),
                )
                .to_owned(),
        )
        .await?;
    // Claimed only while nothing else is in flight.
    let claimed = transaction
        .execute(
            &Query::update()
                .table(LocalAdminDevices::Table)
                .value(LocalAdminDevices::PendingRotationId, rotation_id.as_str())
                .value(LocalAdminDevices::PendingPasswordEncrypted, sealed)
                .value(LocalAdminDevices::PendingState, SENT)
                .value(LocalAdminDevices::PendingSentAt, now)
                .value(
                    LocalAdminDevices::PendingAccount,
                    account_name(&account).map(str::to_owned),
                )
                .value(LocalAdminDevices::PendingCreate, create)
                .value(LocalAdminDevices::PendingEnable, policy.enable_account)
                .value(LocalAdminDevices::PendingPolicyId, policy.id.as_str())
                .value(LocalAdminDevices::PendingPolicyRevision, policy.revision)
                .value(LocalAdminDevices::PendingRevealed, false)
                .value(LocalAdminDevices::RequestedAt, Option::<i64>::None)
                .value(LocalAdminDevices::RequestedByUserId, Option::<String>::None)
                .value(LocalAdminDevices::RetryAt, now + ANSWER_TIMEOUT_MS)
                .value(LocalAdminDevices::UpdatedAt, now)
                .and_where(Expr::col(LocalAdminDevices::DeviceId).eq(device_id))
                .and_where(Expr::col(LocalAdminDevices::PendingRotationId).is_null())
                .to_owned(),
        )
        .await?;
    if claimed == 0 {
        return Ok(false);
    }
    transaction
        .execute(
            &Query::insert()
                .into_table(LocalAdminRotations::Table)
                .columns([
                    LocalAdminRotations::Id,
                    LocalAdminRotations::DeviceId,
                    LocalAdminRotations::Reason,
                    LocalAdminRotations::RequestedByUserId,
                    LocalAdminRotations::PolicyId,
                    LocalAdminRotations::Account,
                    LocalAdminRotations::Outcome,
                    LocalAdminRotations::Attempts,
                    LocalAdminRotations::StartedAt,
                ])
                .values_panic([
                    rotation_id.as_str().into(),
                    device_id.into(),
                    reason.as_str().into(),
                    requested_by.clone().into(),
                    policy.id.as_str().into(),
                    account_name(&account).map(str::to_owned).into(),
                    SENT.into(),
                    1i64.into(),
                    now.into(),
                ])
                .to_owned(),
        )
        .await?;
    transaction.commit().await?;
    let request = LocalAdminPasswordRequest {
        rotation_id: rotation_id.clone(),
        account,
        password: password.to_string(),
        create,
        enable: policy.enable_account,
    };
    if slot.send(AgentCommand::SetLocalAdminPassword { request }) {
        tracing::info!(
            device_id,
            rotation_id,
            reason = reason.as_str(),
            "sent a new local admin password"
        );
        return Ok(true);
    }
    // The connection closed before it took the request: the Agent never
    // saw this password, so it can't be in force.
    let asked_again = (reason == Reason::Manual).then_some(requested_by);
    withdraw(state, device_id, &rotation_id, asked_again, now).await?;
    Ok(false)
}

/// Undoes the rotation `rotation_id`, which the device never got, unless it
/// was sent again meanwhile: a password that may be in force stays. With
/// `asked_again`, a rotation someone (that user) asked for, it is asked for
/// again. Returns whether it was undone.
pub async fn withdraw(
    state: &AppState,
    device_id: &str,
    rotation_id: &str,
    asked_again: Option<Option<String>>,
    now: i64,
) -> db::Result<bool> {
    let mut transaction = state.database.begin().await?;
    let mut undo = Query::update();
    undo.table(LocalAdminDevices::Table);
    clear_pending(&mut undo);
    if let Some(requested_by) = asked_again {
        undo.value(LocalAdminDevices::RequestedAt, now)
            .value(LocalAdminDevices::RequestedByUserId, requested_by);
    }
    let undone = transaction
        .execute(
            &undo
                .value(LocalAdminDevices::RetryAt, Option::<i64>::None)
                .and_where(Expr::col(LocalAdminDevices::DeviceId).eq(device_id))
                .and_where(Expr::col(LocalAdminDevices::PendingRotationId).eq(rotation_id))
                // Sent again, it is `unknown`.
                .and_where(Expr::col(LocalAdminDevices::PendingState).eq(SENT))
                .to_owned(),
        )
        .await?;
    if undone == 0 {
        return Ok(false);
    }
    transaction
        .execute(
            &Query::delete()
                .from_table(LocalAdminRotations::Table)
                .and_where(Expr::col(LocalAdminRotations::Id).eq(rotation_id))
                .to_owned(),
        )
        .await?;
    transaction.commit().await?;
    Ok(true)
}

/// Clears the pending password's columns in `update`.
fn clear_pending(update: &mut sea_query::UpdateStatement) {
    update
        .value(LocalAdminDevices::PendingRotationId, Option::<String>::None)
        .value(
            LocalAdminDevices::PendingPasswordEncrypted,
            Option::<Vec<u8>>::None,
        )
        .value(LocalAdminDevices::PendingState, Option::<String>::None)
        .value(LocalAdminDevices::PendingSentAt, Option::<i64>::None)
        .value(LocalAdminDevices::PendingAccount, Option::<String>::None)
        .value(LocalAdminDevices::PendingCreate, Option::<bool>::None)
        .value(LocalAdminDevices::PendingEnable, Option::<bool>::None)
        .value(LocalAdminDevices::PendingPolicyId, Option::<String>::None)
        .value(
            LocalAdminDevices::PendingPolicyRevision,
            Option::<i64>::None,
        )
        .value(LocalAdminDevices::PendingRevealed, Option::<bool>::None);
}

/// Sends `row`'s pending password again, whose outcome is unknown: the
/// attempt before was never answered, or failed after one that wasn't.
/// `force` sends it though its retry isn't due (the Agent reconnected).
async fn resend(state: &AppState, row: &StateRow, force: bool, now: i64) -> anyhow::Result<bool> {
    let (Some(rotation_id), Some(sealed)) =
        (&row.pending_rotation_id, &row.pending_password_encrypted)
    else {
        return Ok(false);
    };
    let device_id = row.device_id.as_str();
    let Ok(slot) = state.agents.reserve(device_id) else {
        return Ok(false);
    };
    let password = open(&state.instance_key, device_id, rotation_id, sealed)
        .map_err(|_| anyhow::anyhow!("the pending password does not open"))?;
    // The attempt before counts as failed if nobody answered it.
    let unanswered = row.pending_sent_at.is_some();
    let failures = row.failures + i64::from(unanswered);
    let mut claim = Query::update();
    claim
        .table(LocalAdminDevices::Table)
        .value(LocalAdminDevices::PendingState, UNKNOWN)
        .value(LocalAdminDevices::PendingSentAt, now)
        .value(LocalAdminDevices::Failures, failures)
        .value(
            LocalAdminDevices::RetryAt,
            now + Ord::max(backoff(failures), ANSWER_TIMEOUT_MS),
        )
        .value(LocalAdminDevices::UpdatedAt, now)
        .and_where(Expr::col(LocalAdminDevices::DeviceId).eq(device_id))
        .and_where(Expr::col(LocalAdminDevices::PendingRotationId).eq(rotation_id.as_str()));
    if !force {
        claim.and_where(
            Expr::col(LocalAdminDevices::RetryAt)
                .is_null()
                .or(Expr::col(LocalAdminDevices::RetryAt).lte(now)),
        );
    }
    let mut transaction = state.database.begin().await?;
    if transaction.execute(&claim).await? == 0 {
        return Ok(false);
    }
    let mut history = Query::update();
    history
        .table(LocalAdminRotations::Table)
        .value(LocalAdminRotations::Outcome, UNKNOWN)
        .value(
            LocalAdminRotations::Attempts,
            Expr::col(LocalAdminRotations::Attempts).add(1),
        )
        .and_where(Expr::col(LocalAdminRotations::Id).eq(rotation_id.as_str()));
    if unanswered && row.pending_state.as_deref() == Some(SENT) {
        history.value(
            LocalAdminRotations::Error,
            "The device didn't answer; sending the same password again.",
        );
    }
    transaction.execute(&history).await?;
    transaction.commit().await?;
    let account = match &row.pending_account {
        Some(name) => LocalAdminAccount::Named { name: name.clone() },
        None => LocalAdminAccount::BuiltinAdministrator,
    };
    let request = LocalAdminPasswordRequest {
        rotation_id: rotation_id.clone(),
        account,
        password: password.to_string(),
        create: row.pending_create.unwrap_or(false),
        enable: row.pending_enable.unwrap_or(false),
    };
    let sent = slot.send(AgentCommand::SetLocalAdminPassword { request });
    if sent {
        tracing::info!(
            device_id,
            rotation_id,
            "sent a local admin password again, whose outcome was unknown"
        );
    }
    Ok(sent)
}

/// Text from the Agent as the database can store it, cut to `max` chars.
fn storable(text: &str, max: usize) -> String {
    text.replace('\0', "\u{fffd}").chars().take(max).collect()
}

/// An account of a device whose policy managed it before another, with its
/// last password.
#[derive(sqlx::FromRow)]
struct FormerRow {
    rotation_id: String,
    account: String,
    builtin: bool,
    password_encrypted: Vec<u8>,
    password_set_at: i64,
    replaced_at: i64,
}

/// The device's former accounts, the latest first.
async fn former_accounts(
    executor: &mut impl Executor,
    device_id: &str,
) -> db::Result<Vec<FormerRow>> {
    executor
        .fetch_all(
            &Query::select()
                .columns([
                    LocalAdminFormerAccounts::RotationId,
                    LocalAdminFormerAccounts::Account,
                    LocalAdminFormerAccounts::Builtin,
                    LocalAdminFormerAccounts::PasswordEncrypted,
                    LocalAdminFormerAccounts::PasswordSetAt,
                    LocalAdminFormerAccounts::ReplacedAt,
                ])
                .from(LocalAdminFormerAccounts::Table)
                .and_where(Expr::col(LocalAdminFormerAccounts::DeviceId).eq(device_id))
                .order_by(LocalAdminFormerAccounts::ReplacedAt, Order::Desc)
                .order_by(LocalAdminFormerAccounts::RotationId, Order::Asc)
                .to_owned(),
        )
        .await
}

/// Whether two accounts of a device are the same one: both Windows's
/// built-in Administrator, whatever it was renamed to, or of one name, whose
/// case Windows ignores.
fn same_account(a: (&str, bool), b: (&str, bool), windows: bool) -> bool {
    (a.1 && b.1) || a.0 == b.0 || (windows && a.0.to_lowercase() == b.0.to_lowercase())
}

/// Before the password of `account` becomes `row`'s current one: keeps the
/// one it replaces if that is another account's, and forgets the one kept
/// for `account` from an earlier time, which it no longer has.
async fn keep_former(
    executor: &mut impl Executor,
    row: &StateRow,
    account: &str,
    builtin: bool,
    now: i64,
) -> db::Result<()> {
    let device_id = row.device_id.as_str();
    let windows = platforms(executor, Some(device_id)).await?.get(device_id)
        == Some(&DevicePlatform::Windows);
    for former in former_accounts(executor, device_id).await? {
        if same_account(
            (&former.account, former.builtin),
            (account, builtin),
            windows,
        ) {
            forget_former(executor, device_id, &former.rotation_id).await?;
        }
    }
    let (Some(rotation_id), Some(sealed), Some(before)) = (
        &row.password_rotation_id,
        &row.password_encrypted,
        &row.account,
    ) else {
        return Ok(());
    };
    let before_builtin = row.builtin.unwrap_or(false);
    if same_account((before, before_builtin), (account, builtin), windows) {
        return Ok(());
    }
    executor
        .execute(
            &Query::insert()
                .into_table(LocalAdminFormerAccounts::Table)
                .columns([
                    LocalAdminFormerAccounts::RotationId,
                    LocalAdminFormerAccounts::DeviceId,
                    LocalAdminFormerAccounts::Account,
                    LocalAdminFormerAccounts::Builtin,
                    LocalAdminFormerAccounts::PasswordEncrypted,
                    LocalAdminFormerAccounts::PasswordSetAt,
                    LocalAdminFormerAccounts::ReplacedAt,
                ])
                .values_panic([
                    rotation_id.as_str().into(),
                    device_id.into(),
                    before.as_str().into(),
                    before_builtin.into(),
                    sealed.clone().into(),
                    row.password_set_at.unwrap_or(now).into(),
                    now.into(),
                ])
                .to_owned(),
        )
        .await?;
    Ok(())
}

/// Forgets the password of the device's former account that `rotation_id`
/// set. Returns whether there was one.
pub async fn forget_former(
    executor: &mut impl Executor,
    device_id: &str,
    rotation_id: &str,
) -> db::Result<bool> {
    let forgotten = executor
        .execute(
            &Query::delete()
                .from_table(LocalAdminFormerAccounts::Table)
                .and_where(Expr::col(LocalAdminFormerAccounts::RotationId).eq(rotation_id))
                .and_where(Expr::col(LocalAdminFormerAccounts::DeviceId).eq(device_id))
                .to_owned(),
        )
        .await?;
    Ok(forgotten > 0)
}

/// Takes the Agent's result for the rotation `rotation_id` of `device_id`.
/// Returns `false` for a rotation the device never had.
pub async fn result_reported(
    state: &AppState,
    device_id: &str,
    rotation_id: &str,
    result: LocalAdminPasswordResult,
    now: i64,
) -> Result<bool, ApiError> {
    let mut transaction = state.database.begin().await?;
    // Held until this is decided: sending the password again meanwhile would
    // make a failure's pending password one that may be in force.
    let row: Option<StateRow> = transaction
        .fetch_optional(
            &state_select()
                .and_where(Expr::col(LocalAdminDevices::DeviceId).eq(device_id))
                .lock(LockType::Update)
                .to_owned(),
        )
        .await?;
    let row = row.filter(|row| row.pending_rotation_id.as_deref() == Some(rotation_id));
    let Some(row) = row else {
        drop(transaction);
        // Answered before (the Agent sends again a result whose answer it
        // never got), or never sent to this device.
        let known: Option<(String,)> = state
            .database
            .fetch_optional(
                &Query::select()
                    .column(LocalAdminRotations::Id)
                    .from(LocalAdminRotations::Table)
                    .and_where(Expr::col(LocalAdminRotations::Id).eq(rotation_id))
                    .and_where(Expr::col(LocalAdminRotations::DeviceId).eq(device_id))
                    .to_owned(),
            )
            .await?;
        return Ok(known.is_some());
    };
    let rotation = Expr::col(LocalAdminDevices::PendingRotationId).eq(rotation_id);
    match result {
        LocalAdminPasswordResult::Set { account } => {
            let account = storable(&account, MAX_ACCOUNT_CHARS);
            let builtin = row.pending_account.is_none();
            keep_former(&mut transaction, &row, &account, builtin, now).await?;
            let mut promote = Query::update();
            promote
                .table(LocalAdminDevices::Table)
                .value(LocalAdminDevices::Account, account.as_str())
                .value(LocalAdminDevices::Builtin, builtin)
                .value(
                    LocalAdminDevices::PasswordEncrypted,
                    row.pending_password_encrypted.clone(),
                )
                .value(LocalAdminDevices::PasswordRotationId, rotation_id)
                .value(LocalAdminDevices::PasswordSetAt, now)
                .value(LocalAdminDevices::PolicyId, row.pending_policy_id.clone())
                .value(
                    LocalAdminDevices::PolicyRevision,
                    row.pending_policy_revision,
                )
                .value(LocalAdminDevices::Failures, 0i64)
                .value(LocalAdminDevices::RetryAt, Option::<i64>::None)
                .value(LocalAdminDevices::LastError, Option::<String>::None)
                .value(LocalAdminDevices::UpdatedAt, now);
            // A password nobody has seen needs no rotation after a reveal;
            // one a reveal or fill showed while it was pending still does.
            if row.pending_revealed != Some(true) {
                promote.value(LocalAdminDevices::RotateAfterRevealAt, Option::<i64>::None);
            }
            clear_pending(&mut promote);
            transaction
                .execute(
                    &promote
                        .and_where(Expr::col(LocalAdminDevices::DeviceId).eq(device_id))
                        .and_where(rotation)
                        .to_owned(),
                )
                .await?;
            transaction
                .execute(
                    &Query::update()
                        .table(LocalAdminRotations::Table)
                        .value(LocalAdminRotations::Outcome, "set")
                        .value(LocalAdminRotations::Account, account.as_str())
                        .value(LocalAdminRotations::Error, Option::<String>::None)
                        .value(LocalAdminRotations::FinishedAt, now)
                        .and_where(Expr::col(LocalAdminRotations::Id).eq(rotation_id))
                        .to_owned(),
                )
                .await?;
            tracing::info!(device_id, rotation_id, "a local admin password was set");
        }
        LocalAdminPasswordResult::Failed { error } => {
            let error = storable(&error, MAX_LOCAL_ADMIN_ERROR_CHARS);
            let failures = row.failures + 1;
            let mut update = Query::update();
            update
                .table(LocalAdminDevices::Table)
                .value(LocalAdminDevices::Failures, failures)
                .value(LocalAdminDevices::RetryAt, now + backoff(failures))
                .value(LocalAdminDevices::LastError, error.as_str())
                .value(LocalAdminDevices::UpdatedAt, now);
            let mut history = Query::update();
            history
                .table(LocalAdminRotations::Table)
                .value(LocalAdminRotations::Error, error.as_str());
            if row.pending_state.as_deref() == Some(SENT) {
                // Its only attempt failed: the current password is still
                // the one in force. One someone asked for is asked for
                // again, to try after the backoff.
                clear_pending(&mut update);
                let asked: Option<(String, Option<String>, i64)> = transaction
                    .fetch_optional(
                        &Query::select()
                            .columns([
                                LocalAdminRotations::Reason,
                                LocalAdminRotations::RequestedByUserId,
                                LocalAdminRotations::StartedAt,
                            ])
                            .from(LocalAdminRotations::Table)
                            .and_where(Expr::col(LocalAdminRotations::Id).eq(rotation_id))
                            .to_owned(),
                    )
                    .await?;
                if let Some((reason, requested_by, started_at)) = asked
                    && reason == Reason::Manual.as_str()
                {
                    update
                        .value(LocalAdminDevices::RequestedAt, started_at)
                        .value(LocalAdminDevices::RequestedByUserId, requested_by);
                }
                history
                    .value(LocalAdminRotations::Outcome, "failed")
                    .value(LocalAdminRotations::FinishedAt, now);
                tracing::warn!(
                    device_id,
                    rotation_id,
                    error,
                    "a local admin password was not set"
                );
            } else {
                // An earlier attempt may have set it: keep it, and send it
                // again. This attempt was answered.
                update.value(LocalAdminDevices::PendingSentAt, Option::<i64>::None);
                tracing::warn!(
                    device_id,
                    rotation_id,
                    error,
                    "a local admin password whose outcome is unknown was not set again"
                );
            }
            transaction
                .execute(
                    &update
                        .and_where(Expr::col(LocalAdminDevices::DeviceId).eq(device_id))
                        .and_where(rotation)
                        .to_owned(),
                )
                .await?;
            transaction
                .execute(
                    &history
                        .and_where(Expr::col(LocalAdminRotations::Id).eq(rotation_id))
                        .to_owned(),
                )
                .await?;
        }
    }
    transaction.commit().await?;
    Ok(true)
}

/// A password a reveal shows.
#[derive(Serialize)]
pub struct RevealedPassword {
    pub rotation_id: String,
    /// The account's name on the device; `None` for a pending password for
    /// Windows's built-in Administrator before its Agent reported its name.
    pub account: Option<String>,
    pub password: String,
    /// `current` (the Agent confirmed it), `pending` (sent, not confirmed)
    /// or `former` (the last one of an account managed before).
    pub state: &'static str,
    /// When it was set, or for a pending one, last sent.
    pub since: Option<i64>,
}

impl Drop for RevealedPassword {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.password);
    }
}

/// What a reveal shows: the confirmed password, the pending one while it
/// may be in force, and those of the accounts managed before. With a
/// confirmed and a pending one, either may be the one the device has.
#[derive(Serialize)]
pub struct Revealed {
    pub passwords: Vec<RevealedPassword>,
    /// Whether the device may have either password: a rotation was sent and
    /// not confirmed.
    pub in_doubt: bool,
    /// When the password will be rotated because of this reveal, if its
    /// policy says so.
    pub rotate_at: Option<i64>,
}

/// The device's passwords, opened, for a reveal or a fill. Records that
/// they were shown: with `after_hours`, the device's password is rotated
/// that long after `now` (or sooner, if a reveal before asked for that).
/// `None` when the device has no managed password.
pub async fn reveal(
    executor: &mut impl Executor,
    key: &InstanceKey,
    device_id: &str,
    after_hours: Option<i64>,
    now: i64,
) -> Result<Option<Revealed>, ApiError> {
    let Some(row) = state_of(executor, device_id).await? else {
        return Ok(None);
    };
    let mut passwords = Vec::new();
    if let (Some(rotation_id), Some(sealed)) = (&row.password_rotation_id, &row.password_encrypted)
    {
        passwords.push(RevealedPassword {
            rotation_id: rotation_id.clone(),
            account: row.account.clone(),
            password: open(key, device_id, rotation_id, sealed)?.to_string(),
            state: "current",
            since: row.password_set_at,
        });
    }
    if let (Some(rotation_id), Some(sealed)) =
        (&row.pending_rotation_id, &row.pending_password_encrypted)
    {
        passwords.push(RevealedPassword {
            rotation_id: rotation_id.clone(),
            account: row.pending_account.clone(),
            password: open(key, device_id, rotation_id, sealed)?.to_string(),
            state: "pending",
            since: row.pending_sent_at,
        });
    }
    for former in former_accounts(executor, device_id).await? {
        // One that doesn't open is logged, and mustn't hide the others.
        let Ok(password) = open(
            key,
            device_id,
            &former.rotation_id,
            &former.password_encrypted,
        ) else {
            continue;
        };
        passwords.push(RevealedPassword {
            rotation_id: former.rotation_id,
            account: Some(former.account),
            password: password.to_string(),
            state: "former",
            since: Some(former.password_set_at),
        });
    }
    if passwords.is_empty() {
        return Ok(None);
    }
    let rotate_at = shown(executor, &row, after_hours, now).await?;
    Ok(Some(Revealed {
        in_doubt: row.pending_rotation_id.is_some(),
        passwords,
        rotate_at,
    }))
}

/// Records that `row`'s passwords were shown or filled at `now`: with
/// `after_hours`, the password is rotated that long after (or sooner, if
/// an earlier reveal asked for that), and a pending password that becomes
/// current is rotated then too. Returns when.
async fn shown(
    executor: &mut impl Executor,
    row: &StateRow,
    after_hours: Option<i64>,
    now: i64,
) -> db::Result<Option<i64>> {
    let rotate_at = after_hours.map(|hours| {
        let at = now.saturating_add(hours * HOUR_MS);
        row.rotate_after_reveal_at
            .map_or(at, |before| Ord::min(before, at))
    });
    let mut update = Query::update();
    update
        .table(LocalAdminDevices::Table)
        .value(LocalAdminDevices::UpdatedAt, now)
        .and_where(Expr::col(LocalAdminDevices::DeviceId).eq(row.device_id.as_str()));
    if let Some(at) = rotate_at {
        update.value(LocalAdminDevices::RotateAfterRevealAt, at);
    }
    if row.pending_rotation_id.is_some() {
        update.value(LocalAdminDevices::PendingRevealed, true);
    }
    executor.execute(&update).await?;
    Ok(rotate_at)
}

/// Asks for `device_id`'s password to be rotated now: by the next pass, or
/// by [`evaluate`] at once. A pending password whose outcome is unknown is
/// sent again instead. Refused while a rotation waits for its answer.
pub async fn request_rotation(
    executor: &mut impl Executor,
    device_id: &str,
    user_id: &str,
    now: i64,
) -> Result<(), ApiError> {
    let row = state_of(executor, device_id).await?;
    match row.as_ref().and_then(|row| row.pending_state.as_deref()) {
        Some(SENT) => {
            return Err(ApiError::conflict(
                "a rotation was just sent to the device; wait for its answer",
            )
            .with_code("rotation_in_progress"));
        }
        Some(_) => {
            executor
                .execute(
                    &Query::update()
                        .table(LocalAdminDevices::Table)
                        .value(LocalAdminDevices::RetryAt, now)
                        .value(LocalAdminDevices::UpdatedAt, now)
                        .and_where(Expr::col(LocalAdminDevices::DeviceId).eq(device_id))
                        .to_owned(),
                )
                .await?;
            return Ok(());
        }
        None => {}
    }
    executor
        .execute(
            &Query::insert()
                .into_table(LocalAdminDevices::Table)
                .columns([
                    LocalAdminDevices::DeviceId,
                    LocalAdminDevices::RequestedAt,
                    LocalAdminDevices::RequestedByUserId,
                    LocalAdminDevices::Failures,
                    LocalAdminDevices::RetryAt,
                    LocalAdminDevices::UpdatedAt,
                ])
                .values_panic([
                    device_id.into(),
                    now.into(),
                    user_id.into(),
                    0i64.into(),
                    Option::<i64>::None.into(),
                    now.into(),
                ])
                .on_conflict(
                    // Someone asked: no backoff holds it.
                    OnConflict::column(LocalAdminDevices::DeviceId)
                        .update_columns([
                            LocalAdminDevices::RequestedAt,
                            LocalAdminDevices::RequestedByUserId,
                            LocalAdminDevices::RetryAt,
                            LocalAdminDevices::UpdatedAt,
                        ])
                        .to_owned(),
                )
                .to_owned(),
        )
        .await?;
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct PolicyRef {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct UserRef {
    pub user_id: String,
    pub name: String,
}

/// A rotation as a device's status lists it.
#[derive(Debug, Clone, Serialize)]
pub struct Rotation {
    pub id: String,
    pub reason: String,
    pub requested_by: Option<UserRef>,
    pub account: Option<String>,
    /// `sent`, `unknown`, `set` or `failed`.
    pub outcome: String,
    pub error: Option<String>,
    pub attempts: i64,
    pub started_at: i64,
    pub finished_at: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct RotationRow {
    id: String,
    reason: String,
    requested_by_user_id: Option<String>,
    requested_by_name: Option<String>,
    account: Option<String>,
    outcome: String,
    error: Option<String>,
    attempts: i64,
    started_at: i64,
    finished_at: Option<i64>,
}

/// The device's latest rotations, newest first.
pub async fn history(executor: &mut impl Executor, device_id: &str) -> db::Result<Vec<Rotation>> {
    let column = |column| (LocalAdminRotations::Table, column);
    let rows: Vec<RotationRow> = executor
        .fetch_all(
            &Query::select()
                .columns([
                    column(LocalAdminRotations::Id),
                    column(LocalAdminRotations::Reason),
                    column(LocalAdminRotations::RequestedByUserId),
                    column(LocalAdminRotations::Account),
                    column(LocalAdminRotations::Outcome),
                    column(LocalAdminRotations::Error),
                    column(LocalAdminRotations::Attempts),
                    column(LocalAdminRotations::StartedAt),
                    column(LocalAdminRotations::FinishedAt),
                ])
                .expr_as(
                    Expr::cust("COALESCE(NULLIF(users.display_name, ''), users.email)"),
                    "requested_by_name",
                )
                .from(LocalAdminRotations::Table)
                .left_join(
                    Users::Table,
                    Expr::col((Users::Table, Users::Id))
                        .equals(column(LocalAdminRotations::RequestedByUserId)),
                )
                .and_where(Expr::col(column(LocalAdminRotations::DeviceId)).eq(device_id))
                .order_by(column(LocalAdminRotations::StartedAt), Order::Desc)
                .order_by(column(LocalAdminRotations::Id), Order::Desc)
                .limit(HISTORY_LIMIT)
                .to_owned(),
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| Rotation {
            requested_by: row.requested_by_user_id.map(|user_id| UserRef {
                user_id,
                name: row.requested_by_name.unwrap_or_default(),
            }),
            id: row.id,
            reason: row.reason,
            account: row.account,
            outcome: row.outcome,
            error: row.error,
            attempts: row.attempts,
            started_at: row.started_at,
            finished_at: row.finished_at,
        })
        .collect())
}

/// The pending password, as a device's status shows it.
#[derive(Debug, Clone, Serialize)]
pub struct Pending {
    pub rotation_id: String,
    /// `sent` or `unknown`.
    pub state: String,
    pub account: Option<String>,
    pub sent_at: Option<i64>,
}

/// An account the device's policy managed before another, which still has
/// its last password.
#[derive(Debug, Clone, Serialize)]
pub struct FormerAccount {
    pub rotation_id: String,
    pub account: String,
    pub set_at: i64,
    /// When another account's password took its place.
    pub replaced_at: i64,
}

/// A device's managed local administrator password, without the password.
#[derive(Debug, Clone, Serialize)]
pub struct Status {
    /// Whether a policy manages an account on the device.
    pub managed: bool,
    /// Why not: `no_policy`, or `no_account` (the policy covering it
    /// manages no macOS or Linux account).
    pub unmanaged_reason: Option<&'static str>,
    pub policy: Option<PolicyRef>,
    pub platform: Option<DevicePlatform>,
    /// The account the policy manages (`None` for Windows's built-in
    /// Administrator).
    pub policy_account: Option<String>,
    pub character_set: Option<PasswordCharacterSet>,
    /// The account the current password is set on.
    pub account: Option<String>,
    pub has_password: bool,
    pub set_at: Option<i64>,
    pub next_rotation_at: Option<i64>,
    pub pending: Option<Pending>,
    pub requested_at: Option<i64>,
    pub rotate_after_reveal_at: Option<i64>,
    pub failures: i64,
    pub retry_at: Option<i64>,
    pub last_error: Option<String>,
    pub former_accounts: Vec<FormerAccount>,
    pub history: Vec<Rotation>,
}

/// The device's status.
pub async fn status(executor: &mut impl Executor, device_id: &str) -> db::Result<Status> {
    let managed = management(executor, device_id).await?;
    let row = state_of(executor, device_id).await?.unwrap_or_default();
    let history = history(executor, device_id).await?;
    let former_accounts = former_accounts(executor, device_id)
        .await?
        .into_iter()
        .map(|former| FormerAccount {
            rotation_id: former.rotation_id,
            account: former.account,
            set_at: former.password_set_at,
            replaced_at: former.replaced_at,
        })
        .collect();
    let next_rotation_at = managed
        .policy
        .as_ref()
        .filter(|_| managed.account.is_some())
        .and_then(|policy| next_rotation(&row, policy));
    Ok(Status {
        managed: managed.account.is_some(),
        unmanaged_reason: match (&managed.policy, &managed.account) {
            (None, _) => Some("no_policy"),
            (Some(_), None) => Some("no_account"),
            _ => None,
        },
        policy: managed.policy.as_ref().map(|policy| PolicyRef {
            id: policy.id.clone(),
            name: policy.name.clone(),
        }),
        platform: managed.platform,
        policy_account: managed
            .account
            .as_ref()
            .and_then(account_name)
            .map(str::to_owned),
        character_set: managed.policy.as_ref().map(|policy| policy.character_set),
        account: row.account.clone(),
        has_password: row.password_encrypted.is_some(),
        set_at: row.password_set_at,
        next_rotation_at,
        pending: row.pending_rotation_id.clone().map(|rotation_id| Pending {
            rotation_id,
            state: row.pending_state.clone().unwrap_or_default(),
            account: row.pending_account.clone(),
            sent_at: row.pending_sent_at,
        }),
        requested_at: row.requested_at,
        rotate_after_reveal_at: row.rotate_after_reveal_at,
        failures: row.failures,
        retry_at: row.retry_at,
        last_error: row.last_error,
        former_accounts,
        history,
    })
}

/// A managed password a remote session may fill, as the viewer's key menu
/// lists it: the current one, and the pending one while it may be in force.
pub struct Fillable {
    pub rotation_id: String,
    /// The account as the device's prompts take it: `.\name` on Windows,
    /// for a local account, and the name elsewhere.
    pub username: String,
    pub pending: bool,
}

/// The managed account `name` as a device's prompts take it: `.\name` on
/// Windows, where `None` is the built-in Administrator, and the name
/// elsewhere.
fn fill_username(name: Option<&str>, windows: bool) -> String {
    let name = name.unwrap_or("Administrator");
    if windows {
        format!(".\\{name}")
    } else {
        name.to_owned()
    }
}

/// The device's managed passwords a session may fill, with their accounts
/// named for a Windows device when `windows`.
pub async fn fillable(
    executor: &mut impl Executor,
    device_id: &str,
    windows: bool,
) -> db::Result<Vec<Fillable>> {
    let Some(row) = state_of(executor, device_id).await? else {
        return Ok(Vec::new());
    };
    let username = |name: Option<&str>| fill_username(name, windows);
    let mut fillable = Vec::new();
    if let Some(rotation_id) = &row.password_rotation_id {
        fillable.push(Fillable {
            rotation_id: rotation_id.clone(),
            username: username(row.account.as_deref()),
            pending: false,
        });
    }
    if let Some(rotation_id) = &row.pending_rotation_id {
        fillable.push(Fillable {
            rotation_id: rotation_id.clone(),
            username: username(row.pending_account.as_deref().or(row.account.as_deref())),
            pending: true,
        });
    }
    Ok(fillable)
}

/// A managed password opened to fill it.
pub struct Opened {
    pub username: String,
    pub password: Zeroizing<String>,
    pub pending: bool,
}

/// The rotation `rotation_id`'s password of `device_id`, opened to fill it,
/// with its username; `None` unless it is the device's current or pending
/// one. Records the fill as a reveal does: with `after_hours`, the password
/// is rotated that long after. The username is named for a Windows device
/// when `windows`.
pub async fn open_for_fill(
    executor: &mut impl Executor,
    key: &InstanceKey,
    device_id: &str,
    rotation_id: &str,
    windows: bool,
    after_hours: Option<i64>,
    now: i64,
) -> Result<Option<Opened>, ApiError> {
    let Some(row) = state_of(executor, device_id).await? else {
        return Ok(None);
    };
    let username = |name: Option<&str>| fill_username(name, windows);
    let opened = if row.password_rotation_id.as_deref() == Some(rotation_id)
        && let Some(sealed) = &row.password_encrypted
    {
        Opened {
            username: username(row.account.as_deref()),
            password: open(key, device_id, rotation_id, sealed)?,
            pending: false,
        }
    } else if row.pending_rotation_id.as_deref() == Some(rotation_id)
        && let Some(sealed) = &row.pending_password_encrypted
    {
        Opened {
            username: username(row.pending_account.as_deref().or(row.account.as_deref())),
            password: open(key, device_id, rotation_id, sealed)?,
            pending: true,
        }
    } else {
        return Ok(None);
    };
    shown(executor, &row, after_hours, now).await?;
    Ok(Some(opened))
}

#[cfg(test)]
mod tests {
    use meshrmm_protocol_types::PasswordCharacterSet;

    use super::*;
    use crate::targets::Target;

    #[test]
    fn the_same_account_is_known_by_any_name_it_has() {
        let named = |name| (name, false);
        assert!(same_account(named("ann"), named("ann"), false));
        assert!(same_account(named("Ann"), named("ann"), true));
        assert!(!same_account(named("Ann"), named("ann"), false));
        // The built-in Administrator, renamed.
        assert!(same_account(("Administrator", true), ("root0", true), true));
        // A policy that names it.
        assert!(same_account(
            ("Administrator", true),
            named("administrator"),
            true
        ));
        assert!(!same_account(("Administrator", true), named("ann"), true));
    }

    fn policy() -> Policy {
        Policy {
            id: "p".into(),
            name: "p".into(),
            position: 0,
            enabled: true,
            target: Target::All,
            target_names: None,
            windows_account: None,
            unix_account: None,
            create_account: false,
            enable_account: false,
            password_length: 20,
            character_set: PasswordCharacterSet::Complex,
            rotation_days: 30,
            rotate_after_reveal_hours: Some(8),
            revision: 2,
            created_at: 0,
            updated_at: 0,
        }
    }

    fn set_at(at: i64) -> StateRow {
        StateRow {
            device_id: "d".into(),
            password_encrypted: Some(vec![1]),
            password_rotation_id: Some("r".into()),
            password_set_at: Some(at),
            policy_id: Some("p".into()),
            policy_revision: Some(2),
            ..StateRow::default()
        }
    }

    #[test]
    fn filled_accounts_are_named_as_the_device_takes_them() {
        assert_eq!(fill_username(None, true), ".\\Administrator");
        assert_eq!(fill_username(Some("helpdesk"), true), ".\\helpdesk");
        assert_eq!(fill_username(Some("helpdesk"), false), "helpdesk");
    }

    #[test]
    fn rotations_start_for_each_reason_in_turn() {
        let policy = policy();
        let now = 100 * DAY_MS;
        assert_eq!(
            decide(None, Some(&policy), now),
            Next::Start(Reason::Initial)
        );
        assert_eq!(decide(None, None, now), Next::Nothing);
        let fresh = set_at(now - DAY_MS);
        assert_eq!(decide(Some(&fresh), Some(&policy), now), Next::Nothing);
        let old = set_at(now - 30 * DAY_MS);
        assert_eq!(
            decide(Some(&old), Some(&policy), now),
            Next::Start(Reason::Schedule)
        );
        let revised = StateRow {
            policy_revision: Some(1),
            ..fresh.clone()
        };
        assert_eq!(
            decide(Some(&revised), Some(&policy), now),
            Next::Start(Reason::PolicyChange)
        );
        let revealed = StateRow {
            rotate_after_reveal_at: Some(now),
            ..fresh.clone()
        };
        assert_eq!(
            decide(Some(&revealed), Some(&policy), now),
            Next::Start(Reason::AfterReveal)
        );
        let asked = StateRow {
            requested_at: Some(now),
            ..fresh.clone()
        };
        assert_eq!(
            decide(Some(&asked), Some(&policy), now),
            Next::Start(Reason::Manual)
        );
        let failed = StateRow {
            retry_at: Some(now + 1),
            ..asked.clone()
        };
        assert_eq!(
            decide(Some(&failed), Some(&policy), now),
            Next::Nothing,
            "a manual rotation that failed waits for its retry"
        );
        let waiting = StateRow {
            retry_at: Some(now + 1),
            ..old.clone()
        };
        assert_eq!(decide(Some(&waiting), Some(&policy), now), Next::Nothing);
        // No longer managed: nothing starts, but nothing is lost.
        assert_eq!(decide(Some(&old), None, now), Next::Nothing);
    }

    #[test]
    fn a_pending_password_is_resolved_before_anything_else() {
        let now = 100 * DAY_MS;
        let pending = StateRow {
            pending_rotation_id: Some("q".into()),
            pending_state: Some(UNKNOWN.into()),
            retry_at: Some(now + 1),
            requested_at: Some(now),
            ..set_at(now - 60 * DAY_MS)
        };
        assert_eq!(decide(Some(&pending), Some(&policy()), now), Next::Nothing);
        let due = StateRow {
            retry_at: Some(now),
            ..pending
        };
        assert_eq!(decide(Some(&due), Some(&policy()), now), Next::Resend);
        // Even with no policy covering the device any more.
        assert_eq!(decide(Some(&due), None, now), Next::Resend);
    }

    #[test]
    fn the_next_rotation_is_the_sooner_of_the_schedule_and_a_reveal() {
        let row = set_at(0);
        assert_eq!(next_rotation(&row, &policy()), Some(30 * DAY_MS));
        let revealed = StateRow {
            rotate_after_reveal_at: Some(DAY_MS),
            ..row
        };
        assert_eq!(next_rotation(&revealed, &policy()), Some(DAY_MS));
        assert_eq!(next_rotation(&StateRow::default(), &policy()), None);
    }

    #[test]
    fn failures_back_off_to_a_day() {
        assert_eq!(backoff(0), FIRST_RETRY_MS);
        assert_eq!(backoff(1), FIRST_RETRY_MS);
        assert_eq!(backoff(2), 2 * FIRST_RETRY_MS);
        assert_eq!(backoff(40), LAST_RETRY_MS);
    }
}
