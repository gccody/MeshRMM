//! Chat and push service channels: Slack, Discord, Microsoft Teams, ntfy,
//! Pushover and Telegram. Each gets the request its service understands,
//! built here from a notification; [`webhook::post`] sends it.
//!
//! - **Slack**: an incoming webhook URL. The summary, linked, then the body
//!   in an attachment colored by the notification's tone.
//! - **Discord**: a channel webhook URL. One embed: the summary as its
//!   linked title, the body, the tone's color and the time.
//! - **Microsoft Teams**: the URL of a Workflows "when a Teams webhook
//!   request is received" flow. An Adaptive Card with the summary, the body
//!   and a button for the link.
//! - **ntfy**: a topic URL, such as `https://ntfy.sh/meshrmm-alerts`, and an
//!   optional access token. Published as JSON to the server, with the tone as
//!   its priority and an emoji tag, and the link as the click action.
//! - **Pushover**: an application token and a user or group key. The tone is
//!   the priority: critical is high, resolved is quiet.
//! - **Telegram**: a bot token and a chat ID or `@channel`. HTML, with an
//!   emoji for the tone.
//!
//! Each service limits how long a message can be; longer bodies are cut
//! short with an ellipsis.
use serde_json::{Value, json};

use super::{Failure, Kind, Notification, Tone, webhook::Request};

pub const PUSHOVER_API: &str = "https://api.pushover.net/1/messages.json";
pub const TELEGRAM_API: &str = "https://api.telegram.org";

/// Where a service channel sends, as stored.
#[derive(Debug, Clone, Copy, Default)]
pub struct Destination<'a> {
    pub url: Option<&'a str>,
    pub secret: Option<&'a str>,
    pub recipient: Option<&'a str>,
}

/// The request that tells `kind`'s service about `notification`. `sent_at`
/// is when, in Unix milliseconds.
pub fn request(
    kind: Kind,
    destination: &Destination,
    notification: &Notification,
    sent_at: i64,
) -> Result<Request, Failure> {
    let url = || {
        destination
            .url
            .ok_or_else(|| Failure::permanent("the channel has no URL"))
    };
    let secret = |what: &str| {
        destination
            .secret
            .ok_or_else(|| Failure::permanent(format!("the channel has no {what}")))
    };
    let recipient = |what: &str| {
        destination
            .recipient
            .ok_or_else(|| Failure::permanent(format!("the channel has no {what}")))
    };
    Ok(match kind {
        Kind::Slack => Request::json(url()?, &slack(notification, sent_at)),
        Kind::Discord => Request::json(url()?, &discord(notification, sent_at)),
        Kind::Teams => Request::json(url()?, &teams(notification)),
        Kind::Ntfy => {
            let (server, topic) = ntfy_topic(url()?).map_err(Failure::permanent)?;
            let mut request = Request::json(server, &ntfy(&topic, notification));
            if let Some(token) = destination.secret {
                request
                    .headers
                    .push(("authorization", format!("Bearer {token}")));
            }
            request
        }
        Kind::Pushover => Request {
            url: PUSHOVER_API.to_owned(),
            content_type: "application/x-www-form-urlencoded",
            headers: Vec::new(),
            body: pushover(
                secret("application token")?,
                recipient("user key")?,
                notification,
                sent_at,
            )
            .into_bytes(),
        },
        Kind::Telegram => Request::json(
            format!("{TELEGRAM_API}/bot{}/sendMessage", secret("bot token")?),
            &telegram(recipient("chat ID")?, notification),
        ),
        Kind::Email | Kind::Webhook => {
            return Err(Failure::permanent("the channel isn't a service"));
        }
    })
}

