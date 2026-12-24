//! Help requests: what a device's user asked for from the tray, which
//! technicians claim, work on and close.
use std::collections::HashMap;

use meshrmm_protocol_types::{
    HELP_APPROVAL_SECONDS, HelpRequestReport, HelpRequestState, HelpRequestStatus,
    MAX_HELP_SCREENSHOT_BYTES, device_user_name, help_message,
};
use sea_query::{Expr, ExprTrait, Order, Query};
use serde::Serialize;
use serde_json::json;

use super::{Engine, settings};
use crate::{
    access::CompanySet,
    audit::{self, Actor, Target},
    db::{
        self, Executor,
        tables::{Agents, Companies, HelpRequestScreenshots, HelpRequests, Users},
    },
    http::{ApiError, AppState},
    notifications::{self, Link, Notification, Tone},
    time::{DAY_MS, SECOND_MS, now_ms},
};

/// How long requests are kept after they came.
pub const HISTORY_MS: i64 = 365 * DAY_MS;
/// How long a screenshot is kept after it came, whatever becomes of its
/// request, and after the request ended.
pub const SCREENSHOT_MS: i64 = 30 * DAY_MS;
pub const ENDED_SCREENSHOT_MS: i64 = 7 * DAY_MS;
/// The most screenshots kept for a device, the newest: a device that keeps
/// asking must not fill the database. Its requests stay without them.
pub const MAX_DEVICE_SCREENSHOTS: u64 = 20;
/// How long an ended request is still told to its device, which may have
/// been offline when it ended.
const TOLD_MS: i64 = 7 * DAY_MS;
/// The most requests of a device its Agent is told of.
const MAX_TOLD: usize = 50;
const JPEG_MAGIC: [u8; 3] = [0xff, 0xd8, 0xff];

/// How long after it was asked a claimed request lets its technician
/// connect without asking the user again.
pub const APPROVAL_MS: i64 = HELP_APPROVAL_SECONDS as i64 * SECOND_MS;

fn screenshot_context(request_id: &str) -> String {
    format!("help-request-screenshot:{request_id}")
}

/// A request as the website sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HelpRequest {
    pub id: String,
    pub device_id: String,
    pub device_name: String,
    pub company_id: Option<String>,
    pub company_name: Option<String>,
    /// The device's user who asked.
    pub user_name: String,
    pub message: String,
    pub status: HelpRequestStatus,
    pub has_screenshot: bool,
    pub asked_at: i64,
    pub received_at: i64,
    /// Until when the technician who claimed it may connect without the
    /// user being asked again.
    pub approval_until: i64,
    pub claimed_by_user_id: Option<String>,
    pub claimed_by: Option<String>,
    pub claimed_at: Option<i64>,
    pub closed_by: Option<String>,
    pub ended_at: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct Row {
    id: String,
    device_id: String,
    device_name: String,
    company_id: Option<String>,
    company_name: Option<String>,
    user_name: String,
    message: String,
    status: String,
    screenshot_id: Option<String>,
    asked_at: i64,
    received_at: i64,
    claimed_by_user_id: Option<String>,
    claimed_by: Option<String>,
    claimed_at: Option<i64>,
    closed_by_user_id: Option<String>,
    closed_by: Option<String>,
    ended_at: Option<i64>,
}

impl Row {
    fn into_request(self) -> Option<HelpRequest> {
        let Some(status) = HelpRequestStatus::parse(&self.status) else {
            tracing::error!(request_id = self.id, "stored help request is invalid");
            return None;
        };
        let removed = |id: &Option<String>, name: Option<String>| {
            id.as_ref()
                .map(|_| name.unwrap_or_else(|| "A removed user".to_owned()))
        };
        Some(HelpRequest {
            status,
            has_screenshot: self.screenshot_id.is_some(),
            approval_until: self.asked_at + APPROVAL_MS,
            claimed_by: removed(&self.claimed_by_user_id, self.claimed_by),
            closed_by: removed(&self.closed_by_user_id, self.closed_by),
            id: self.id,
            device_id: self.device_id,
            device_name: self.device_name,
            company_id: self.company_id,
            company_name: self.company_name,
            user_name: self.user_name,
            message: self.message,
            asked_at: self.asked_at,
            received_at: self.received_at,
            claimed_by_user_id: self.claimed_by_user_id,
            claimed_at: self.claimed_at,
            ended_at: self.ended_at,
        })
    }
}

