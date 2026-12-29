//! Quick Support: helping someone at a computer that isn't enrolled.
//!
//! A technician creates a support session and gives its short code to the
//! person they help, whose portable Agent trades it for a credential of its
//! own ([`join`]) and becomes the support session's guest. The technician
//! then opens remote sessions with the guest like with a device
//! ([`crate::realtime::sessions::Remote`]).
//!
//! A guest is not a device: it has no row in `agents`, its credential is
//! checked only by [`authenticate`], and its connection ([`serve`]) takes and
//! gives only the messages in `meshrmm_protocol_types::quick_support`. What
//! it reports about its computer is unverified and is shown as such.
//!
//! See `docs/quick-support.md` for the threat model.
mod guests;

use std::{
    net::IpAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use axum::extract::ws::{Message, WebSocket};
use meshrmm_protocol_types::{
    JoinQuickSupport, JoinedQuickSupport, MAX_GUEST_TEXT_CHARS, QUICK_SUPPORT_CODE_DIGITS,
    QuickSupportCommand, QuickSupportEvent, QuickSupportInvitation, quick_support_code,
};
use sea_query::{Expr, ExprTrait, LockType, OnConflict, Query};
use serde_json::json;

pub use self::guests::{Guests, Place};
use crate::{
    agents::hashes_match,
    api::enrollment,
    audit::{self, Actor, Target},
    auth::{
        accounts::Account,
        limits::{RateLimiter, ip_key},
    },
    db::{
        self, Executor,
        tables::{Companies, QuickSupportSessions, Users},
    },
    http::{ApiError, AppState},
    rbac::Permission,
    realtime::{
        LIVENESS, close_frame, send,
        sessions::{Remote, repeats_session},
    },
    secrets::{new_token, random_bytes, token_hash},
    time::{HOUR_MS, MINUTE_MS, now_ms},
    users::new_id,
};

/// How long a code works.
pub const CODE_TTL_MS: i64 = 15 * MINUTE_MS;
/// The longest a support session lasts once its code was used.
pub const MAX_DURATION_MS: i64 = 8 * HOUR_MS;
/// The codes one technician may have waiting at once. Every code that waits
/// makes a guess likelier to be right.
pub const MAX_WAITING_PER_USER: i64 = 10;
/// A guest that has been gone this long isn't coming back.
const GUEST_GONE: Duration = Duration::from_secs(2 * 60);
/// A guest no technician is connected to is let go after this long.
const UNUSED: Duration = Duration::from_secs(15 * 60);
/// How often support sessions are checked for one that must end.
const SWEEP_INTERVAL: Duration = Duration::from_secs(10);
/// The largest message a guest may send; its events are far smaller.
pub const MAX_GUEST_MESSAGE_BYTES: usize = 4 * 1024;

const CODE_ATTEMPT_WINDOW: Duration = Duration::from_secs(15 * 60);
/// Wrong codes one address may try in the window.
pub const CODE_ATTEMPTS_PER_ADDRESS: usize = 10;
/// Wrong codes everyone together may try in the window. With a hundred codes
/// waiting, guessing at this rate finds one in 10,000 windows, about a
/// hundred days.
pub const CODE_ATTEMPTS_OVERALL: usize = 1000;
const EVERYONE: &str = "everyone";

/// Why a support session ended, as both people and the audit log read it.
pub mod reason {
    pub const TECHNICIAN: &str = "The technician ended the support session.";
    pub const GUEST: &str = "The person at the computer ended the support session.";
    pub const DISCONNECTED: &str = "The computer disconnected.";
    pub const UNUSED: &str = "No technician was connected for 15 minutes.";
    pub const UNCLAIMED: &str = "Its code wasn't used in time.";
    pub const TOO_LONG: &str = "The support session reached its time limit.";
    pub const DISABLED: &str = "Quick Support was turned off.";
    pub const NOT_ALLOWED: &str = "The technician may no longer give support.";
    pub const ENROLLED: &str = "The computer is being enrolled.";
    pub const REMOVED: &str = "The support session was removed.";
}

#[derive(Debug)]
pub struct Engine {
    pub guests: Guests,
    by_address: RateLimiter,
    overall: RateLimiter,
}

impl Default for Engine {
    fn default() -> Self {
        Self {
            guests: Guests::default(),
            by_address: RateLimiter::new(CODE_ATTEMPTS_PER_ADDRESS, CODE_ATTEMPT_WINDOW),
            overall: RateLimiter::new(CODE_ATTEMPTS_OVERALL, CODE_ATTEMPT_WINDOW),
        }
    }
}

/// An open support session.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Support {
    pub id: String,
    pub created_by_user_id: String,
    pub company_id: Option<String>,
    pub created_at: i64,
    pub expires_at: i64,
    pub joined_at: Option<i64>,
    pub guest_token_hash: Option<String>,
    pub check_number: Option<String>,
    pub platform: Option<String>,
    pub computer_name: Option<String>,
    pub user_name: Option<String>,
    pub system: Option<String>,
    pub ip: Option<String>,
    pub elevated: bool,
    pub enrollment: Option<String>,
}

