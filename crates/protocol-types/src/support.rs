//! What a managed computer's user gets from the tray: asking for help,
//! running what an administrator approved for them, and the links and
//! device details to give a technician. See docs/request-help.md.
//!
//! The server sends an Agent its whole [`Tray`] whenever it changes. The
//! Agent posts help requests over HTTPS ([`HelpRequestReport`]), keeping
//! each on disk until the server takes it, and asks for a self-service item
//! on its control connection ([`SelfServiceRequest`]) by the item's ID
//! alone: what it runs, as whom and with which values stays on the server.
use serde::{Deserialize, Serialize};

/// The longest message a help request carries.
pub const MAX_HELP_MESSAGE_CHARS: usize = 2_000;
/// The largest screenshot, a JPEG.
pub const MAX_HELP_SCREENSHOT_BYTES: usize = 1024 * 1024;
/// How long after a user asks for help a technician who claimed the request
/// may connect without asking them again.
pub const HELP_APPROVAL_SECONDS: u64 = 8 * 60 * 60;
/// The most links a tray shows.
pub const MAX_TRAY_LINKS: usize = 10;
pub const MAX_TRAY_LINK_LABEL_CHARS: usize = 60;
pub const MAX_TRAY_LINK_URL_BYTES: usize = 2_000;
/// The most self-service items one device is offered.
pub const MAX_SELF_SERVICE_ITEMS: usize = 50;
pub const MAX_SELF_SERVICE_NAME_CHARS: usize = 60;
pub const MAX_SELF_SERVICE_DESCRIPTION_CHARS: usize = 300;
/// The longest account name kept.
pub const MAX_DEVICE_USER_CHARS: usize = 256;

/// An account on the device, as its Agent identified it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeviceUser {
    /// The account's SID on Windows, its numeric user ID elsewhere.
    pub id: String,
    /// Its name, such as `PC-1\alice` or `alice`.
    pub name: String,
}

impl DeviceUser {
    /// Whether the ID is one an Agent sends: printable, short, no spaces.
    pub fn valid(&self) -> bool {
        !self.id.is_empty()
            && self.id.len() <= 200
            && self
                .id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            && !self.name.trim().is_empty()
            && self.name.chars().count() <= MAX_DEVICE_USER_CHARS
            && !self.name.chars().any(char::is_control)
    }
}

/// Everything an Agent's tray shows, for every user of the device. The
/// Agent shows each user only their own requests.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Tray {
    /// Whether users may ask for help, and add a screenshot.
    pub help_requests: bool,
    pub screenshots: bool,
    /// Whether the menu shows the device's name and address.
    pub show_device: bool,
    /// The device's name on the website.
    pub device_name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<TrayLink>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<SelfServiceItem>,
    /// The device's unfinished help requests, and those that ended lately.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requests: Vec<HelpRequestState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrayLink {
    pub label: String,
    pub url: String,
}

impl TrayLink {
    pub fn valid(&self) -> bool {
        valid_label(&self.label, MAX_TRAY_LINK_LABEL_CHARS) && valid_tray_url(&self.url)
    }
}

/// Whether `text` is one line of 1 to `longest` characters, not only spaces.
pub fn valid_label(text: &str, longest: usize) -> bool {
    !text.trim().is_empty()
        && text.chars().count() <= longest
        && !text.chars().any(char::is_control)
}

/// A link opens a web page, an email or a call, and nothing else: another
/// scheme could start any program that registered one, and a path or a UNC
/// share a program itself. Only the characters a URL may have, so nothing in
/// it means anything to a shell or an opener's command line.
pub fn valid_tray_url(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    let allowed =
        |byte: u8| byte.is_ascii_alphanumeric() || b"-._~:/?#[]@!$&'()*+,;=%".contains(&byte);
    if url.len() > MAX_TRAY_LINK_URL_BYTES || !rest.bytes().all(allowed) {
        return false;
    }
    match scheme.to_ascii_lowercase().as_str() {
        "https" | "http" => rest
            .strip_prefix("//")
            .is_some_and(|rest| !rest.is_empty() && !rest.starts_with(['/', '?', '#'])),
        "mailto" | "tel" => !rest.is_empty() && !rest.starts_with('/'),
        _ => false,
    }
}

/// A script or application a user may run, as the menu shows it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SelfServiceItem {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HelpRequestStatus {
    /// Waiting for a technician.
    Open,
    /// A technician took it.
    Claimed,
    /// A technician finished it.
    Closed,
    /// The user took it back.
    Cancelled,
}

impl HelpRequestStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Claimed => "claimed",
            Self::Closed => "closed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        [Self::Open, Self::Claimed, Self::Closed, Self::Cancelled]
            .into_iter()
            .find(|status| status.as_str() == text)
    }

    /// Whether it is over.
    pub fn ended(self) -> bool {
        matches!(self, Self::Closed | Self::Cancelled)
    }
}

/// Where a help request stands. It names no user: the Agent knows whose it
/// is, and tells only them.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HelpRequestState {
    pub id: String,
    pub status: HelpRequestStatus,
    /// Who took it, by display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_by: Option<String>,
}

