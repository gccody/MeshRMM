//! The audit log: who did what, to what, from where.
use std::net::IpAddr;

use sea_query::{Expr, ExprTrait, LikeExpr, Order, Query};
use serde::Serialize;
use serde_json::Value;

use crate::{
    db::{self, Executor, tables::AuditEvents},
    time::now_ms,
};

/// Who an event is attributed to.
#[derive(Debug, Clone)]
pub struct Actor {
    /// `None` for the server itself, the admin CLI, or an anonymous request.
    pub user_id: Option<String>,
    /// The user's email, or a description such as "admin CLI". Kept on the
    /// event so it stays readable after the user is deleted.
    pub label: String,
    pub ip: Option<IpAddr>,
    /// The personal API token the user acted with, if not the website.
    pub api_token: Option<TokenRef>,
}

/// A personal API token, as the audit log names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TokenRef {
    pub id: String,
    pub name: String,
}

impl Actor {
    pub fn user(user_id: &str, email: &str, ip: Option<IpAddr>) -> Self {
        Self {
            user_id: Some(user_id.to_owned()),
            label: email.to_owned(),
            ip,
            api_token: None,
        }
    }

    pub fn anonymous(ip: IpAddr) -> Self {
        Self {
            user_id: None,
            label: "anonymous".to_owned(),
            ip: Some(ip),
            api_token: None,
        }
    }

    /// The server acting on its own, such as its backup schedule.
    pub fn server(label: &str) -> Self {
        Self {
            user_id: None,
            label: label.to_owned(),
            ip: None,
            api_token: None,
        }
    }

    pub fn cli() -> Self {
        Self {
            user_id: None,
            label: "admin CLI".to_owned(),
            ip: None,
            api_token: None,
        }
    }
}

/// What an event is about.
#[derive(Debug, Clone, Copy)]
pub struct Target<'a> {
    pub kind: &'a str,
    pub id: &'a str,
}

impl<'a> Target<'a> {
    pub fn user(id: &'a str) -> Self {
        Self { kind: "user", id }
    }

    pub fn role(id: &'a str) -> Self {
        Self { kind: "role", id }
    }

    pub fn invitation(id: &'a str) -> Self {
        Self {
            kind: "invitation",
            id,
        }
    }

    pub fn device(id: &'a str) -> Self {
        Self { kind: "agent", id }
    }

    pub fn company(id: &'a str) -> Self {
        Self {
            kind: "company",
            id,
        }
    }

    pub fn tag(id: &'a str) -> Self {
        Self { kind: "tag", id }
    }

    pub fn agent_installer(id: &'a str) -> Self {
        Self {
            kind: "agent_installer",
            id,
        }
    }

    pub fn deployment_token(id: &'a str) -> Self {
        Self {
            kind: "deployment_token",
            id,
        }
    }

    pub fn toolbox_script(id: &'a str) -> Self {
        Self {
            kind: "toolbox_script",
            id,
        }
    }

    pub fn toolbox_file(id: &'a str) -> Self {
        Self {
            kind: "toolbox_file",
            id,
        }
    }

    pub fn scim_group(id: &'a str) -> Self {
        Self {
            kind: "scim_group",
            id,
        }
    }

    pub fn scim_token(id: &'a str) -> Self {
        Self {
            kind: "scim_token",
            id,
        }
    }

    pub fn alert(id: &'a str) -> Self {
        Self { kind: "alert", id }
    }

    pub fn alert_rule(id: &'a str) -> Self {
        Self {
            kind: "alert_rule",
            id,
        }
    }

    pub fn notification_channel(id: &'a str) -> Self {
        Self {
            kind: "notification_channel",
            id,
        }
    }

    pub fn job(id: &'a str) -> Self {
        Self { kind: "job", id }
    }

    pub fn local_admin_policy(id: &'a str) -> Self {
        Self {
            kind: "local_admin_policy",
            id,
        }
    }

    pub fn update_rule(id: &'a str) -> Self {
        Self {
            kind: "update_rule",
            id,
        }
    }