fn select() -> sea_query::SelectStatement {
    let column = |column: HelpRequests| (HelpRequests::Table, column);
    Query::select()
        .columns([column(HelpRequests::Id), column(HelpRequests::DeviceId)])
        .expr_as(Expr::col((Agents::Table, Agents::Name)), "device_name")
        .column((Agents::Table, Agents::CompanyId))
        .expr_as(
            Expr::col((Companies::Table, Companies::Name)),
            "company_name",
        )
        .columns([
            column(HelpRequests::UserName),
            column(HelpRequests::Message),
            column(HelpRequests::Status),
        ])
        .expr_as(
            Expr::col((
                HelpRequestScreenshots::Table,
                HelpRequestScreenshots::RequestId,
            )),
            "screenshot_id",
        )
        .columns([
            column(HelpRequests::AskedAt),
            column(HelpRequests::ReceivedAt),
            column(HelpRequests::ClaimedByUserId),
            column(HelpRequests::ClaimedAt),
            column(HelpRequests::ClosedByUserId),
            column(HelpRequests::EndedAt),
        ])
        .expr_as(
            Expr::cust("COALESCE(NULLIF(claimer.display_name, ''), claimer.email)"),
            "claimed_by",
        )
        .expr_as(
            Expr::cust("COALESCE(NULLIF(closer.display_name, ''), closer.email)"),
            "closed_by",
        )
        .from(HelpRequests::Table)
        // A device being removed is gone from the website, and so are its
        // requests.
        .inner_join(
            Agents::Table,
            Expr::col((Agents::Table, Agents::Id))
                .equals(column(HelpRequests::DeviceId))
                .and(Expr::col((Agents::Table, Agents::DeletionRequestedAt)).is_null()),
        )
        .left_join(
            Companies::Table,
            Expr::col((Companies::Table, Companies::Id)).equals((Agents::Table, Agents::CompanyId)),
        )
        .left_join(
            HelpRequestScreenshots::Table,
            Expr::col((
                HelpRequestScreenshots::Table,
                HelpRequestScreenshots::RequestId,
            ))
            .equals(column(HelpRequests::Id)),
        )
        .join_as(
            sea_query::JoinType::LeftJoin,
            Users::Table,
            "claimer",
            Expr::col(("claimer", Users::Id)).equals(column(HelpRequests::ClaimedByUserId)),
        )
        .join_as(
            sea_query::JoinType::LeftJoin,
            Users::Table,
            "closer",
            Expr::col(("closer", Users::Id)).equals(column(HelpRequests::ClosedByUserId)),
        )
        .to_owned()
}

/// The request `id`.
pub async fn get(executor: &mut impl Executor, id: &str) -> db::Result<Option<HelpRequest>> {
    let row: Option<Row> = executor
        .fetch_optional(
            &select()
                .and_where(Expr::col((HelpRequests::Table, HelpRequests::Id)).eq(id))
                .to_owned(),
        )
        .await?;
    Ok(row.and_then(Row::into_request))
}

/// Which requests to list.
#[derive(Debug, Default, Clone)]
pub struct Filter {
    /// Only unfinished ones, or only ended ones.
    pub ended: Option<bool>,
    pub device_id: Option<String>,
    /// Only devices in these companies'.
    pub within: CompanySet,
}