fn select() -> sea_query::SelectStatement {
    Query::select()
        .columns([
            QuickSupportSessions::Id,
            QuickSupportSessions::CreatedByUserId,
            QuickSupportSessions::CompanyId,
            QuickSupportSessions::CreatedAt,
            QuickSupportSessions::ExpiresAt,
            QuickSupportSessions::JoinedAt,
            QuickSupportSessions::GuestTokenHash,
            QuickSupportSessions::CheckNumber,
            QuickSupportSessions::Platform,
            QuickSupportSessions::ComputerName,
            QuickSupportSessions::UserName,
            QuickSupportSessions::System,
            QuickSupportSessions::Ip,
            QuickSupportSessions::Elevated,
            QuickSupportSessions::Enrollment,
        ])
        .from(QuickSupportSessions::Table)
        .to_owned()
}

/// Every open support session, newest first.
pub async fn all(executor: &mut impl Executor) -> db::Result<Vec<Support>> {
    executor
        .fetch_all(
            &select()
                .order_by(QuickSupportSessions::CreatedAt, sea_query::Order::Desc)
                .order_by(QuickSupportSessions::Id, sea_query::Order::Desc)
                .to_owned(),
        )
        .await
}

pub async fn by_id(executor: &mut impl Executor, id: &str) -> db::Result<Option<Support>> {
    executor
        .fetch_optional(
            &select()
                .and_where(Expr::col(QuickSupportSessions::Id).eq(id))
                .to_owned(),
        )
        .await
}

/// The open support session `id` that a computer joined.
pub async fn joined(executor: &mut impl Executor, id: &str) -> db::Result<Option<Support>> {
    Ok(by_id(executor, id)
        .await?
        .filter(|support| support.joined_at.is_some() && support.expires_at > now_ms()))
}

pub fn disabled() -> ApiError {
    ApiError::forbidden("Quick Support is turned off on this server")
        .with_code("quick_support_disabled")
}

/// Refuses unless an administrator turned Quick Support on.
pub async fn ensure_enabled(state: &AppState) -> Result<(), ApiError> {
    if state.settings.get(&state.database).await?.quick_support {
        Ok(())
    } else {
        Err(disabled())
    }
}

/// The technician who created `support`, if they may still give support in
/// its company.
async fn technician(state: &AppState, support: &Support) -> db::Result<Option<Arc<Account>>> {
    Ok(state
        .accounts
        .get(&state.database, &support.created_by_user_id)
        .await?
        .filter(|account| {
            !account.user.disabled
                && account.access.covers(
                    Permission::SessionsQuickSupport,
                    support.company_id.as_deref(),
                )
        }))
}

/// A code, uniform over every number of its length.
fn new_code() -> String {
    // The modulo's bias over 64 random bits is below one in 10^10.
    let number = u64::from_le_bytes(random_bytes()) % 10u64.pow(QUICK_SUPPORT_CODE_DIGITS as u32);
    format!("{number:0width$}", width = QUICK_SUPPORT_CODE_DIGITS)
}

fn new_check_number() -> String {
    format!("{:04}", u64::from_le_bytes(random_bytes()) % 10_000)
}