/// Checks a service channel's settings and returns them as stored: its URL,
/// whether it needs a secret, and its recipient. `secret` is the new secret,
/// if one was given.
pub fn validate(
    kind: Kind,
    url: Option<&str>,
    secret: Option<&str>,
    recipient: Option<&str>,
) -> Result<(Option<String>, Option<String>), String> {
    let url = url.map(str::trim).filter(|url| !url.is_empty());
    let recipient = recipient.map(str::trim).filter(|text| !text.is_empty());
    let need_url = || {
        url.ok_or_else(|| format!("{} needs a URL", article(kind)))
            .and_then(|url| super::webhook::validate_url(url).map_err(str::to_owned))
    };
    match kind {
        Kind::Slack | Kind::Discord | Kind::Teams => Ok((Some(need_url()?), None)),
        Kind::Ntfy => {
            let url = need_url()?;
            ntfy_topic(&url)?;
            if let Some(token) = secret
                && !valid_token(token)
            {
                return Err("the ntfy access token can't contain spaces".to_owned());
            }
            Ok((Some(url), None))
        }
        Kind::Pushover => {
            if let Some(token) = secret
                && !pushover_key(token)
            {
                return Err("the Pushover application token is 30 letters and digits".to_owned());
            }
            let key = recipient.ok_or("a Pushover channel needs a user or group key")?;
            if !pushover_key(key) {
                return Err("the Pushover user or group key is 30 letters and digits".to_owned());
            }
            Ok((None, Some(key.to_owned())))
        }
        Kind::Telegram => {
            if let Some(token) = secret
                && !telegram_token(token)
            {
                return Err(
                    "the Telegram bot token looks like 123456789:ABC-DEF…, as BotFather gives it"
                        .to_owned(),
                );
            }
            let chat = recipient.ok_or("a Telegram channel needs a chat ID")?;
            if !telegram_chat(chat) {
                return Err(
                    "the Telegram chat is a number, such as -1001234567890, or a public channel's @name"
                        .to_owned(),
                );
            }
            Ok((None, Some(chat.to_owned())))
        }
        Kind::Email | Kind::Webhook => Err("the channel isn't a service".to_owned()),
    }
}

/// What a service channel's secret is, for messages; `None` if it has none.
pub fn secret_name(kind: Kind) -> Option<&'static str> {
    match kind {
        Kind::Ntfy => Some("access token"),
        Kind::Pushover => Some("application token"),
        Kind::Telegram => Some("bot token"),
        _ => None,
    }
}

/// Whether a service channel can't deliver without its secret.
pub fn secret_required(kind: Kind) -> bool {
    matches!(kind, Kind::Pushover | Kind::Telegram)
}

fn article(kind: Kind) -> String {
    format!("a {} channel", kind.receiver())
}

fn valid_token(token: &str) -> bool {
    !token.is_empty() && token.len() <= 256 && token.chars().all(|c| c.is_ascii_graphic())
}

fn pushover_key(key: &str) -> bool {
    key.len() == 30 && key.chars().all(|c| c.is_ascii_alphanumeric())
}

fn telegram_token(token: &str) -> bool {
    let Some((bot, key)) = token.split_once(':') else {
        return false;
    };
    (1..=20).contains(&bot.len())
        && bot.chars().all(|c| c.is_ascii_digit())
        && (20..=100).contains(&key.len())
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn telegram_chat(chat: &str) -> bool {
    if let Some(name) = chat.strip_prefix('@') {
        return (5..=32).contains(&name.len())
            && name.starts_with(|c: char| c.is_ascii_alphabetic())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    }
    let digits = chat.strip_prefix('-').unwrap_or(chat);
    (1..=20).contains(&digits.len()) && digits.chars().all(|c| c.is_ascii_digit())
}

/// Splits an ntfy topic URL into the server's URL, where JSON is published,
/// and the topic: `https://ntfy.sh/alerts` is `https://ntfy.sh/` and
/// `alerts`.
pub fn ntfy_topic(url: &str) -> Result<(String, String), String> {
    let wrong = || {
        "the ntfy URL is the server's address and the topic, such as https://ntfy.sh/meshrmm-alerts"
            .to_owned()
    };
    let parsed = url::Url::parse(url).map_err(|_| wrong())?;
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(wrong());
    }
    let path = parsed.path();
    let (prefix, topic) = path.rsplit_once('/').ok_or_else(wrong)?;
    if topic.is_empty()
        || topic.len() > 64
        || !topic
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(wrong());
    }
    let mut server = parsed.clone();
    server.set_path(&format!("{prefix}/"));
    Ok((server.to_string(), topic.to_owned()))
}

/// `text` cut to at most `max` characters, ending in an ellipsis if cut.
fn shorten(text: &str, max: usize) -> String {
    let text = text.trim_end();
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut short: String = text.chars().take(max.saturating_sub(1)).collect();
    short.push('…');
    short
}