/// A help request, posted by the Agent to
/// `/v1/agents/{device}/help-requests/{id}`. Posting it again changes
/// nothing, unless the user cancelled it meanwhile.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelpRequestReport {
    pub user: DeviceUser,
    pub message: String,
    /// When the user asked, by the device's clock.
    pub asked_at_unix_ms: u64,
    /// A JPEG of the user's screen, in base64, which they saw and chose to
    /// send.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot: Option<String>,
    #[serde(default)]
    pub cancelled: bool,
}

/// What the user wrote and showed stays out of logs.
impl std::fmt::Debug for HelpRequestReport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HelpRequestReport")
            .field("user", &self.user)
            .field("asked_at_unix_ms", &self.asked_at_unix_ms)
            .field("screenshot", &self.screenshot.is_some())
            .field("cancelled", &self.cancelled)
            .finish_non_exhaustive()
    }
}

/// A help request's message as it is kept: without control characters but
/// line breaks, trimmed. `None` when nothing is left or it is too long.
pub fn help_message(text: &str) -> Option<String> {
    let text: String = text
        .replace("\r\n", "\n")
        .chars()
        .filter(|&character| character == '\n' || !character.is_control())
        .collect();
    let text = text.trim();
    (!text.is_empty() && text.chars().count() <= MAX_HELP_MESSAGE_CHARS).then(|| text.to_owned())
}

/// A user asking to run a self-service item, by its ID and nothing else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfServiceRequest {
    /// Made by the Agent, which the run or the refusal names.
    pub request_id: String,
    pub item_id: String,
    pub user: DeviceUser,
}

/// On a run a user asked for: whose it is, so that a script that runs as
/// the user runs as them, and they hear how it went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfServiceRun {
    pub request_id: String,
    pub user: DeviceUser,
    /// The item's name.
    pub name: String,
}

/// An account name as it is kept: one line, no longer than
/// [`MAX_DEVICE_USER_CHARS`].
pub fn device_user_name(name: &str) -> String {
    name.chars()
        .filter(|character| !character.is_control())
        .take(MAX_DEVICE_USER_CHARS)
        .collect::<String>()
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_open_pages_mail_and_calls_only() {
        for url in [
            "https://help.example.com/start?a=1&b=2#top",
            "HTTP://intranet/",
            "mailto:help@example.com?subject=Help",
            "tel:+15551234",
        ] {
            assert!(valid_tray_url(url), "{url}");
        }
        for url in [
            "",
            "help.example.com",
            "https:",
            "https://",
            "https:///etc/passwd",
            "https:help.example.com",
            "file:///C:/Windows/System32/cmd.exe",
            "C:\\Windows\\System32\\cmd.exe",
            "\\\\server\\share\\run.exe",
            "ms-settings:display",
            "javascript:alert(1)",
            "https://example.com/a b",
            "https://example.com/\"&calc",
            "https://example.com/\n",
            "mailto://x",
            "mailto:",
        ] {
            assert!(!valid_tray_url(url), "{url}");
        }
        assert!(!valid_tray_url(&format!(
            "https://example.com/{}",
            "a".repeat(2_000)
        )));
        let link = |label: &str| TrayLink {
            label: label.to_owned(),
            url: "https://example.com".to_owned(),
        };
        assert!(link("Help desk").valid());
        assert!(!link("  ").valid());
        assert!(!link("two\nlines").valid());
        assert!(!link(&"a".repeat(MAX_TRAY_LINK_LABEL_CHARS + 1)).valid());
    }

    #[test]
    fn a_message_keeps_its_lines_and_nothing_hidden() {
        assert_eq!(
            help_message(" My printer\r\nis on fire\u{7}\0 ").as_deref(),
            Some("My printer\nis on fire")
        );
        assert_eq!(help_message(" \n\t "), None);
        assert!(help_message(&"é".repeat(MAX_HELP_MESSAGE_CHARS)).is_some());
        assert_eq!(help_message(&"é".repeat(MAX_HELP_MESSAGE_CHARS + 1)), None);
    }

    #[test]
    fn a_device_user_is_an_id_and_a_name() {
        let user = |id: &str, name: &str| DeviceUser {
            id: id.to_owned(),
            name: name.to_owned(),
        };
        assert!(user("S-1-5-21-1-2-3-1001", r"PC\Zoë").valid());
        assert!(user("1000", "alice").valid());
        for (id, name) in [
            ("", "a"),
            ("1 0", "a"),
            ("10/..", "a"),
            ("1", " "),
            ("1", "a\nb"),
        ] {
            assert!(!user(id, name).valid(), "{id:?} {name:?}");
        }
    }

    #[test]
    fn a_report_keeps_its_contents_out_of_logs() {
        let report = HelpRequestReport {
            user: DeviceUser {
                id: "1000".into(),
                name: "alice".into(),
            },
            message: "my password is hunter2".into(),
            asked_at_unix_ms: 1,
            screenshot: Some("aGVsbG8=".into()),
            cancelled: false,
        };
        let text = format!("{report:?}");
        assert!(
            !text.contains("hunter2") && !text.contains("aGVsbG8"),
            "{text}"
        );
    }
}
