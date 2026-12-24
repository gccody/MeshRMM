//! Webhook channels: a JSON POST to the channel's URL. Also [`post`], which
//! sends every webhook and service request.
//!
//! The body is the notification's data in an envelope:
//! `{"event", "delivery_id", "sent_at", "server", "summary", "text", "url", ...}`.
//! `text` repeats the summary for chat services that show that field. With a
//! signing secret, `X-MeshRMM-Signature` is `sha256=` and the hex
//! HMAC-SHA256 of `<X-MeshRMM-Timestamp>.<body>` keyed with the secret, so
//! the receiver can check the request came from this server and is recent.
use std::{sync::OnceLock, time::Duration};

use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::Sha256;

use super::{Failure, Notification};
use crate::{secrets::hex, time::now_ms};

pub const EVENT_HEADER: &str = "x-meshrmm-event";
pub const DELIVERY_HEADER: &str = "x-meshrmm-delivery";
pub const TIMESTAMP_HEADER: &str = "x-meshrmm-timestamp";
pub const SIGNATURE_HEADER: &str = "x-meshrmm-signature";
/// How long to wait before each retry of a failed delivery.
pub const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(10),
    Duration::from_secs(60),
    Duration::from_secs(5 * 60),
];
const TIMEOUT: Duration = Duration::from_secs(15);
/// The longest a receiver's `Retry-After` can make a retry wait.
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(5 * 60);
/// How much of a failed request's answer is read, to say why it failed.
const MAX_ANSWER_BYTES: usize = 8 * 1024;
/// How much of that answer an error message quotes.
const MAX_EXPLANATION_CHARS: usize = 200;
pub const MAX_URL_LENGTH: usize = 2048;
pub const MAX_SECRET_LENGTH: usize = 256;

/// The client for every webhook and service. It never follows redirects, so
/// a receiver can't send the request, and its signature or token, somewhere
/// else.
fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(TIMEOUT)
            .user_agent(concat!("MeshRMM/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("the HTTP client's settings are valid")
    })
}

/// Checks a webhook URL: absolute `http` or `https` with a host.
pub fn validate_url(raw: &str) -> Result<String, &'static str> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > MAX_URL_LENGTH {
        return Err("the webhook URL must be 1 to 2048 characters");
    }
    let url = url::Url::parse(raw).map_err(|_| "the webhook URL is not a valid URL")?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none_or(str::is_empty) {
        return Err("the webhook URL must start with https:// or http:// and name a host");
    }
    Ok(url.to_string())
}

/// The URL's host, which is all the audit log keeps: URLs such as chat
/// services' often carry a secret token.
pub fn url_host(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default()
}

/// The JSON body for `notification`.
pub fn body(notification: &Notification, delivery_id: &str, sent_at: i64, server: &str) -> Vec<u8> {
    let mut body = json!({
        "event": notification.event,
        "delivery_id": delivery_id,
        "sent_at": sent_at,
        "server": server,
        "summary": notification.summary,
        "text": notification.summary,
        "url": notification.link.as_ref().map(|link| link.url.as_str()),
    });
    if let Value::Object(fields) = &mut body {
        for (key, value) in &notification.data {
            fields.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    serde_json::to_vec(&body).expect("notifications serialize")
}

/// `sha256=<hex HMAC-SHA256 of "<timestamp>.<body>">`.
pub fn signature(secret: &[u8], timestamp: i64, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC accepts keys of any length");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    format!("sha256={}", hex(&mac.finalize().into_bytes()))
}

/// An HTTP POST, as [`post`] sends it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub url: String,
    pub content_type: &'static str,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn json(url: impl Into<String>, body: &Value) -> Self {
        Self {
            url: url.into(),
            content_type: "application/json",
            headers: Vec::new(),
            body: serde_json::to_vec(body).expect("JSON values serialize"),
        }
    }
}