    pub fn help_request(id: &'a str) -> Self {
        Self {
            kind: "help_request",
            id,
        }
    }

    /// The default's `id` is `default`, a company's own its company's.
    pub fn tray_settings(id: &'a str) -> Self {
        Self {
            kind: "tray_settings",
            id,
        }
    }

    pub fn self_service_item(id: &'a str) -> Self {
        Self {
            kind: "self_service_item",
            id,
        }
    }

    pub fn automation_policy(id: &'a str) -> Self {
        Self {
            kind: "automation_policy",
            id,
        }
    }

    pub fn api_token(id: &'a str) -> Self {
        Self {
            kind: "api_token",
            id,
        }
    }

    /// A backup of the server, by its file name.
    pub fn backup(name: &'a str) -> Self {
        Self {
            kind: "backup",
            id: name,
        }
    }

    pub fn quick_support(id: &'a str) -> Self {
        Self {
            kind: "quick_support",
            id,
        }
    }

    pub fn settings() -> Self {
        Self {
            kind: "settings",
            id: "instance",
        }
    }
}

/// Records an event. Pass the transaction that makes the change, so the
/// change and its record commit together.
pub async fn record(
    executor: &mut impl Executor,
    actor: &Actor,
    action: &str,
    target: Target<'_>,
    metadata: Value,
) -> db::Result<()> {
    // The event's time is the one in its ID. The uuid crate keeps a
    // process's IDs increasing even when the wall clock steps back, so the
    // log, newest first by time and then ID, keeps the order events
    // happened in.
    let id = uuid::Uuid::now_v7();
    let created_at = id.get_timestamp().map_or_else(now_ms, |time| {
        let (seconds, nanos) = time.to_unix();
        i64::try_from(seconds).map_or(i64::MAX, |seconds| {
            seconds * 1000 + i64::from(nanos / 1_000_000)
        })
    });
    executor
        .execute(
            &Query::insert()
                .into_table(AuditEvents::Table)
                .columns([
                    AuditEvents::Id,
                    AuditEvents::ActorUserId,
                    AuditEvents::ActorLabel,
                    AuditEvents::Action,
                    AuditEvents::TargetType,
                    AuditEvents::TargetId,
                    AuditEvents::MetadataJson,
                    AuditEvents::Ip,
                    AuditEvents::ApiTokenId,
                    AuditEvents::ApiTokenName,
                    AuditEvents::CreatedAt,
                ])
                .values_panic([
                    id.to_string().into(),
                    actor.user_id.clone().into(),
                    actor.label.clone().into(),
                    action.into(),
                    target.kind.into(),
                    target.id.into(),
                    metadata.to_string().into(),
                    actor.ip.map(|ip| ip.to_string()).into(),
                    actor
                        .api_token
                        .as_ref()
                        .map(|token| token.id.clone())
                        .into(),
                    actor
                        .api_token
                        .as_ref()
                        .map(|token| token.name.clone())
                        .into(),
                    created_at.into(),
                ])
                .to_owned(),
        )
        .await?;
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub id: String,
    pub actor_user_id: Option<String>,
    pub actor_label: String,
    pub action: String,
    pub target_type: String,
    pub target_id: String,
    pub metadata: Value,
    pub ip: Option<String>,
    /// The personal API token the user acted with.
    pub api_token: Option<TokenRef>,
    pub created_at: i64,
}

#[derive(sqlx::FromRow)]
struct EventRow {
    id: String,
    actor_user_id: Option<String>,
    actor_label: String,
    action: String,
    target_type: String,
    target_id: String,
    metadata_json: String,
    ip: Option<String>,
    api_token_id: Option<String>,
    api_token_name: Option<String>,
    created_at: i64,
}