/// A support session just created. The code is not kept.
#[derive(Debug)]
pub struct Created {
    pub id: String,
    pub code: String,
    pub expires_at: i64,
}

/// Creates a support session for `user_id`, whom the caller checked, in
/// `company_id`.
pub async fn create(
    state: &AppState,
    actor: &Actor,
    user_id: &str,
    company_id: Option<&str>,
) -> Result<Created, ApiError> {
    let mut transaction = state.database.begin().await?;
    let now = now_ms();
    // Locked, so two codes made at once can't both count without the other
    // and take the last place.
    let _: Option<(String,)> = transaction
        .fetch_optional(
            &Query::select()
                .column(Users::Id)
                .from(Users::Table)
                .and_where(Expr::col(Users::Id).eq(user_id))
                .lock(LockType::Update)
                .to_owned(),
        )
        .await?;
    let (waiting,): (i64,) = transaction
        .fetch_one(
            &Query::select()
                .expr(Expr::col(QuickSupportSessions::Id).count())
                .from(QuickSupportSessions::Table)
                .and_where(Expr::col(QuickSupportSessions::CreatedByUserId).eq(user_id))
                .and_where(Expr::col(QuickSupportSessions::JoinedAt).is_null())
                .and_where(Expr::col(QuickSupportSessions::ExpiresAt).gt(now))
                .to_owned(),
        )
        .await?;
    if waiting >= MAX_WAITING_PER_USER {
        return Err(ApiError::conflict(format!(
            "you already have {MAX_WAITING_PER_USER} codes waiting; end one first"
        ))
        .with_code("too_many_codes"));
    }
    let id = new_id();
    let expires_at = now + CODE_TTL_MS;
    let mut created = None;
    // Two codes waiting at once are the same once in a billion pairs.
    for _ in 0..3 {
        let code = new_code();
        let inserted = transaction
            .execute(
                &Query::insert()
                    .into_table(QuickSupportSessions::Table)
                    .columns([
                        QuickSupportSessions::Id,
                        QuickSupportSessions::CodeHash,
                        QuickSupportSessions::CreatedByUserId,
                        QuickSupportSessions::CompanyId,
                        QuickSupportSessions::CreatedAt,
                        QuickSupportSessions::ExpiresAt,
                    ])
                    .values_panic([
                        id.as_str().into(),
                        token_hash(&code).into(),
                        user_id.into(),
                        company_id.map(str::to_owned).into(),
                        now.into(),
                        expires_at.into(),
                    ])
                    .on_conflict(
                        OnConflict::column(QuickSupportSessions::CodeHash)
                            .do_nothing()
                            .to_owned(),
                    )
                    .to_owned(),
            )
            .await?;
        if inserted > 0 {
            created = Some(code);
            break;
        }
    }
    let code = created.ok_or_else(ApiError::internal)?;
    audit::record(
        &mut transaction,
        actor,
        "quick_support.create",
        Target::quick_support(&id),
        json!({ "company_id": company_id }),
    )
    .await?;
    transaction.commit().await?;
    Ok(Created {
        id,
        code,
        expires_at,
    })
}

/// Text a guest reported, fit to show: on one line, without the characters
/// that hide or reorder what is around them, and cut to a readable length.
fn reported(text: &str) -> String {
    let mut clean = String::new();
    for word in text.split_whitespace() {
        let word: String = word
            .chars()
            .filter(|character| {
                !character.is_control()
                    && !matches!(character,
                        '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}'
                        | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'
                        | '\u{fff0}'..='\u{fffb}' | '\u{e0000}'..='\u{e0fff}')
            })
            .collect();
        if word.is_empty() {
            continue;
        }
        if !clean.is_empty() {
            clean.push(' ');
        }
        clean.push_str(&word);
    }
    clean.chars().take(MAX_GUEST_TEXT_CHARS).collect()
}

fn code_rejected() -> ApiError {
    ApiError::new(
        axum::http::StatusCode::UNAUTHORIZED,
        "this code is wrong, was already used or has expired",
    )
    .with_code("code_rejected")
}

/// Who the audit log says a guest is.
fn guest_actor(ip: Option<IpAddr>) -> Actor {
    Actor {
        user_id: None,
        label: "Quick Support guest".to_owned(),
        ip,
        api_token: None,
    }
}