/// The signed request for `notification` to a webhook.
pub fn request(
    url: &str,
    secret: Option<&[u8]>,
    notification: &Notification,
    server: &str,
) -> Request {
    let delivery_id = uuid::Uuid::new_v4().to_string();
    let sent_at = now_ms();
    let body = body(notification, &delivery_id, sent_at, server);
    let mut headers = vec![
        (EVENT_HEADER, notification.event.to_owned()),
        (DELIVERY_HEADER, delivery_id),
        (TIMESTAMP_HEADER, sent_at.to_string()),
    ];
    if let Some(secret) = secret {
        headers.push((SIGNATURE_HEADER, signature(secret, sent_at, &body)));
    }
    Request {
        url: url.to_owned(),
        content_type: "application/json",
        headers,
        body,
    }
}

/// The hosts of the services channels are for. They are public, whatever
/// path or token a URL on them has.
const SERVICE_HOSTS: [&str; 6] = [
    "hooks.slack.com",
    "discord.com",
    "discordapp.com",
    "ntfy.sh",
    "api.pushover.net",
    "api.telegram.org",
];
/// The domains whose hosts take Microsoft Teams webhook requests.
const SERVICE_DOMAINS: [&str; 3] = [
    ".logic.azure.com",
    ".powerplatform.com",
    ".webhook.office.com",
];

/// Whether a failed request to `url` may be explained to the people who
/// manage channels. A URL can name anything the server can reach, such as a
/// port on its own network, and saying whether it refused the connection,
/// timed out or answered, and what, would let them map that network. So only
/// the services' own addresses qualify; the server's log has the rest.
fn explains(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|url| {
        url.scheme() == "https"
            && url.port().is_none()
            && url.host_str().is_some_and(|host| {
                SERVICE_HOSTS.contains(&host)
                    || SERVICE_DOMAINS.iter().any(|domain| host.ends_with(domain))
            })
    })
}

/// Sends `request` once; `receiver` names who it goes to in errors, such as
/// "the webhook" or "Discord". A 2xx answer is success; a network error, a
/// 5xx, 408 or 429 may succeed later, after the receiver's `Retry-After` if
/// it gives one. An error quotes what one of the services said was wrong, if
/// it said; for any other address it is always the same, and the details go
/// to the server's log (see [`explains`]).
pub async fn post(receiver: &str, request: Request) -> Result<(), Failure> {
    let url = request.url.clone();
    send(receiver, request).await.map_err(|failure| {
        if explains(&url) {
            return failure;
        }
        tracing::warn!(
            host = url_host(&url),
            error = failure.message,
            "a notification wasn't delivered"
        );
        Failure {
            message: format!(
                "{receiver} couldn't be reached or didn't accept the notification; the server's log says why"
            ),
            ..failure
        }
    })
}

async fn send(receiver: &str, request: Request) -> Result<(), Failure> {
    let mut builder = client()
        .post(&request.url)
        .header(reqwest::header::CONTENT_TYPE, request.content_type);
    for (name, value) in &request.headers {
        builder = builder.header(*name, value);
    }
    let mut response = builder.body(request.body).send().await.map_err(|error| {
        Failure::transient(format!(
            "could not reach {receiver}: {}",
            without_url(&error)
        ))
    })?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    let header_retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<f64>().ok());
    let mut answer = Vec::new();
    while answer.len() < MAX_ANSWER_BYTES {
        match response.chunk().await {
            Ok(Some(chunk)) => answer.extend_from_slice(&chunk),
            _ => break,
        }
    }
    let json: Option<Value> = serde_json::from_slice(&answer).ok();
    let mut message = format!("{receiver} answered {status}");
    if let Some(explanation) = explanation(json.as_ref(), &answer) {
        message.push_str(": ");
        message.push_str(&explanation);
    }
    if status.is_server_error()
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        // Discord says how long in its JSON as `retry_after`, Telegram as
        // `parameters.retry_after`.
        let retry_after = header_retry_after.or_else(|| {
            json.as_ref().and_then(|json| {
                json.get("retry_after")
                    .or_else(|| json.pointer("/parameters/retry_after"))
                    .and_then(Value::as_f64)
            })
        });
        Err(Failure {
            retry_after: retry_after.and_then(wait_asked),
            ..Failure::transient(message)
        })
    } else {
        Err(Failure::permanent(message))
    }
}