fn event_columns() -> [AuditEvents; 11] {
    [
        AuditEvents::Id,
        AuditEvents::ActorUserId,
        AuditEvents::ActorLabel,
        AuditEvents::Action,
        AuditEvents::TargetType,
        AuditEvents::TargetId,
        AuditEvents::MetadataJson,
        AuditEvents::Ip,
        AuditEvents::ApiTokenId,
        AuditEvents::ApiTokenName,
        AuditEvents::CreatedAt,
    ]
}

impl From<EventRow> for Event {
    fn from(row: EventRow) -> Self {
        Self {
            metadata: serde_json::from_str(&row.metadata_json).unwrap_or(Value::Null),
            id: row.id,
            actor_user_id: row.actor_user_id,
            actor_label: row.actor_label,
            action: row.action,
            target_type: row.target_type,
            target_id: row.target_id,
            ip: row.ip,
            api_token: row.api_token_id.map(|id| TokenRef {
                id,
                name: row.api_token_name.unwrap_or_default(),
            }),
            created_at: row.created_at,
        }
    }
}

#[derive(Debug, Default)]
pub struct Filter {
    pub actor_user_id: Option<String>,
    pub target: Option<(String, String)>,
    /// An exact action, or a prefix ending in `.` such as `user.`.
    pub action: Option<String>,
    /// Only events done with this personal API token.
    pub api_token_id: Option<String>,
    /// Only events before this one in the log's newest-first order.
    pub before: Option<(i64, String)>,
}

/// The newest events matching `filter`, up to `limit`.
pub async fn list(
    executor: &mut impl Executor,
    filter: &Filter,
    limit: u64,
) -> db::Result<Vec<Event>> {
    let mut select = Query::select();
    select
        .columns(event_columns())
        .from(AuditEvents::Table)
        .order_by(AuditEvents::CreatedAt, Order::Desc)
        .order_by(AuditEvents::Id, Order::Desc)
        .limit(limit);
    if let Some(actor) = &filter.actor_user_id {
        select.and_where(Expr::col(AuditEvents::ActorUserId).eq(actor.as_str()));
    }
    if let Some(token) = &filter.api_token_id {
        select.and_where(Expr::col(AuditEvents::ApiTokenId).eq(token.as_str()));
    }
    if let Some((kind, id)) = &filter.target {
        select
            .and_where(Expr::col(AuditEvents::TargetType).eq(kind.as_str()))
            .and_where(Expr::col(AuditEvents::TargetId).eq(id.as_str()));
    }
    if let Some(action) = &filter.action {
        if action.ends_with('.') {
            let pattern = action
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            select.and_where(
                Expr::col(AuditEvents::Action)
                    .like(LikeExpr::new(format!("{pattern}%")).escape('\\')),
            );
        } else {
            select.and_where(Expr::col(AuditEvents::Action).eq(action.as_str()));
        }
    }
    if let Some((created_at, id)) = &filter.before {
        select.and_where(
            Expr::col(AuditEvents::CreatedAt)
                .lt(*created_at)
                .or(Expr::col(AuditEvents::CreatedAt)
                    .eq(*created_at)
                    .and(Expr::col(AuditEvents::Id).lt(id.as_str()))),
        );
    }
    let rows: Vec<EventRow> = executor.fetch_all(&select).await?;
    Ok(rows.into_iter().map(Event::from).collect())
}

#[derive(sqlx::FromRow)]
struct NumberedRow {
    sequence: i64,
    #[sqlx(flatten)]
    event: EventRow,
}

/// The events the exporter numbered after `sequence`, in order, up to `limit`.
pub async fn numbered_after(
    executor: &mut impl Executor,
    sequence: i64,
    limit: u64,
) -> db::Result<Vec<(i64, Event)>> {
    let rows: Vec<NumberedRow> = executor
        .fetch_all(
            &Query::select()
                .column(AuditEvents::Sequence)
                .columns(event_columns())
                .from(AuditEvents::Table)
                .and_where(Expr::col(AuditEvents::Sequence).gt(sequence))
                .order_by(AuditEvents::Sequence, Order::Asc)
                .limit(limit)
                .to_owned(),
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.sequence, row.event.into()))
        .collect())
}