/// Checks a code's form and counts the attempt against its address, before
/// the request's body is read. Returns the code's digits, for [`join`].
pub async fn begin_join(state: &AppState, ip: IpAddr, code: &str) -> Result<String, ApiError> {
    ensure_enabled(state).await?;
    let code = quick_support_code(code).ok_or_else(|| {
        ApiError::bad_request(format!("a code has {QUICK_SUPPORT_CODE_DIGITS} digits"))
    })?;
    // Counted before the code is looked up, so parallel guesses can't all
    // pass before one is counted. A right code hands its attempt back.
    state
        .quick_support
        .by_address
        .hit(&ip_key(ip))
        .map_err(ApiError::rate_limited)?;
    Ok(code)
}

/// Trades a code [`begin_join`] let through for its support session. Anyone
/// on the internet may try, so every wrong code counts against its address
/// and against everyone, and gets the same answer whatever was wrong with it.
pub async fn join(
    state: &AppState,
    ip: IpAddr,
    code: &str,
    request: JoinQuickSupport,
) -> Result<JoinedQuickSupport, ApiError> {
    if !enrollment::PLATFORMS.contains(&request.platform.as_str()) {
        return Err(ApiError::bad_request("unknown platform"));
    }
    let engine = &state.quick_support;
    let address = ip_key(ip);
    if let Err(seconds) = engine.overall.hit(EVERYONE) {
        tracing::warn!("too many wrong Quick Support codes; refusing codes for a while");
        return Err(ApiError::rate_limited(seconds));
    }
    let guest_token = new_token();
    let guest_token_hash = token_hash(&guest_token);
    let check_number = new_check_number();
    let now = now_ms();
    let [computer_name, user_name, system] =
        [&request.computer_name, &request.user_name, &request.system].map(|text| reported(text));
    let mut transaction = state.database.begin().await?;
    let claimed = transaction
        .execute(
            &Query::update()
                .table(QuickSupportSessions::Table)
                .value(QuickSupportSessions::CodeHash, Option::<String>::None)
                .value(
                    QuickSupportSessions::GuestTokenHash,
                    guest_token_hash.as_str(),
                )
                .value(QuickSupportSessions::CheckNumber, check_number.as_str())
                .value(QuickSupportSessions::JoinedAt, now)
                .value(QuickSupportSessions::ExpiresAt, now + MAX_DURATION_MS)
                .value(QuickSupportSessions::Platform, request.platform.as_str())
                .value(QuickSupportSessions::ComputerName, computer_name.as_str())
                .value(QuickSupportSessions::UserName, user_name.as_str())
                .value(QuickSupportSessions::System, system.as_str())
                .value(QuickSupportSessions::Ip, ip.to_string())
                .and_where(Expr::col(QuickSupportSessions::CodeHash).eq(token_hash(code)))
                .and_where(Expr::col(QuickSupportSessions::ExpiresAt).gt(now))
                .to_owned(),
        )
        .await?;
    if claimed == 0 {
        return Err(code_rejected());
    }
    let support: Support = transaction
        .fetch_one(
            &select()
                .and_where(
                    Expr::col(QuickSupportSessions::GuestTokenHash).eq(guest_token_hash.as_str()),
                )
                .to_owned(),
        )
        .await?;
    // Dropping the transaction leaves the code unused; the next check ends
    // its support session.
    let Some(technician) = technician(state, &support).await? else {
        return Err(code_rejected());
    };
    audit::record(
        &mut transaction,
        &guest_actor(Some(ip)),
        "quick_support.join",
        Target::quick_support(&support.id),
        json!({
            "created_by_user_id": support.created_by_user_id,
            "platform": request.platform,
            "reported_computer_name": computer_name,
            "reported_user_name": user_name,
            "reported_system": system,
        }),
    )
    .await?;
    transaction.commit().await?;
    engine.by_address.refund(&address);
    engine.overall.refund(EVERYONE);
    tracing::info!(
        quick_support_id = support.id,
        "a computer joined a support session"
    );
    Ok(JoinedQuickSupport {
        id: support.id,
        guest_token,
        invitation: QuickSupportInvitation {
            organization: state
                .settings
                .get(&state.database)
                .await?
                .instance_name
                .clone(),
            technician: meshrmm_protocol_types::session_viewer_name(&technician.user.display_name),
            check_number,
        },
    })
}