/// How long to wait when a receiver asks for `seconds`, at most
/// [`MAX_RETRY_AFTER`]. The number is the receiver's, so it is bounded before
/// it becomes a [`Duration`], which can't hold every number.
fn wait_asked(seconds: f64) -> Option<Duration> {
    (seconds.is_finite() && seconds > 0.0)
        .then(|| Duration::from_secs_f64(seconds.min(MAX_RETRY_AFTER.as_secs_f64())))
}

/// What a failed request's answer says went wrong: the error field services
/// use (Telegram's `description`, Discord's `message`, ntfy's `error`,
/// Pushover's `errors`, Teams' `error.message`), or a short line of plain
/// text, such as Slack's `no_service`.
fn explanation(json: Option<&Value>, answer: &[u8]) -> Option<String> {
    let text = match json {
        Some(json) => {
            let field = |pointer: &str| json.pointer(pointer).and_then(Value::as_str);
            let errors = json.get("errors").and_then(Value::as_array).map(|errors| {
                errors
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("; ")
            });
            field("/description")
                .or_else(|| field("/message"))
                .or_else(|| field("/error"))
                .or_else(|| field("/error/message"))
                .map(str::to_owned)
                .or(errors)?
        }
        None => {
            let text = std::str::from_utf8(answer).ok()?.trim();
            if text.starts_with('<') || text.lines().count() != 1 {
                return None;
            }
            text.to_owned()
        }
    };
    let text: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let mut short: String = text.chars().take(MAX_EXPLANATION_CHARS).collect();
    if short.len() < text.len() {
        short.push('…');
    }
    Some(short)
}

