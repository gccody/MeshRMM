//! Notification channels: where the server tells people that something
//! happened, such as an alert being raised. See docs/alerts.md.
//!
//! A channel is an email to chosen users and everyone holding chosen roles,
//! sent through the server's SMTP settings; a webhook, a signed JSON POST to
//! a URL; or a message through a chat or push service (Slack, Discord,
//! Microsoft Teams, ntfy, Pushover or Telegram), in the form that service
//! takes ([`services`]). Whatever notifies (alert rules and automation
//! policies) names its channels and hands [`dispatch`] a [`Notification`],
//! which only queues it. Each channel has one queue and, while it has
//! something to deliver, one worker ([`queue`]), so a burst can't open more
//! than a few connections: notifications are delivered in the order they
//! were dispatched, up to [`queue::MAX_WAITING`] wait and later ones are
//! dropped, email and service channels send many waiting notifications as
//! one digest, and webhook and service channels retry failed requests a few
//! times. Each channel keeps how its last deliveries went. Notifications
//! waiting, or waiting for a retry, are lost if the server stops.
pub mod email;
pub mod queue;
pub mod services;
pub mod webhook;

use std::{sync::Arc, time::Duration};

use sea_query::{Expr, ExprTrait, Order, Query};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{
    db::{self, Database, Executor, tables::NotificationChannels},
    http::AppState,
    time::now_ms,
};

/// The encryption context of a channel's secret: a webhook's signing
/// secret, an ntfy access token, a Pushover application token or a Telegram
/// bot token.
pub fn secret_context(channel_id: &str) -> String {
    format!("notification-channel:{channel_id}:secret")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Email,
    Webhook,
    Slack,
    Discord,
    Teams,
    Ntfy,
    Pushover,
    Telegram,
}

impl Kind {
    pub const ALL: [Self; 8] = [
        Self::Email,
        Self::Webhook,
        Self::Slack,
        Self::Discord,
        Self::Teams,
        Self::Ntfy,
        Self::Pushover,
        Self::Telegram,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Email => "email",
            Self::Webhook => "webhook",
            Self::Slack => "slack",
            Self::Discord => "discord",
            Self::Teams => "teams",
            Self::Ntfy => "ntfy",
            Self::Pushover => "pushover",
            Self::Telegram => "telegram",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == text)
    }

    /// What delivery errors call the receiver.
    pub fn receiver(self) -> &'static str {
        match self {
            Self::Email => "the mail server",
            Self::Webhook => "the webhook",
            Self::Slack => "Slack",
            Self::Discord => "Discord",
            Self::Teams => "Microsoft Teams",
            Self::Ntfy => "ntfy",
            Self::Pushover => "Pushover",
            Self::Telegram => "Telegram",
        }
    }

    /// Whether the channel posts to a URL it is given.
    pub fn has_url(self) -> bool {
        matches!(
            self,
            Self::Webhook | Self::Slack | Self::Discord | Self::Teams | Self::Ntfy
        )
    }

    /// Whether the channel is a chat or push service, which gets a message
    /// in its own form, one at a time, and a digest for a burst.
    pub fn is_service(self) -> bool {
        !matches!(self, Self::Email | Self::Webhook)
    }
}

/// How a notification should look and sound: its color, and its priority on
/// services that have one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tone {
    /// Something got better, such as an alert being resolved: quiet.
    Resolved,
    Info,
    Warning,
    Critical,
}

/// Where a notification's reader can see more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// What the link shows, such as "See the device's alerts".
    pub label: String,
    pub url: String,
}

/// Something to tell a channel's recipients.
#[derive(Debug, Clone, PartialEq)]
pub struct Notification {
    /// What happened, such as `alert.raised`. Webhooks get it as `event`.
    pub event: &'static str,
    /// One line: the email's subject, the webhook's `summary` and `text`, and
    /// a service message's title.
    pub summary: String,
    /// Plain text, without the link: the email's body, and a service
    /// message's text.
    pub body: String,
    pub tone: Tone,
    /// Where to see more, under the body.
    pub link: Option<Link>,
    /// What the webhook's JSON body carries besides its envelope, such as
    /// `{"alert": {...}}`.
    pub data: Map<String, Value>,
}

impl Notification {
    /// The body with the link under it, for email.
    pub fn text(&self) -> String {
        match &self.link {
            Some(link) => format!("{}\n{}: {}\n", self.body, link.label, link.url),
            None => self.body.clone(),
        }
    }
}

/// One notification standing for many that came at once: how many, and
/// each one's summary, up to `max_lines` of them. `medium` is what it
/// arrives as, such as "email".
pub fn digest(
    notifications: &[&Notification],
    instance_name: &str,
    origin: &str,
    medium: &str,
    max_lines: usize,
) -> Notification {
    let count = notifications.len();
    let event = notifications
        .first()
        .map(|first| first.event)
        .filter(|event| notifications.iter().all(|other| other.event == *event));
    let what = match event {
        Some("alert.raised") => "alerts raised",
        Some("alert.resolved") => "alerts resolved",
        Some("alert.severity_changed") => "alerts changed severity",
        _ => "notifications",
    };
    let mut body = format!(
        "{count} notifications from {instance_name} came at once, so they are listed in this one {medium}:\n\n"
    );
    for notification in notifications.iter().take(max_lines) {
        body.push_str(&notification.summary);
        body.push('\n');
    }
    if count > max_lines {
        body.push_str(&format!("and {} more\n", count - max_lines));
    }
    let alerts = notifications
        .iter()
        .all(|notification| notification.event.starts_with("alert."));
    Notification {
        event: "digest",
        summary: format!("{count} {what} on {instance_name}"),
        body,
        tone: notifications
            .iter()
            .map(|notification| notification.tone)
            .max()
            .unwrap_or(Tone::Info),
        link: Some(Link {
            label: "See them".to_owned(),
            url: if alerts {
                format!("{origin}/alerts")
            } else {
                origin.to_owned()
            },
        }),
        data: Map::new(),
    }
}