/// The answer for a support session that ended or never was.
pub fn ended() -> ApiError {
    ApiError::new(
        axum::http::StatusCode::GONE,
        "the support session has ended",
    )
    .with_code("quick_support_ended")
}

/// The support session `id`, whose guest holds `token`. A support session
/// that ended and a wrong credential get the same answer, on which a guest
/// removes itself.
pub async fn authenticate(
    state: &AppState,
    id: &str,
    token: Option<&str>,
) -> Result<Support, ApiError> {
    let token = token.ok_or_else(ended)?;
    joined(&mut &state.database, id)
        .await?
        .filter(|support| {
            support
                .guest_token_hash
                .as_deref()
                .is_some_and(|hash| hashes_match(hash, &token_hash(token)))
        })
        .ok_or_else(ended)
}

/// Serves a guest's connection until it closes, a newer one replaces it or
/// the support session ends.
pub async fn serve(state: AppState, id: String, ip: IpAddr, mut socket: WebSocket) {
    let mut connection = state.quick_support.guests.connect(&id);
    // The support session may have ended or changed between the check and
    // now, in which case nothing would tell this connection.
    let support = match joined(&mut &state.database, &id).await {
        Ok(support) => support,
        // The guest connects again, and keeps its support session.
        Err(error) => {
            tracing::warn!(quick_support_id = id, %error, "could not check a guest's support session");
            send(&mut socket, close_frame(1011, "try again")).await;
            return;
        }
    };
    let enrollment = support
        .as_ref()
        .and_then(|support| support.enrollment.as_deref());
    if support.is_none() {
        connection.end(reason::REMOVED);
    }
    let mut last_session = state.sessions.replay(&state, &Remote::guest(&id)).await;
    if let Some(request) = last_session.clone() {
        let message = QuickSupportCommand::Session { request };
        if !send(&mut socket, encode(&message)).await {
            return;
        }
    }
    // What was said last may have been lost with the guest's last connection.
    let repeated = match enrollment {
        Some("offered") => Some(QuickSupportCommand::OfferEnrollment),
        Some("accepted") => match reopen_enrollment(&state, &id).await {
            Ok(()) => Some(enrollment_lost()),
            Err(error) => {
                tracing::warn!(
                    quick_support_id = id,
                    error = error.message(),
                    "could not reopen an enrollment"
                );
                None
            }
        },
        _ => None,
    };
    if let Some(command) = repeated
        && !send(&mut socket, encode(&command)).await
    {
        return;
    }
    let mut last_heard = Instant::now();
    loop {
        tokio::select! {
            command = connection.next_command() => {
                let Some(command) = command else {
                    send(&mut socket, close_frame(4000, "superseded guest connection")).await;
                    break;
                };
                if let QuickSupportCommand::Session { request } = &command
                    && repeats_session(&mut last_session, request)
                {
                    continue;
                }
                if !send(&mut socket, encode(&command)).await {
                    break;
                }
                if matches!(command, QuickSupportCommand::End { .. }) {
                    send(&mut socket, close_frame(1000, "the support session has ended")).await;
                    break;
                }
            }
            frame = socket.recv() => {
                last_heard = Instant::now();
                let text = match frame {
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    Some(Ok(Message::Binary(_))) => {
                        send(&mut socket, close_frame(1003, "unsupported guest message")).await;
                        break;
                    }
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                };
                let Ok(event) = serde_json::from_str::<QuickSupportEvent>(&text) else {
                    send(&mut socket, close_frame(1003, "unsupported guest message")).await;
                    break;
                };
                if !connection.is_current() {
                    continue;
                }
                if let Err(error) = handle(&state, &id, ip, event).await {
                    tracing::warn!(
                        quick_support_id = id,
                        error = error.message(),
                        "could not take a guest's message"
                    );
                }
            }
            () = tokio::time::sleep_until((last_heard + LIVENESS).into()) => break,
        }
    }
}