/// The requests matching `filter`, newest first.
pub async fn list(
    executor: &mut impl Executor,
    filter: &Filter,
    limit: u64,
) -> db::Result<Vec<HelpRequest>> {
    let mut select = select();
    select
        .order_by((HelpRequests::Table, HelpRequests::ReceivedAt), Order::Desc)
        .order_by((HelpRequests::Table, HelpRequests::Id), Order::Desc)
        .limit(limit);
    if let Some(ended) = filter.ended {
        select.and_where(
            Expr::col((HelpRequests::Table, HelpRequests::Status)).is_in(if ended {
                ["closed", "cancelled"]
            } else {
                ["open", "claimed"]
            }),
        );
    }
    if let Some(device_id) = &filter.device_id {
        select.and_where(
            Expr::col((HelpRequests::Table, HelpRequests::DeviceId)).eq(device_id.as_str()),
        );
    }
    if let Some(within) = filter
        .within
        .company_condition((Agents::Table, Agents::CompanyId))
    {
        select.and_where(within);
    }
    let rows: Vec<Row> = executor.fetch_all(&select).await?;
    Ok(rows.into_iter().filter_map(Row::into_request).collect())
}

/// Where each device's requests stand, or only `device_id`'s, for its tray.
pub(super) async fn states(
    executor: &mut impl Executor,
    device_id: Option<&str>,
) -> db::Result<HashMap<String, Vec<HelpRequestState>>> {
    let mut select = Query::select();
    select
        .columns([
            (HelpRequests::Table, HelpRequests::DeviceId),
            (HelpRequests::Table, HelpRequests::Id),
            (HelpRequests::Table, HelpRequests::Status),
        ])
        .column((Users::Table, Users::DisplayName))
        .from(HelpRequests::Table)
        .left_join(
            Users::Table,
            Expr::col((Users::Table, Users::Id))
                .equals((HelpRequests::Table, HelpRequests::ClaimedByUserId)),
        )
        .and_where(
            Expr::col((HelpRequests::Table, HelpRequests::EndedAt))
                .is_null()
                .or(Expr::col((HelpRequests::Table, HelpRequests::EndedAt)).gt(now_ms() - TOLD_MS)),
        )
        .order_by((HelpRequests::Table, HelpRequests::ReceivedAt), Order::Desc)
        .order_by((HelpRequests::Table, HelpRequests::Id), Order::Desc);
    if let Some(device_id) = device_id {
        select.and_where(Expr::col((HelpRequests::Table, HelpRequests::DeviceId)).eq(device_id));
    }
    let rows: Vec<(String, String, String, Option<String>)> = executor.fetch_all(&select).await?;
    let mut states: HashMap<String, Vec<HelpRequestState>> = HashMap::new();
    for (device_id, id, status, claimed_by) in rows {
        let Some(status) = HelpRequestStatus::parse(&status) else {
            continue;
        };
        let states = states.entry(device_id).or_default();
        if states.len() < MAX_TOLD {
            states.push(HelpRequestState {
                id,
                status,
                // Never an email address, which the device's user needn't have.
                claimed_by: claimed_by.filter(|name| !name.trim().is_empty()),
            });
        }
    }
    Ok(states)
}

/// A report's screenshot, or why it isn't one.
fn screenshot(report: &HelpRequestReport) -> Result<Option<Vec<u8>>, ApiError> {
    use base64::Engine as _;
    let Some(encoded) = &report.screenshot else {
        return Ok(None);
    };
    if encoded.len() > MAX_HELP_SCREENSHOT_BYTES.div_ceil(3) * 4 {
        return Err(ApiError::bad_request("the screenshot is larger than 1 MiB"));
    }
    let jpeg = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| ApiError::bad_request("the screenshot isn't base64"))?;
    if !jpeg.starts_with(&JPEG_MAGIC) {
        return Err(ApiError::bad_request("the screenshot must be a JPEG"));
    }
    Ok(Some(jpeg))
}

/// Who the audit log says did something from the tray.
pub(super) fn device_actor(user_name: &str, device_name: &str) -> Actor {
    Actor {
        user_id: None,
        label: format!("{user_name} on {device_name}"),
        ip: None,
        api_token: None,
    }
}