/// `text` cut to at most `max` bytes, on a character boundary.
fn shorten_bytes(text: &str, max: usize) -> String {
    let text = text.trim_end();
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max.saturating_sub('…'.len_utf8());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// The tone's color, as `0xRRGGBB`.
fn color(tone: Tone) -> u32 {
    match tone {
        Tone::Critical => 0xD9_30_25,
        Tone::Warning => 0xE3_74_00,
        Tone::Info => 0x1A_73_E8,
        Tone::Resolved => 0x18_80_38,
    }
}

fn emoji(tone: Tone) -> &'static str {
    match tone {
        Tone::Critical => "🚨",
        Tone::Warning => "⚠️",
        Tone::Info => "ℹ️",
        Tone::Resolved => "✅",
    }
}

fn iso_time(unix_ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(unix_ms)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Escapes Slack's control characters, `&`, `<` and `>`.
fn slack_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn slack(notification: &Notification, sent_at: i64) -> Value {
    let summary = slack_escape(&shorten(&notification.summary, 300));
    let text = match &notification.link {
        // A `|` would end the link's URL.
        Some(link) => format!("*<{}|{summary}>*", link.url.replace('|', "%7C")),
        None => format!("*{summary}*"),
    };
    json!({
        "text": text,
        "attachments": [{
            "color": format!("#{:06x}", color(notification.tone)),
            "fallback": shorten(&notification.summary, 300),
            "text": slack_escape(&shorten(&notification.body, 3000)),
            "ts": sent_at / 1000,
        }],
        "unfurl_links": false,
        "unfurl_media": false,
    })
}

/// Escapes the characters Discord's markdown formats with.
fn discord_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\\' | '*' | '_' | '~' | '`' | '|' | '[' | ']') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

pub fn discord(notification: &Notification, sent_at: i64) -> Value {
    let mut embed = json!({
        "title": shorten(&notification.summary, 256),
        "description": shorten(&discord_escape(&notification.body), 4096),
        "color": color(notification.tone),
        "timestamp": iso_time(sent_at),
    });
    if let Some(link) = &notification.link {
        embed["url"] = json!(link.url);
    }
    // Nothing in a notification pings anyone.
    json!({ "embeds": [embed], "allowed_mentions": { "parse": [] } })
}

/// A line of a Teams card. Device names, script output and event messages
/// are in it, so it is a text run, which is shown as it is: Teams reads a
/// `TextBlock` as Markdown, where whoever controls a device could put a link
/// that says one address and opens another.
fn teams_line(text: &str, spacing: &str) -> Value {
    json!({
        "type": "RichTextBlock",
        "inlines": [{ "type": "TextRun", "text": text }],
        "spacing": spacing,
    })
}

pub fn teams(notification: &Notification) -> Value {
    let mut title = teams_line(&shorten(&notification.summary, 300), "Default");
    title["inlines"][0]["weight"] = json!("Bolder");
    title["inlines"][0]["size"] = json!("Medium");
    title["inlines"][0]["color"] = json!(match notification.tone {
        Tone::Critical => "Attention",
        Tone::Warning => "Warning",
        Tone::Info => "Accent",
        Tone::Resolved => "Good",
    });
    let mut body = vec![title];
    // A text run keeps no line breaks, so each line is a block, and a blank
    // line spaces out the next.
    let mut spaced = true;
    for line in shorten(&notification.body, 4000).lines() {
        if line.trim().is_empty() {
            spaced = true;
            continue;
        }
        body.push(teams_line(line, if spaced { "Medium" } else { "None" }));
        spaced = false;
    }
    let mut card = json!({
        "$schema": "http://adaptivecards.io/schemas/adaptive-card.json",
        "type": "AdaptiveCard",
        "version": "1.4",
        "msteams": { "width": "Full" },
        // What screen readers announce for the card.
        "speak": shorten(&notification.summary, 300),
        "body": body,
    });
    if let Some(link) = &notification.link {
        card["actions"] =
            json!([{ "type": "Action.OpenUrl", "title": link.label, "url": link.url }]);
    }
    json!({
        "type": "message",
        "attachments": [{
            "contentType": "application/vnd.microsoft.card.adaptive",
            "contentUrl": null,
            "content": card,
        }],
    })
}

pub fn ntfy(topic: &str, notification: &Notification) -> Value {
    let (priority, tag) = match notification.tone {
        Tone::Critical => (5, "rotating_light"),
        Tone::Warning => (4, "warning"),
        Tone::Info => (3, "information_source"),
        Tone::Resolved => (2, "white_check_mark"),
    };
    let mut message = json!({
        "topic": topic,
        "title": shorten(&notification.summary, 250),
        // Longer messages become attachments.
        "message": shorten_bytes(&notification.body, 3900),
        "priority": priority,
        "tags": [tag],
    });
    if let Some(link) = &notification.link {
        message["click"] = json!(link.url);
    }
    message
}

pub fn pushover(token: &str, user: &str, notification: &Notification, sent_at: i64) -> String {
    let priority = match notification.tone {
        Tone::Critical => "1",
        Tone::Warning | Tone::Info => "0",
        Tone::Resolved => "-1",
    };
    let mut form = url::form_urlencoded::Serializer::new(String::new());
    form.append_pair("token", token)
        .append_pair("user", user)
        .append_pair("title", &shorten(&notification.summary, 250))
        .append_pair("message", &shorten(&notification.body, 1024))
        .append_pair("priority", priority)
        .append_pair("timestamp", &(sent_at / 1000).to_string());
    if let Some(link) = notification
        .link
        .as_ref()
        .filter(|link| link.url.len() <= 512)
    {
        form.append_pair("url", &link.url)
            .append_pair("url_title", &shorten(&link.label, 100));
    }
    form.finish()
}

fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub fn telegram(chat: &str, notification: &Notification) -> Value {
    let mut text = format!(
        "{} <b>{}</b>\n\n{}",
        emoji(notification.tone),
        html_escape(&shorten(&notification.summary, 300)),
        html_escape(&shorten(&notification.body, 3300)),
    );
    if let Some(link) = &notification.link {
        text.push_str(&format!(
            "\n\n<a href=\"{}\">{}</a>",
            html_escape(&link.url),
            html_escape(&link.label)
        ));
    }
    json!({
        "chat_id": chat,
        "text": text,
        "parse_mode": "HTML",
        "link_preview_options": { "is_disabled": true },
    })
}

#[cfg(test)]
mod tests {
    use serde_json::Map;

    use super::*;
    use crate::notifications::Link;

    const SENT_AT: i64 = 1_766_000_000_000;

    fn notification(tone: Tone) -> Notification {
        Notification {
            event: "alert.raised",
            summary: "Critical: Servers <offline> on FILE_SRV & co".into(),
            body: "Acme IT raised a critical alert on FILE_SRV.\n\nOffline for 16 minutes\nRule: Servers offline\n".into(),
            tone,
            link: Some(Link {
                label: "See the device's alerts".into(),
                url: "https://rmm.example.com/alerts?device=d1".into(),
            }),
            data: Map::new(),
        }
    }

    #[test]
    fn slack_links_the_summary_and_colors_the_body() {
        assert_eq!(
            slack(&notification(Tone::Critical), SENT_AT),
            json!({
                "text": "*<https://rmm.example.com/alerts?device=d1|Critical: Servers &lt;offline&gt; on FILE_SRV &amp; co>*",
                "attachments": [{
                    "color": "#d93025",
                    "fallback": "Critical: Servers <offline> on FILE_SRV & co",
                    "text": "Acme IT raised a critical alert on FILE_SRV.\n\nOffline for 16 minutes\nRule: Servers offline",
                    "ts": 1_766_000_000,
                }],
                "unfurl_links": false,
                "unfurl_media": false,
            })
        );
        let unlinked = Notification {
            link: None,
            ..notification(Tone::Info)
        };
        assert_eq!(
            slack(&unlinked, SENT_AT)["text"],
            "*Critical: Servers &lt;offline&gt; on FILE_SRV &amp; co*"
        );
    }

    #[test]
    fn discord_sends_one_embed_and_pings_nobody() {
        let body = discord(&notification(Tone::Resolved), SENT_AT);
        assert_eq!(
            body,
            json!({
                "embeds": [{
                    "title": "Critical: Servers <offline> on FILE_SRV & co",
                    "description": "Acme IT raised a critical alert on FILE\\_SRV.\n\nOffline for 16 minutes\nRule: Servers offline",
                    "url": "https://rmm.example.com/alerts?device=d1",
                    "color": 0x18_80_38,
                    "timestamp": "2025-12-17T19:33:20Z",
                }],
                "allowed_mentions": { "parse": [] },
            })
        );
        let long = Notification {
            summary: "s".repeat(300),
            body: "b".repeat(5000),
            ..notification(Tone::Info)
        };
        let embed = &discord(&long, SENT_AT)["embeds"][0];
        assert_eq!(embed["title"].as_str().unwrap().chars().count(), 256);
        assert_eq!(embed["description"].as_str().unwrap().chars().count(), 4096);
        assert!(embed["description"].as_str().unwrap().ends_with('…'));
    }

    #[test]
    fn teams_gets_an_adaptive_card_with_a_line_per_block() {
        let body = teams(&notification(Tone::Warning));
        assert_eq!(body["type"], "message");
        let attachment = &body["attachments"][0];
        assert_eq!(
            attachment["contentType"],
            "application/vnd.microsoft.card.adaptive"
        );
        let card = &attachment["content"];
        assert_eq!(card["type"], "AdaptiveCard");
        let blocks: Vec<(&str, &str)> = card["body"]
            .as_array()
            .unwrap()
            .iter()
            .map(|block| {
                // Text runs, unlike text blocks, aren't read as Markdown, so
                // nothing a device says can become a link.
                assert_eq!(block["type"], "RichTextBlock");
                assert_eq!(block["inlines"][0]["type"], "TextRun");
                (
                    block["inlines"][0]["text"].as_str().unwrap(),
                    block["spacing"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            blocks,
            [
                ("Critical: Servers <offline> on FILE_SRV & co", "Default"),
                ("Acme IT raised a critical alert on FILE_SRV.", "Medium"),
                ("Offline for 16 minutes", "Medium"),
                ("Rule: Servers offline", "None"),
            ]
        );
        assert_eq!(card["body"][0]["inlines"][0]["color"], "Warning");
        assert_eq!(
            card["speak"],
            "Critical: Servers <offline> on FILE_SRV & co"
        );
        assert_eq!(
            card["actions"],
            json!([{ "type": "Action.OpenUrl", "title": "See the device's alerts", "url": "https://rmm.example.com/alerts?device=d1" }])
        );
    }

    #[test]
    fn ntfy_publishes_json_to_the_server_with_a_priority() {
        let destination = Destination {
            url: Some("https://ntfy.example.com/push/meshrmm-alerts"),
            secret: Some("tk_abc"),
            recipient: None,
        };
        let request = request(
            Kind::Ntfy,
            &destination,
            &notification(Tone::Critical),
            SENT_AT,
        )
        .unwrap();
        assert_eq!(request.url, "https://ntfy.example.com/push/");
        assert_eq!(
            request.headers,
            [("authorization", "Bearer tk_abc".to_owned())]
        );
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(
            body,
            json!({
                "topic": "meshrmm-alerts",
                "title": "Critical: Servers <offline> on FILE_SRV & co",
                "message": "Acme IT raised a critical alert on FILE_SRV.\n\nOffline for 16 minutes\nRule: Servers offline",
                "priority": 5,
                "tags": ["rotating_light"],
                "click": "https://rmm.example.com/alerts?device=d1",
            })
        );
        assert_eq!(ntfy("t", &notification(Tone::Resolved))["priority"], 2);
        let long = Notification {
            body: "é".repeat(3000),
            ..notification(Tone::Info)
        };
        assert!(ntfy("t", &long)["message"].as_str().unwrap().len() <= 3900);

        assert_eq!(
            ntfy_topic("https://ntfy.sh/alerts").unwrap(),
            ("https://ntfy.sh/".to_owned(), "alerts".to_owned())
        );
        assert!(ntfy_topic("https://ntfy.sh/").is_err());
        assert!(ntfy_topic("https://ntfy.sh/a/").is_err());
        assert!(ntfy_topic("https://ntfy.sh/al erts").is_err());
        assert!(ntfy_topic("https://ntfy.sh/alerts?auth=x").is_err());
    }

    #[test]
    fn pushover_posts_a_form_with_a_priority() {
        let request = request(
            Kind::Pushover,
            &Destination {
                url: None,
                secret: Some("azGDORePK8gMaC0QOYAMyEEuzJnyUi"),
                recipient: Some("uQiRzpo4DXghDmr9QzzfQu27cmVRsG"),
            },
            &notification(Tone::Resolved),
            SENT_AT,
        )
        .unwrap();
        assert_eq!(request.url, PUSHOVER_API);
        assert_eq!(request.content_type, "application/x-www-form-urlencoded");
        let form: Vec<(String, String)> = url::form_urlencoded::parse(&request.body)
            .into_owned()
            .collect();
        let field = |name: &str| {
            form.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(field("token"), Some("azGDORePK8gMaC0QOYAMyEEuzJnyUi"));
        assert_eq!(field("user"), Some("uQiRzpo4DXghDmr9QzzfQu27cmVRsG"));
        assert_eq!(
            field("title"),
            Some("Critical: Servers <offline> on FILE_SRV & co")
        );
        assert_eq!(field("priority"), Some("-1"));
        assert_eq!(field("timestamp"), Some("1766000000"));
        assert_eq!(
            field("url"),
            Some("https://rmm.example.com/alerts?device=d1")
        );
        assert_eq!(field("url_title"), Some("See the device's alerts"));
        let long = Notification {
            body: "b".repeat(2000),
            ..notification(Tone::Critical)
        };
        let form = pushover("t", "u", &long, SENT_AT);
        let message = url::form_urlencoded::parse(form.as_bytes())
            .find(|(key, _)| key == "message")
            .unwrap()
            .1;
        assert_eq!(message.chars().count(), 1024);
        assert!(form.contains("priority=1"));
    }

    #[test]
    fn telegram_sends_html_to_the_chat() {
        let request = request(
            Kind::Telegram,
            &Destination {
                url: None,
                secret: Some("123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw"),
                recipient: Some("-1001234567890"),
            },
            &notification(Tone::Critical),
            SENT_AT,
        )
        .unwrap();
        assert_eq!(
            request.url,
            "https://api.telegram.org/bot123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw/sendMessage"
        );
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(
            body,
            json!({
                "chat_id": "-1001234567890",
                "text": "🚨 <b>Critical: Servers &lt;offline&gt; on FILE_SRV &amp; co</b>\n\nAcme IT raised a critical alert on FILE_SRV.\n\nOffline for 16 minutes\nRule: Servers offline\n\n<a href=\"https://rmm.example.com/alerts?device=d1\">See the device's alerts</a>",
                "parse_mode": "HTML",
                "link_preview_options": { "is_disabled": true },
            })
        );
    }

    #[test]
    fn settings_are_checked_for_each_service() {
        let check = |kind, url, secret, recipient| validate(kind, url, secret, recipient);
        assert_eq!(
            check(
                Kind::Discord,
                Some(" https://discord.com/api/webhooks/1/x "),
                None,
                None
            ),
            Ok((Some("https://discord.com/api/webhooks/1/x".into()), None))
        );
        assert!(check(Kind::Slack, None, None, None).is_err());
        assert!(check(Kind::Teams, Some("ftp://x"), None, None).is_err());
        assert!(
            check(
                Kind::Ntfy,
                Some("https://ntfy.sh/alerts"),
                Some("tk_x"),
                None
            )
            .is_ok()
        );
        assert!(check(Kind::Ntfy, Some("https://ntfy.sh/"), None, None).is_err());
        assert!(check(Kind::Ntfy, Some("https://ntfy.sh/a"), Some("tk x"), None).is_err());
        let key = "uQiRzpo4DXghDmr9QzzfQu27cmVRsG";
        assert_eq!(
            check(Kind::Pushover, None, Some(key), Some(key)),
            Ok((None, Some(key.into())))
        );
        assert!(check(Kind::Pushover, None, Some("short"), Some(key)).is_err());
        assert!(check(Kind::Pushover, None, None, None).is_err());
        let token = "123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw";
        for chat in ["-1001234567890", "42", "@acme_alerts"] {
            assert!(
                check(Kind::Telegram, None, Some(token), Some(chat)).is_ok(),
                "{chat}"
            );
        }
        for chat in ["acme", "@ab", "-", "12a"] {
            assert!(
                check(Kind::Telegram, None, Some(token), Some(chat)).is_err(),
                "{chat}"
            );
        }
        assert!(check(Kind::Telegram, None, Some("123:short"), Some("42")).is_err());
        assert!(
            check(
                Kind::Telegram,
                None,
                Some("bot:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw"),
                Some("42")
            )
            .is_err()
        );
    }
}