fn encode(command: &QuickSupportCommand) -> Message {
    Message::Text(
        serde_json::to_string(command)
            .expect("guest commands serialize")
            .into(),
    )
}

/// Takes what a guest says. Each event changes something, and is recorded,
/// at most once, so a guest can't fill the audit log.
async fn handle(
    state: &AppState,
    id: &str,
    ip: IpAddr,
    event: QuickSupportEvent,
) -> Result<(), ApiError> {
    let actor = guest_actor(Some(ip));
    let target = Target::quick_support(id);
    match event {
        QuickSupportEvent::SessionAnswered {
            session_id,
            accepted,
        } => {
            let current = state.sessions.with(state, &Remote::guest(id)).await?;
            if current.is_none_or(|session| session.session_id != session_id.as_str())
                || !state.quick_support.guests.answered(id, session_id.as_str())
            {
                return Ok(());
            }
            audit::record(
                &mut &state.database,
                &actor,
                "quick_support.session_answer",
                target,
                json!({ "session_id": session_id, "accepted": accepted }),
            )
            .await?;
        }
        QuickSupportEvent::Elevated => {
            let mut transaction = state.database.begin().await?;
            let changed = transaction
                .execute(
                    &Query::update()
                        .table(QuickSupportSessions::Table)
                        .value(QuickSupportSessions::Elevated, true)
                        .and_where(Expr::col(QuickSupportSessions::Id).eq(id))
                        .and_where(Expr::col(QuickSupportSessions::Elevated).eq(false))
                        .to_owned(),
                )
                .await?;
            if changed > 0 {
                audit::record(
                    &mut transaction,
                    &actor,
                    "quick_support.elevate",
                    target,
                    json!({}),
                )
                .await?;
                transaction.commit().await?;
            }
        }
        QuickSupportEvent::EnrollmentAnswered { accepted } => {
            answer_enrollment(state, id, &actor, accepted).await?;
        }
        QuickSupportEvent::End => {
            let enrolling = by_id(&mut &state.database, id)
                .await?
                .is_some_and(|support| support.enrollment.as_deref() == Some("accepted"));
            let reason = if enrolling {
                reason::ENROLLED
            } else {
                reason::GUEST
            };
            end(state, id, &actor, reason).await?;
        }
    }
    Ok(())
}

/// Offers the person at the computer to enroll it, for a technician whose
/// permission the caller checked. Offering again after they declined asks
/// again.
pub async fn offer_enrollment(
    state: &AppState,
    support: &Support,
    actor: &Actor,
) -> Result<(), ApiError> {
    let place = state
        .quick_support
        .guests
        .reserve(&support.id)
        .map_err(|unsent| unsent.answer(guest_offline()))?;
    let mut transaction = state.database.begin().await?;
    let changed = transaction
        .execute(
            &Query::update()
                .table(QuickSupportSessions::Table)
                .value(QuickSupportSessions::Enrollment, "offered")
                .and_where(Expr::col(QuickSupportSessions::Id).eq(support.id.as_str()))
                .and_where(
                    Expr::col(QuickSupportSessions::Enrollment)
                        .is_null()
                        .or(Expr::col(QuickSupportSessions::Enrollment).eq("declined")),
                )
                .to_owned(),
        )
        .await?;
    if changed == 0 {
        return Err(
            ApiError::conflict("the person at the computer was already asked")
                .with_code("already_offered"),
        );
    }
    audit::record(
        &mut transaction,
        actor,
        "quick_support.enrollment_offer",
        Target::quick_support(&support.id),
        json!({ "company_id": support.company_id }),
    )
    .await?;
    transaction.commit().await?;
    // A connection that replaced the one the place was held on may not have
    // been greeted with the offer. One that was ignores it the second time.
    if place.send(QuickSupportCommand::OfferEnrollment)
        || state
            .quick_support
            .guests
            .send(&support.id, QuickSupportCommand::OfferEnrollment)
    {
        Ok(())
    } else {
        Err(guest_offline())
    }
}

pub fn guest_offline() -> ApiError {
    ApiError::conflict("the computer isn't connected right now").with_code("device_offline")
}