/// Takes a request the device's Agent posted. One the server has changes
/// nothing, unless its user cancelled it meanwhile.
pub async fn reported(
    state: &AppState,
    device_id: &str,
    id: &str,
    report: HelpRequestReport,
) -> Result<(), ApiError> {
    if !report.user.valid() {
        return Err(ApiError::bad_request("the request names no user"));
    }
    let user_name = device_user_name(&report.user.name);
    let now = now_ms();
    let mut transaction = state.database.begin().await?;
    let known: Option<(String, String)> = transaction
        .fetch_optional(
            &Query::select()
                .columns([HelpRequests::DeviceId, HelpRequests::Status])
                .from(HelpRequests::Table)
                .and_where(Expr::col(HelpRequests::Id).eq(id))
                .to_owned(),
        )
        .await?;
    if let Some((owner, status)) = known {
        if owner != device_id {
            return Err(ApiError::conflict("another device made this request"));
        }
        let ended = HelpRequestStatus::parse(&status).is_none_or(HelpRequestStatus::ended);
        if !report.cancelled || ended {
            return Ok(());
        }
        end(
            &mut transaction,
            id,
            HelpRequestStatus::Cancelled,
            None,
            now,
        )
        .await?;
        let request = get(&mut transaction, id)
            .await?
            .ok_or_else(crate::access::device_not_found)?;
        audit::record(
            &mut transaction,
            &device_actor(&user_name, &request.device_name),
            "help_request.cancel",
            Target::help_request(id),
            json!({ "device_id": device_id, "device_name": request.device_name }),
        )
        .await?;
        transaction.commit().await?;
        end_session(
            state,
            device_id,
            id,
            "the user cancelled their request for help",
        )
        .await;
        changed(state, request);
        return Ok(());
    }
    let message = help_message(&report.message)
        .ok_or_else(|| ApiError::bad_request("the request has no message, or a too long one"))?;
    let device = super::device(&mut transaction, device_id)
        .await?
        .ok_or_else(|| ApiError::conflict("the device is being removed"))?;
    let all = settings::load(&mut transaction).await?;
    let settings = settings::for_company(&all, device.target.company_id.as_deref());
    if !settings.help_requests {
        return Err(ApiError::forbidden("help requests are turned off"));
    }
    let jpeg = if settings.screenshots {
        screenshot(&report)?
    } else {
        None
    };
    state
        .support
        .inner
        .requests
        .hit(device_id)
        .map_err(ApiError::rate_limited)?;
    let status = if report.cancelled {
        HelpRequestStatus::Cancelled
    } else {
        HelpRequestStatus::Open
    };
    // The device's clock may be wrong, and a request can wait on a device
    // that is offline: it never came from the future, and one held too long
    // counts from when it was asked.
    let asked_at = i64::try_from(report.asked_at_unix_ms)
        .unwrap_or(now)
        .clamp(now - HISTORY_MS, now);
    transaction
        .execute(
            &Query::insert()
                .into_table(HelpRequests::Table)
                .columns([
                    HelpRequests::Id,
                    HelpRequests::DeviceId,
                    HelpRequests::UserKey,
                    HelpRequests::UserName,
                    HelpRequests::Message,
                    HelpRequests::Status,
                    HelpRequests::AskedAt,
                    HelpRequests::ReceivedAt,
                    HelpRequests::EndedAt,
                ])
                .values_panic([
                    id.into(),
                    device_id.into(),
                    report.user.id.as_str().into(),
                    user_name.as_str().into(),
                    message.as_str().into(),
                    status.as_str().into(),
                    asked_at.into(),
                    now.into(),
                    report.cancelled.then_some(now).into(),
                ])
                .to_owned(),
        )
        .await?;
    // One its user took back needs no picture of their screen.
    if let Some(jpeg) = jpeg.filter(|_| !report.cancelled) {
        // Make room for this one among the device's newest.
        let kept = Query::select()
            .column((
                HelpRequestScreenshots::Table,
                HelpRequestScreenshots::RequestId,
            ))
            .from(HelpRequestScreenshots::Table)
            .inner_join(
                HelpRequests::Table,
                Expr::col((HelpRequests::Table, HelpRequests::Id)).equals((
                    HelpRequestScreenshots::Table,
                    HelpRequestScreenshots::RequestId,
                )),
            )
            .and_where(Expr::col((HelpRequests::Table, HelpRequests::DeviceId)).eq(device_id))
            .order_by((HelpRequests::Table, HelpRequests::ReceivedAt), Order::Desc)
            .order_by((HelpRequests::Table, HelpRequests::Id), Order::Desc)
            .limit(MAX_DEVICE_SCREENSHOTS - 1)
            .to_owned();
        let of_device = Query::select()
            .column(HelpRequests::Id)
            .from(HelpRequests::Table)
            .and_where(Expr::col(HelpRequests::DeviceId).eq(device_id))
            .to_owned();
        transaction
            .execute(
                &Query::delete()
                    .from_table(HelpRequestScreenshots::Table)
                    .and_where(Expr::col(HelpRequestScreenshots::RequestId).in_subquery(of_device))
                    .and_where(Expr::col(HelpRequestScreenshots::RequestId).not_in_subquery(kept))
                    .to_owned(),
            )
            .await?;
        transaction
            .execute(
                &Query::insert()
                    .into_table(HelpRequestScreenshots::Table)
                    .columns([
                        HelpRequestScreenshots::RequestId,
                        HelpRequestScreenshots::JpegEncrypted,
                        HelpRequestScreenshots::ExpiresAt,
                    ])
                    .values_panic([
                        id.into(),
                        state
                            .instance_key
                            .encrypt(&screenshot_context(id), &jpeg)
                            .into(),
                        (now + SCREENSHOT_MS).into(),
                    ])
                    .to_owned(),
            )
            .await?;
    }
    let request = get(&mut transaction, id)
        .await?
        .ok_or_else(ApiError::internal)?;
    audit::record(
        &mut transaction,
        &device_actor(&user_name, &device.name),
        "help_request.create",
        Target::help_request(id),
        json!({
            "device_id": device_id,
            "device_name": device.name,
            "device_user_id": report.user.id,
            "screenshot": request.has_screenshot,
            "cancelled": report.cancelled,
        }),
    )
    .await?;
    transaction.commit().await?;
    tracing::info!(device_id, request_id = id, "a user asked for help");
    if !report.cancelled {
        let instance = state.settings.get(&state.database).await?;
        notifications::dispatch(
            state,
            settings.channel_ids.clone(),
            notification(
                &request,
                &instance.instance_name,
                &state.config.public_origin(),
            ),
        );
    }
    changed(state, request);
    Ok(())
}