/// A channel as stored.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Channel {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub enabled: bool,
    /// Where a webhook, Slack, Discord, Teams or ntfy channel posts.
    pub url: Option<String>,
    /// The channel's secret, sealed with the instance key; see
    /// [`secret_context`].
    pub secret_encrypted: Option<Vec<u8>>,
    /// Who a Pushover (a user or group key) or Telegram (a chat ID) channel
    /// messages.
    pub recipient: Option<String>,
    pub last_delivery_at: Option<i64>,
    pub last_delivery_error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Channel {
    pub fn kind(&self) -> Option<Kind> {
        Kind::parse(&self.kind)
    }
}

pub fn select() -> sea_query::SelectStatement {
    Query::select()
        .columns([
            NotificationChannels::Id,
            NotificationChannels::Name,
            NotificationChannels::Kind,
            NotificationChannels::Enabled,
            NotificationChannels::Url,
            NotificationChannels::SecretEncrypted,
            NotificationChannels::Recipient,
            NotificationChannels::LastDeliveryAt,
            NotificationChannels::LastDeliveryError,
            NotificationChannels::CreatedAt,
            NotificationChannels::UpdatedAt,
        ])
        .from(NotificationChannels::Table)
        .order_by(NotificationChannels::Name, Order::Asc)
        .to_owned()
}

pub async fn by_id(executor: &mut impl Executor, id: &str) -> db::Result<Option<Channel>> {
    executor
        .fetch_optional(
            &select()
                .and_where(Expr::col(NotificationChannels::Id).eq(id))
                .to_owned(),
        )
        .await
}

/// Queues `notification` for each of `channel_ids`; each channel's worker
/// delivers it if the channel is turned on. See [`queue`].
pub fn dispatch(state: &AppState, mut channel_ids: Vec<String>, notification: Notification) {
    channel_ids.sort_unstable();
    channel_ids.dedup();
    if channel_ids.is_empty() {
        return;
    }
    let notification = Arc::new(notification);
    for channel_id in state.notifications.push(&channel_ids, &notification) {
        tokio::spawn(queue::run(state.clone(), channel_id));
    }
}

/// Delivers `notification` once, records how it went on the channel, and
/// returns the error, for a test the user is waiting on.
pub async fn deliver_now(
    state: &AppState,
    channel: &Channel,
    notification: &Notification,
) -> Result<(), String> {
    let outcome = attempt_delivery(state, channel, notification)
        .await
        .map_err(|failure| failure.message);
    record(&state.database, &channel.id, outcome.clone()).await;
    outcome
}

/// Why a delivery failed, and whether trying again might help.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub message: String,
    pub retry: bool,
    /// How long the receiver asked us to wait before trying again.
    pub retry_after: Option<Duration>,
}

impl Failure {
    pub(crate) fn permanent(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retry: false,
            retry_after: None,
        }
    }

    pub(crate) fn transient(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retry: true,
            retry_after: None,
        }
    }
}

async fn attempt_delivery(
    state: &AppState,
    channel: &Channel,
    notification: &Notification,
) -> Result<(), Failure> {
    let kind = channel
        .kind()
        .ok_or_else(|| Failure::permanent("the channel's kind is unknown"))?;
    if kind == Kind::Email {
        return email::send(state, &channel.id, &[notification]).await;
    }
    let secret = channel
        .secret_encrypted
        .as_deref()
        .map(|sealed| {
            state
                .instance_key
                .decrypt(&secret_context(&channel.id), sealed)
                .map_err(|_| Failure::permanent("the channel's secret can't be decrypted"))
        })
        .transpose()?;
    let request = if kind == Kind::Webhook {
        let url = channel
            .url
            .as_deref()
            .ok_or_else(|| Failure::permanent("the webhook has no URL"))?;
        webhook::request(
            url,
            secret.as_deref(),
            notification,
            &state.config.public_origin(),
        )
    } else {
        let secret = secret
            .map(String::from_utf8)
            .transpose()
            .map_err(|_| Failure::permanent("the channel's secret isn't text"))?;
        services::request(
            kind,
            &services::Destination {
                url: channel.url.as_deref(),
                secret: secret.as_deref(),
                recipient: channel.recipient.as_deref(),
            },
            notification,
            now_ms(),
        )?
    };
    webhook::post(kind.receiver(), request).await
}

/// Keeps how the channel's latest deliveries went, for the website.
async fn record(database: &Database, channel_id: &str, outcome: Result<(), String>) {
    let recorded = database
        .execute(
            &Query::update()
                .table(NotificationChannels::Table)
                .value(NotificationChannels::LastDeliveryAt, now_ms())
                .value(NotificationChannels::LastDeliveryError, outcome.err())
                .and_where(Expr::col(NotificationChannels::Id).eq(channel_id))
                .to_owned(),
        )
        .await;
    if let Err(error) = recorded {
        tracing::warn!(channel_id, %error, "could not record a notification delivery");
    }
}

/// What a channel's test sends.
pub fn test_notification(instance_name: &str, channel_name: &str, origin: &str) -> Notification {
    Notification {
        event: "test",
        summary: format!("Test notification from {instance_name}"),
        body: format!(
            "This is a test of the notification channel \"{channel_name}\" on {instance_name}. \
             It's working.\n"
        ),
        tone: Tone::Info,
        link: Some(Link {
            label: "See the channels".to_owned(),
            url: format!("{origin}/notification-channels"),
        }),
        data: Map::new(),
    }
}