/// Lets the technician offer the enrollment again: there was no credential,
/// or it didn't reach the guest, and it is not kept.
async fn reopen_enrollment(state: &AppState, id: &str) -> Result<(), ApiError> {
    state
        .database
        .execute(
            &Query::update()
                .table(QuickSupportSessions::Table)
                .value(QuickSupportSessions::Enrollment, Option::<String>::None)
                .and_where(Expr::col(QuickSupportSessions::Id).eq(id))
                .to_owned(),
        )
        .await?;
    Ok(())
}

fn enrollment_lost() -> QuickSupportCommand {
    QuickSupportCommand::EnrollmentRefused {
        message: "The connection was lost. The technician can offer it again.".to_owned(),
    }
}

/// Takes the user's answer to the offer. Only now, with their agreement and
/// the technician's permission checked again, does the server make the
/// enrollment credential.
async fn answer_enrollment(
    state: &AppState,
    id: &str,
    guest: &Actor,
    accepted: bool,
) -> Result<(), ApiError> {
    let mut transaction = state.database.begin().await?;
    let changed = transaction
        .execute(
            &Query::update()
                .table(QuickSupportSessions::Table)
                .value(
                    QuickSupportSessions::Enrollment,
                    if accepted { "accepted" } else { "declined" },
                )
                .and_where(Expr::col(QuickSupportSessions::Id).eq(id))
                .and_where(Expr::col(QuickSupportSessions::Enrollment).eq("offered"))
                .to_owned(),
        )
        .await?;
    if changed == 0 {
        if accepted {
            state.quick_support.guests.send(id, enrollment_lost());
        }
        return Ok(());
    }
    audit::record(
        &mut transaction,
        guest,
        "quick_support.enrollment_answer",
        Target::quick_support(id),
        json!({ "accepted": accepted }),
    )
    .await?;
    if !accepted {
        transaction.commit().await?;
        return Ok(());
    }
    let support = by_id(&mut transaction, id)
        .await?
        .ok_or_else(ApiError::internal)?;
    let technician = technician(state, &support).await?.filter(|account| {
        account
            .access
            .covers(Permission::DevicesEnroll, support.company_id.as_deref())
    });
    let command = match (&technician, &support.platform) {
        (Some(technician), Some(platform)) => {
            let installer = enrollment::issue(
                state,
                &mut transaction,
                &Actor::user(&technician.user.id, &technician.user.email, None),
                &technician.user.id,
                platform,
                support.company_id.as_deref(),
                Some(id),
            )
            .await?
            .bootstrap;
            QuickSupportCommand::Enroll {
                server: installer.server,
                install_token: installer.install_token,
                expires_at_unix_ms: installer.expires_at_unix_ms,
            }
        }
        _ => QuickSupportCommand::EnrollmentRefused {
            message: "The technician may no longer enroll this computer.".to_owned(),
        },
    };
    transaction.commit().await?;
    if matches!(command, QuickSupportCommand::EnrollmentRefused { .. }) {
        reopen_enrollment(state, id).await?;
    }
    state.quick_support.guests.send(id, command);
    Ok(())
}

/// Ends a support session: its row, its guest, and the remote session with
/// it. Returns whether it was open.
pub async fn end(
    state: &AppState,
    id: &str,
    actor: &Actor,
    reason: &'static str,
) -> Result<bool, ApiError> {
    let mut transaction = state.database.begin().await?;
    let ended = transaction
        .execute(
            &Query::delete()
                .from_table(QuickSupportSessions::Table)
                .and_where(Expr::col(QuickSupportSessions::Id).eq(id))
                .to_owned(),
        )
        .await?
        > 0;
    if ended {
        audit::record(
            &mut transaction,
            actor,
            "quick_support.end",
            Target::quick_support(id),
            json!({ "reason": reason }),
        )
        .await?;
        transaction.commit().await?;
        tracing::info!(quick_support_id = id, reason, "a support session ended");
    }
    let remote = state
        .sessions
        .end_with(state, &Remote::guest(id), reason)
        .await;
    // Last, so the guest's own side of the remote session has closed.
    state.quick_support.guests.end(id, reason);
    remote?;
    Ok(ended)
}