fn notification(request: &HelpRequest, instance_name: &str, origin: &str) -> Notification {
    let device = match &request.company_name {
        Some(company) => format!("{} ({company})", request.device_name),
        None => request.device_name.clone(),
    };
    let mut body = format!(
        "{} asked for help on {device}, on {instance_name}:\n\n{}\n",
        request.user_name, request.message
    );
    if request.has_screenshot {
        body.push_str("\nThey sent a screenshot, which is on the website.\n");
    }
    let data = json!({
        "id": request.id,
        "device_id": request.device_id,
        "device_name": request.device_name,
        "company_id": request.company_id,
        "company_name": request.company_name,
        "user_name": request.user_name,
        "message": request.message,
        "has_screenshot": request.has_screenshot,
        "asked_at": request.asked_at,
    });
    Notification {
        event: "help_request.created",
        summary: format!(
            "{} on {} asked for help",
            request.user_name, request.device_name
        ),
        body,
        tone: Tone::Warning,
        link: Some(Link {
            label: "See the request".to_owned(),
            url: format!("{origin}/help-requests?request={}", request.id),
        }),
        data: [("help_request".to_owned(), data)].into_iter().collect(),
    }
}

/// Tells the website and the device's tray about `request`.
fn changed(state: &AppState, request: HelpRequest) {
    let engine: &Engine = &state.support;
    engine.device_changed(&request.device_id);
    engine.publish(request);
}