/// Why the request failed, without its URL, which may carry a secret token
/// and is shown to users.
fn without_url(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        return "it took too long to answer".to_owned();
    }
    // The innermost cause says what actually went wrong.
    let mut cause: &dyn std::error::Error = error;
    while let Some(source) = cause.source() {
        cause = source;
    }
    let text = cause.to_string();
    match error.url() {
        Some(url) => text.replace(url.as_str(), "the URL"),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Map;

    use super::*;

    fn notification() -> Notification {
        let mut data = Map::new();
        data.insert("alert".into(), json!({ "id": "a1" }));
        // The envelope wins over data with the same name.
        data.insert("event".into(), json!("spoofed"));
        Notification {
            event: "alert.raised",
            summary: "CPU above 90% on DESK-1".into(),
            body: String::new(),
            tone: crate::notifications::Tone::Critical,
            link: Some(crate::notifications::Link {
                label: "See the device's alerts".into(),
                url: "https://rmm.example.com/alerts?device=d".into(),
            }),
            data,
        }
    }

    #[test]
    fn receivers_ask_for_a_bounded_wait() {
        assert_eq!(wait_asked(1.5), Some(Duration::from_millis(1500)));
        for more in [301.0, 1e30, f64::MAX] {
            assert_eq!(wait_asked(more), Some(MAX_RETRY_AFTER), "{more}");
        }
        for none in [0.0, -5.0, f64::NAN, f64::INFINITY] {
            assert_eq!(wait_asked(none), None, "{none}");
        }
    }

    #[test]
    fn the_body_wraps_the_data_in_an_envelope() {
        let body: Value = serde_json::from_slice(&body(
            &notification(),
            "d1",
            1234,
            "https://rmm.example.com",
        ))
        .unwrap();
        assert_eq!(
            body,
            json!({
                "event": "alert.raised",
                "delivery_id": "d1",
                "sent_at": 1234,
                "server": "https://rmm.example.com",
                "summary": "CPU above 90% on DESK-1",
                "text": "CPU above 90% on DESK-1",
                "url": "https://rmm.example.com/alerts?device=d",
                "alert": { "id": "a1" },
            })
        );
    }

    #[test]
    fn signatures_are_hmac_sha256_of_the_timestamp_and_body() {
        // echo -n '1700000000000.{"a":1}' | openssl dgst -sha256 -hmac secret
        // printf '%s' '1700000000000.{"a":1}' | openssl dgst -sha256 -hmac secret
        assert_eq!(
            signature(b"secret", 1_700_000_000_000, br#"{"a":1}"#),
            "sha256=4ef2732b0d632a6897af3a6d02a6de287f60d6c5f15dabdb0ceb045a34e3c5a7"
        );
        assert_ne!(
            signature(b"secret", 1, b"body"),
            signature(b"other", 1, b"body")
        );
        assert_ne!(
            signature(b"secret", 1, b"body"),
            signature(b"secret", 2, b"body")
        );
    }

    #[test]
    fn errors_quote_what_the_receiver_said() {
        let quote = |answer: &str| {
            explanation(
                serde_json::from_str(answer).ok().as_ref(),
                answer.as_bytes(),
            )
        };
        assert_eq!(
            quote(r#"{"ok":false,"error_code":400,"description":"Bad Request: chat not found"}"#),
            Some("Bad Request: chat not found".into())
        );
        assert_eq!(
            quote(r#"{"message": "Unknown Webhook", "code": 10015}"#),
            Some("Unknown Webhook".into())
        );
        assert_eq!(
            quote(
                r#"{"user":"invalid","errors":["user key is invalid","token is invalid"],"status":0}"#
            ),
            Some("user key is invalid; token is invalid".into())
        );
        assert_eq!(
            quote(
                r#"{"error":{"code":"DirectApiAuthorizationRequired","message":"Unauthorized."}}"#
            ),
            Some("Unauthorized.".into())
        );
        assert_eq!(quote("no_service"), Some("no_service".into()));
        assert_eq!(quote("<html><body>Bad gateway</body></html>"), None);
        assert_eq!(quote("two\nlines"), None);
        assert_eq!(quote(""), None);
        assert_eq!(quote(r#"{"status": 0}"#), None);
        let long = quote(&"x".repeat(500)).unwrap();
        assert_eq!(long.chars().count(), MAX_EXPLANATION_CHARS + 1);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn only_the_services_own_addresses_explain_failures() {
        for url in [
            "https://hooks.slack.com/services/T/B/x",
            "https://discord.com/api/webhooks/1/x",
            "https://ntfy.sh/",
            "https://prod-1.westeurope.logic.azure.com:443/workflows/x",
            super::super::services::PUSHOVER_API,
            super::super::services::TELEGRAM_API,
        ] {
            assert!(explains(url), "{url}");
        }
        for url in [
            "http://127.0.0.1:5432/",
            "https://10.0.0.5/hook",
            "http://hooks.slack.com/services/T/B/x",
            "https://hooks.slack.com:8443/",
            "https://hooks.slack.com.example.com/",
            "https://logic.azure.com.internal/",
            "https://ntfy.example.com/",
            "https://user@internal/hooks.slack.com",
        ] {
            assert!(!explains(url), "{url}");
        }
    }

    #[test]
    fn urls_must_be_http_with_a_host() {
        assert_eq!(
            validate_url(" https://hooks.example.com/x?token=1 ").unwrap(),
            "https://hooks.example.com/x?token=1"
        );
        assert!(validate_url("http://10.0.0.5:8080/hook").is_ok());
        assert!(validate_url("ftp://example.com").is_err());
        assert!(validate_url("https://").is_err());
        assert!(validate_url("not a url").is_err());
        assert!(validate_url("").is_err());
        assert_eq!(
            url_host("https://hooks.slack.com/services/T/B/secret"),
            "hooks.slack.com"
        );
    }
}