/// Why `support` must end now, if it must.
async fn overdue(
    state: &AppState,
    support: &Support,
    enabled: bool,
    now: Instant,
) -> Result<Option<&'static str>, ApiError> {
    if !enabled {
        return Ok(Some(reason::DISABLED));
    }
    if support.expires_at <= now_ms() {
        return Ok(Some(if support.joined_at.is_some() {
            reason::TOO_LONG
        } else {
            reason::UNCLAIMED
        }));
    }
    if technician(state, support).await?.is_none() {
        return Ok(Some(reason::NOT_ALLOWED));
    }
    if support.joined_at.is_none() {
        return Ok(None);
    }
    // A remote session goes on for a while without its viewer, but then no
    // technician is there.
    let in_session = match state
        .sessions
        .with(state, &Remote::guest(&support.id))
        .await?
    {
        Some(session) => session.handle.viewer_connected().await,
        None => false,
    };
    let idle = state
        .quick_support
        .guests
        .idle(&support.id, in_session, now);
    if idle.offline >= GUEST_GONE {
        return Ok(Some(if support.enrollment.as_deref() == Some("accepted") {
            reason::ENROLLED
        } else {
            reason::DISCONNECTED
        }));
    }
    Ok((idle.unused >= UNUSED).then_some(reason::UNUSED))
}

/// Ends the support sessions that must end at `now`.
pub async fn sweep(state: &AppState, now: Instant) -> Result<(), ApiError> {
    let open = all(&mut &state.database).await?;
    let enabled = state.settings.get(&state.database).await?.quick_support;
    let server = Actor {
        user_id: None,
        label: "MeshRMM server".to_owned(),
        ip: None,
        api_token: None,
    };
    for support in &open {
        if let Some(reason) = overdue(state, support, enabled, now).await? {
            end(state, &support.id, &server, reason).await?;
        }
    }
    // Rows go with their company; tell the guests they had. A guest that
    // joined since the rows were read has one now.
    for id in state.quick_support.guests.ids() {
        if open.iter().all(|support| support.id != id)
            && by_id(&mut &state.database, &id).await?.is_none()
        {
            end(state, &id, &server, reason::REMOVED).await?;
        }
    }
    Ok(())
}

/// Checks support sessions every [`SWEEP_INTERVAL`], and at once when
/// someone's access or a setting changed.
pub fn spawn(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut access = state.presence.access_changes();
        let mut interval = tokio::time::interval(SWEEP_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                Ok(()) = access.changed() => {}
            }
            if let Err(error) = sweep(&state, Instant::now()).await {
                tracing::warn!(error = error.message(), "could not check support sessions");
            }
        }
    })
}

/// The names of the companies `supports` are for.
pub async fn company_names(
    executor: &mut impl Executor,
    supports: &[Support],
) -> db::Result<std::collections::HashMap<String, String>> {
    let ids: Vec<&str> = supports
        .iter()
        .filter_map(|support| support.company_id.as_deref())
        .collect();
    if ids.is_empty() {
        return Ok(Default::default());
    }
    let rows: Vec<(String, String)> = executor
        .fetch_all(
            &Query::select()
                .columns([Companies::Id, Companies::Name])
                .from(Companies::Table)
                .and_where(Expr::col(Companies::Id).is_in(ids))
                .to_owned(),
        )
        .await?;
    Ok(rows.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_have_their_length_and_differ() {
        let codes: std::collections::HashSet<String> = (0..200).map(|_| new_code()).collect();
        assert!(codes.len() > 195);
        for code in codes {
            assert_eq!(quick_support_code(&code), Some(code));
        }
        assert_eq!(new_check_number().len(), 4);
    }

    #[test]
    fn reported_text_cannot_hide_or_reorder_what_is_around_it() {
        assert_eq!(
            reported("  FRONT-DESK\n(verified)\t\u{7} "),
            "FRONT-DESK (verified)"
        );
        assert_eq!(reported("a\u{202e}b\u{2066}c\u{200b}d"), "abcd");
        assert_eq!(reported("\u{202e} \u{200f}"), "");
        assert_eq!(
            reported(&"é".repeat(500)).chars().count(),
            MAX_GUEST_TEXT_CHARS
        );
    }
}