/// Ends a request, and shortens how long its screenshot is kept.
async fn end(
    executor: &mut impl Executor,
    id: &str,
    status: HelpRequestStatus,
    closed_by_user_id: Option<&str>,
    now: i64,
) -> db::Result<bool> {
    let ended = executor
        .execute(
            &Query::update()
                .table(HelpRequests::Table)
                .value(HelpRequests::Status, status.as_str())
                .value(HelpRequests::ClosedByUserId, closed_by_user_id)
                .value(HelpRequests::EndedAt, now)
                .and_where(Expr::col(HelpRequests::Id).eq(id))
                .and_where(Expr::col(HelpRequests::Status).is_in(["open", "claimed"]))
                .to_owned(),
        )
        .await?;
    executor
        .execute(
            &Query::update()
                .table(HelpRequestScreenshots::Table)
                .value(HelpRequestScreenshots::ExpiresAt, now + ENDED_SCREENSHOT_MS)
                .and_where(Expr::col(HelpRequestScreenshots::RequestId).eq(id))
                .and_where(
                    Expr::col(HelpRequestScreenshots::ExpiresAt).gt(now + ENDED_SCREENSHOT_MS),
                )
                .to_owned(),
        )
        .await?;
    Ok(ended > 0)
}

/// What a technician does with a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Claim,
    /// Puts a claimed request back in the queue.
    Release,
    Close,
}

/// Takes `step` on the request for `actor`, whom the caller has checked.
pub async fn step(
    state: &AppState,
    actor: &crate::auth::Authorized,
    request: &HelpRequest,
    step: Step,
) -> Result<HelpRequest, ApiError> {
    let now = now_ms();
    let user_id = actor.user.id.as_str();
    let mut transaction = state.database.begin().await?;
    let update = |status: HelpRequestStatus, claimed_by: Option<&str>| {
        Query::update()
            .table(HelpRequests::Table)
            .value(HelpRequests::Status, status.as_str())
            .value(HelpRequests::ClaimedByUserId, claimed_by)
            .value(HelpRequests::ClaimedAt, claimed_by.map(|_| now))
            .and_where(Expr::col(HelpRequests::Id).eq(request.id.as_str()))
            .to_owned()
    };
    let (action, done) = match step {
        Step::Claim => (
            "help_request.claim",
            transaction
                .execute(
                    update(HelpRequestStatus::Claimed, Some(user_id))
                        .and_where(Expr::col(HelpRequests::Status).eq("open")),
                )
                .await?
                > 0,
        ),
        Step::Release => (
            "help_request.release",
            transaction
                .execute(
                    update(HelpRequestStatus::Open, None)
                        .and_where(Expr::col(HelpRequests::Status).eq("claimed")),
                )
                .await?
                > 0,
        ),
        Step::Close => (
            "help_request.close",
            end(
                &mut transaction,
                &request.id,
                HelpRequestStatus::Closed,
                Some(user_id),
                now,
            )
            .await?,
        ),
    };
    if !done {
        drop(transaction);
        let current = get(&mut &state.database, &request.id).await?;
        return Err(match current {
            Some(current) if current.status == HelpRequestStatus::Claimed => {
                ApiError::conflict(format!(
                    "{} already claimed this request",
                    current.claimed_by.as_deref().unwrap_or("Someone")
                ))
                .with_code("already_claimed")
            }
            Some(current) if current.status == HelpRequestStatus::Open => {
                ApiError::conflict("nobody has claimed this request").with_code("not_claimed")
            }
            _ => ApiError::conflict("this request is already over").with_code("request_ended"),
        });
    }
    audit::record(
        &mut transaction,
        &actor.actor(),
        action,
        Target::help_request(&request.id),
        json!({
            "device_id": request.device_id,
            "device_name": request.device_name,
            "user_name": request.user_name,
            "claimed_by_user_id": request.claimed_by_user_id,
        }),
    )
    .await?;
    let after = get(&mut transaction, &request.id)
        .await?
        .ok_or_else(ApiError::internal)?;
    transaction.commit().await?;
    match step {
        Step::Claim => {}
        Step::Release => {
            end_session(
                state,
                &request.device_id,
                &request.id,
                "the help request was given back",
            )
            .await;
        }
        Step::Close => {
            end_session(
                state,
                &request.device_id,
                &request.id,
                "the help request was closed",
            )
            .await;
        }
    }
    changed(state, after.clone());
    Ok(after)
}

/// Ends the device's session if it was started from the request, whose
/// approval is over.
async fn end_session(state: &AppState, device_id: &str, request_id: &str, reason: &'static str) {
    if let Err(error) = state
        .sessions
        .end_for_help_request(state, device_id, request_id, reason)
        .await
    {
        // The session checks its request again when it resumes, and its
        // Agent when it is told of the change.
        tracing::warn!(
            device_id,
            request_id,
            error = error.message(),
            "could not end a help request's session"
        );
    }
}

/// Whether the technician `user_id` holds the request on the device:
/// claimed by them, and not over.
pub async fn held_by(
    executor: &mut impl Executor,
    request_id: &str,
    device_id: &str,
    user_id: &str,
) -> db::Result<bool> {
    let row: Option<(String,)> = executor
        .fetch_optional(
            &Query::select()
                .column(HelpRequests::Id)
                .from(HelpRequests::Table)
                .and_where(Expr::col(HelpRequests::Id).eq(request_id))
                .and_where(Expr::col(HelpRequests::DeviceId).eq(device_id))
                .and_where(Expr::col(HelpRequests::Status).eq("claimed"))
                .and_where(Expr::col(HelpRequests::ClaimedByUserId).eq(user_id))
                .to_owned(),
        )
        .await?;
    Ok(row.is_some())
}

/// Checks that the technician may start a session from the request: they
/// [hold](held_by) it, and it was asked within the time it approves for.
pub async fn check_approval(
    executor: &mut impl Executor,
    request_id: &str,
    device_id: &str,
    user_id: &str,
) -> Result<(), ApiError> {
    if !held_by(executor, request_id, device_id, user_id).await? {
        return Err(
            ApiError::conflict("this help request is closed or not claimed by you")
                .with_code("help_request_unavailable"),
        );
    }
    let (asked_at,): (i64,) = executor
        .fetch_one(
            &Query::select()
                .column(HelpRequests::AskedAt)
                .from(HelpRequests::Table)
                .and_where(Expr::col(HelpRequests::Id).eq(request_id))
                .to_owned(),
        )
        .await?;
    if asked_at + APPROVAL_MS <= now_ms() {
        return Err(ApiError::conflict(
            "the user asked too long ago for this request to let you connect; connect from the device instead",
        )
        .with_code("help_request_unavailable"));
    }
    Ok(())
}

/// The request's screenshot, opened, if it still has one.
pub async fn open_screenshot(
    state: &AppState,
    executor: &mut impl Executor,
    request_id: &str,
) -> anyhow::Result<Option<Vec<u8>>> {
    let row: Option<(Vec<u8>,)> = executor
        .fetch_optional(
            &Query::select()
                .column(HelpRequestScreenshots::JpegEncrypted)
                .from(HelpRequestScreenshots::Table)
                .and_where(Expr::col(HelpRequestScreenshots::RequestId).eq(request_id))
                .and_where(Expr::col(HelpRequestScreenshots::ExpiresAt).gt(now_ms()))
                .to_owned(),
        )
        .await?;
    row.map(|(sealed,)| {
        state
            .instance_key
            .decrypt(&screenshot_context(request_id), &sealed)
    })
    .transpose()
}
