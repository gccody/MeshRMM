//! Plain-language explanations for the errors that end the viewer. The full
//! error chain still goes to the viewer log.
use std::fmt;

use meshrmm_protocol::SignalErrorCode;

use crate::transport::{FailureKind, SessionFailure};

/// What to tell a user whose Mac refuses the viewer the local network.
pub const LOCAL_NETWORK_REFUSED: &str = "macOS isn't letting MeshRMM Remote reach your local network. Turn on MeshRMM Remote in System Settings → Privacy & Security → Local Network, then connect again.";

/// An error response from the MeshRMM API.
#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
}

impl fmt::Display for ApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "MeshRMM API returned HTTP {}: {}",
            self.status, self.message
        )
    }
}

impl std::error::Error for ApiError {}

impl ApiError {
    /// Reads the API's `{"error": "..."}` body, or a short piece of any other body.
    pub async fn from_response(response: reqwest::Response) -> Self {
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        Self {
            status,
            message: api_message(&body),
        }
    }
}

fn api_message(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| value.get("error")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| body.trim().chars().take(200).collect())
}

/// An error whose text is already written for the user.
#[derive(Debug)]
pub struct UserFacing(pub String);

impl fmt::Display for UserFacing {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for UserFacing {}

/// The session was ended on purpose, as this text for the user says.
#[derive(Debug)]
pub struct SessionEnded(pub String);

impl fmt::Display for SessionEnded {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for SessionEnded {}

enum Cause<'a> {
    Status(u16),
    Unreachable,
    LocalNetworkRefused,
    Identity,
    /// The server ended the session, for this reason.
    Ended(&'a str),
    Explained(&'a str),
    Session(&'a FailureKind),
    Other,
}

fn cause(error: &anyhow::Error) -> Cause<'_> {
    use tokio_tungstenite::tungstenite::Error as WebSocketError;
    if meshrmm_signaling_client::local_network::refused(error) {
        return Cause::LocalNetworkRefused;
    }
    for cause in error.chain() {
        if let Some(explained) = cause.downcast_ref::<UserFacing>() {
            return Cause::Explained(&explained.0);
        }
        if let Some(ended) = cause.downcast_ref::<SessionEnded>() {
            return Cause::Explained(&ended.0);
        }
        if let Some(failure) = cause.downcast_ref::<SessionFailure>() {
            return Cause::Session(&failure.kind);
        }
        if let Some(api) = cause.downcast_ref::<ApiError>() {
            return Cause::Status(api.status);
        }
        if let Some(http) = cause.downcast_ref::<reqwest::Error>() {
            if let Some(status) = http.status() {
                return Cause::Status(status.as_u16());
            }
            if http.is_timeout() || http.is_connect() {
                return Cause::Unreachable;
            }
        }
        match cause.downcast_ref::<WebSocketError>() {
            Some(WebSocketError::Http(response)) => {
                return Cause::Status(response.status().as_u16());
            }
            Some(WebSocketError::Io(_) | WebSocketError::Tls(_)) => return Cause::Unreachable,
            _ => {}
        }
        if cause
            .downcast_ref::<meshrmm_session_transport::identity::IdentityError>()
            .is_some()
        {
            return Cause::Identity;
        }
        if let Some(ended) = cause.downcast_ref::<meshrmm_signaling_client::TerminalClose>() {
            return Cause::Ended(ended.0.trim());
        }
    }
    Cause::Other
}

/// Whether `error` says that the session was ended, such as by a technician or
/// the server, rather than that something failed.
pub fn session_ended(error: &anyhow::Error) -> bool {
    matches!(cause(error), Cause::Ended(_) | Cause::Status(410))
        || error.chain().any(|cause| cause.is::<SessionEnded>())
}

/// What the server says of a session that ended when it no longer knows why.
const ENDED_WITHOUT_REASON: &str = "the remote session has ended";

/// The title of what the technician is told when a session ended on purpose.
pub const ENDED_TITLE: &str = "Remote session ended";

/// What the viewer tells the user as it closes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Closing {
    /// The session was ended on purpose; nothing failed.
    pub ended: bool,
    pub message: String,
}

impl Closing {
    /// Logs `error`, which ended the viewer, and says what to tell the user.
    pub fn after(error: &anyhow::Error) -> Self {
        let ended = session_ended(error);
        if ended {
            tracing::info!(reason = %format!("{error:#}"), "the remote session was ended");
        } else {
            tracing::error!(error = ?error, "remote viewer stopped with an error");
        }
        Self {
            ended,
            message: user_message(error),
        }
    }

    pub fn title(&self) -> &'static str {
        if self.ended {
            ENDED_TITLE
        } else {
            "Remote connection failed"
        }
    }
}

/// Explains why the viewer stopped, in terms a technician can act on.
pub fn user_message(error: &anyhow::Error) -> String {
    let message = match cause(error) {
        Cause::Explained(message) => return message.to_owned(),
        Cause::Status(400 | 401) => {
            "This connection link has expired or was already used. Start the connection again from the dashboard."
        }
        Cause::Status(403) => "You do not have permission to connect to this device.",
        Cause::Status(404) => {
            "The device or remote session was not found. The device may have been removed, or the session already ended."
        }
        Cause::Status(409) => {
            "The device is offline or already has an active remote session. If you just closed a session to it, wait a moment and try again."
        }
        Cause::Status(410) | Cause::Ended("" | ENDED_WITHOUT_REASON) => {
            "This remote session was ended."
        }
        // Quick Support's reasons are whole sentences.
        Cause::Ended(reason) if reason.ends_with('.') => return reason.to_owned(),
        Cause::Ended(reason) => return format!("This remote session was ended: {reason}."),
        Cause::Status(429) => "Too many connection attempts. Wait a minute and try again.",
        Cause::Status(status) if status >= 500 => {
            "The MeshRMM service is temporarily unavailable. Try again in a moment."
        }
        Cause::Unreachable => {
            "Could not reach the MeshRMM service. Check your internet connection and try again."
        }
        Cause::LocalNetworkRefused => LOCAL_NETWORK_REFUSED,
        Cause::Identity => {
            "The device's identity did not match the identity this viewer trusts, so the connection was stopped. If the device was reinstalled, trust its new identity first."
        }
        Cause::Session(FailureKind::VideoTimeout) => {
            "The remote computer accepted the connection but did not send its screen within 30 seconds. The MeshRMM Agent may be unable to capture the display. Try again, or restart the remote computer if this keeps happening."
        }
        Cause::Session(FailureKind::PeerNeverConnected) => {
            "Could not open a network path to the remote computer. A firewall on either network may block the UDP traffic MeshRMM uses. Try another network or ask your administrator to allow UDP."
        }
        Cause::Session(FailureKind::PeerConnectionLost) => {
            "The connection to the remote computer was lost and could not be restored."
        }
        Cause::Session(FailureKind::AgentReported(Some(
            SignalErrorCode::VideoEncoderUnavailable,
        ))) => {
            "The remote computer has no video encoder MeshRMM can use, so its screen cannot be streamed. On a Windows N edition, installing the Media Feature Pack adds one."
        }
        Cause::Session(FailureKind::AgentReported(Some(SignalErrorCode::NoMutualProfile))) => {
            "The remote computer and this viewer have no video format in common. Update the MeshRMM Agent and viewer."
        }
        Cause::Session(FailureKind::AgentReported(Some(SignalErrorCode::CaptureUnavailable))) => {
            "The remote computer could not capture its screen. It may be at a secure or locked screen, or have no active display."
        }
        Cause::Session(FailureKind::AgentReported(Some(SignalErrorCode::ConnectionDeclined))) => {
            "The person at the remote computer declined the connection."
        }
        Cause::Session(FailureKind::AgentReported(Some(SignalErrorCode::ConnectionUnanswered))) => {
            "Nobody at the remote computer answered the request to connect, so it was refused."
        }
        Cause::Session(FailureKind::AgentReported(Some(SignalErrorCode::SignInRequired))) => {
            "The remote computer is at its sign-in screen, which its desktop doesn't let MeshRMM show. Someone has to sign in at the computer before you connect."
        }
        Cause::Session(FailureKind::AgentReported(Some(
            SignalErrorCode::ScreenRecordingDenied,
        ))) => {
            "The remote Mac doesn't let MeshRMM Agent record its screen. Someone at the Mac has to allow it in System Settings, under Privacy & Security > Screen & System Audio Recording, and choose Quit & Reopen."
        }
        Cause::Session(FailureKind::AgentReported(Some(SignalErrorCode::IdentityMismatch))) => {
            // The receiver turns this code into an identity error; kept for completeness.
            "The device's identity did not match the identity this viewer trusts, so the connection was stopped. If the device was reinstalled, trust its new identity first."
        }
        Cause::Status(_)
        | Cause::Session(
            FailureKind::AgentReported(None | Some(SignalErrorCode::Unknown))
            | FailureKind::SignalingLost
            | FailureKind::PresentationFailed
            | FailureKind::AgentLeft,
        )
        | Cause::Other => {
            let detail: String = format!("{error:#}").chars().take(400).collect();
            return format!("The remote session could not continue.\n\nDetails: {detail}");
        }
    };
    message.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    fn api(status: u16) -> anyhow::Error {
        anyhow::Error::new(ApiError {
            status,
            message: "raw server text".into(),
        })
        .context("remote session request failed")
    }

    #[test]
    fn api_statuses_become_plain_messages_without_server_text() {
        for (status, expected) in [
            (401, "expired or was already used"),
            (403, "permission"),
            (404, "not found"),
            (409, "offline or already has an active remote session"),
            (410, "was ended"),
            (429, "Too many"),
            (503, "temporarily unavailable"),
        ] {
            let message = user_message(&api(status));
            assert!(message.contains(expected), "{status}: {message}");
            assert!(!message.contains("raw server text"), "{status}: {message}");
        }
    }

    #[test]
    fn websocket_upgrade_statuses_are_explained() {
        let response = tokio_tungstenite::tungstenite::http::Response::builder()
            .status(410)
            .body(None)
            .unwrap();
        let error =
            anyhow::Error::new(tokio_tungstenite::tungstenite::Error::Http(response.into()));
        assert!(user_message(&error).contains("was ended"));
    }

    #[test]
    fn a_session_the_server_ended_says_why() {
        for (reason, expected) in [
            (
                "the help request was closed",
                "This remote session was ended: the help request was closed.",
            ),
            (
                "The technician ended the support session.",
                "The technician ended the support session.",
            ),
            ("", "This remote session was ended."),
            (
                "the remote session has ended",
                "This remote session was ended.",
            ),
        ] {
            let error = anyhow::Error::new(meshrmm_signaling_client::TerminalClose(reason.into()))
                .context("remote viewer session can no longer be resumed");
            assert_eq!(user_message(&error), expected);
            // Also once the viewer gave up on the session because of it.
            let stopped = crate::reconnect::stopped_error(&error);
            for error in [error, stopped] {
                let closing = Closing::after(&error);
                assert_eq!(closing.message, expected);
                assert_eq!(closing.title(), "Remote session ended");
            }
        }
        for failed in [
            api(403),
            SessionFailure::new(FailureKind::PeerConnectionLost, "lost").into(),
        ] {
            let stopped = crate::reconnect::stopped_error(&failed);
            assert_eq!(Closing::after(&failed).title(), "Remote connection failed");
            assert_eq!(Closing::after(&stopped).title(), "Remote connection failed");
        }
    }

    #[test]
    fn identity_and_explained_errors() {
        let identity = anyhow::Error::new(meshrmm_session_transport::identity::IdentityError(
            "Peer identity verification failed: mismatch".into(),
        ))
        .context("remote viewer session can no longer be resumed");
        assert!(user_message(&identity).contains("identity did not match"));
        let explained: anyhow::Error = UserFacing("Close it and try again.".into()).into();
        assert_eq!(
            user_message(&explained.context("startup failed")),
            "Close it and try again."
        );
    }

    #[test]
    fn other_errors_keep_their_detail() {
        let error = Err::<(), _>(anyhow::anyhow!(
            "Agent disconnected from the remote session"
        ))
        .context("remote viewer session can no longer be resumed")
        .unwrap_err();
        let message = user_message(&error);
        assert!(message.starts_with("The remote session could not continue."));
        assert!(message.contains("Agent disconnected"));
    }

    #[test]
    fn every_session_failure_renders_plain_text() {
        let kinds = [
            FailureKind::SignalingLost,
            FailureKind::PeerNeverConnected,
            FailureKind::PeerConnectionLost,
            FailureKind::VideoTimeout,
            FailureKind::PresentationFailed,
            FailureKind::AgentLeft,
            FailureKind::AgentReported(None),
            FailureKind::AgentReported(Some(SignalErrorCode::VideoEncoderUnavailable)),
            FailureKind::AgentReported(Some(SignalErrorCode::NoMutualProfile)),
            FailureKind::AgentReported(Some(SignalErrorCode::IdentityMismatch)),
            FailureKind::AgentReported(Some(SignalErrorCode::CaptureUnavailable)),
            FailureKind::AgentReported(Some(SignalErrorCode::ConnectionDeclined)),
            FailureKind::AgentReported(Some(SignalErrorCode::ConnectionUnanswered)),
            FailureKind::AgentReported(Some(SignalErrorCode::SignInRequired)),
            FailureKind::AgentReported(Some(SignalErrorCode::ScreenRecordingDenied)),
            FailureKind::AgentReported(Some(SignalErrorCode::Unknown)),
        ];
        for kind in kinds {
            let error = anyhow::Error::new(SessionFailure::new(kind, "technical detail"))
                .context("remote viewer attempt failed");
            let message = user_message(&error);
            assert!(!message.is_empty(), "{kind:?}");
            for debug_text in ["FailureKind", "AgentReported", "Some(", "None"] {
                assert!(!message.contains(debug_text), "{kind:?}: {message}");
            }
        }
        for (kind, expected) in [
            (FailureKind::VideoTimeout, "within 30 seconds"),
            (FailureKind::PeerNeverConnected, "allow UDP"),
            (FailureKind::PeerConnectionLost, "could not be restored"),
            (
                FailureKind::AgentReported(Some(SignalErrorCode::VideoEncoderUnavailable)),
                "no video encoder",
            ),
            (
                FailureKind::AgentReported(Some(SignalErrorCode::NoMutualProfile)),
                "no video format in common",
            ),
            (
                FailureKind::AgentReported(Some(SignalErrorCode::CaptureUnavailable)),
                "could not capture its screen",
            ),
            (
                FailureKind::AgentReported(Some(SignalErrorCode::ConnectionDeclined)),
                "declined the connection",
            ),
            (
                FailureKind::AgentReported(Some(SignalErrorCode::ConnectionUnanswered)),
                "Nobody at the remote computer answered",
            ),
            (
                FailureKind::AgentReported(Some(SignalErrorCode::ScreenRecordingDenied)),
                "Screen & System Audio Recording",
            ),
        ] {
            let message = user_message(&SessionFailure::new(kind, "technical detail").into());
            assert!(message.contains(expected), "{kind:?}: {message}");
            assert!(!message.contains("technical detail"), "{kind:?}: {message}");
        }
        // Old Agents send no code: the detail is kept, as before.
        let legacy = user_message(
            &SessionFailure::new(FailureKind::AgentReported(None), "capture failed").into(),
        );
        assert!(legacy.starts_with("The remote session could not continue."));
        assert!(legacy.contains("capture failed"));
    }

    #[test]
    fn api_message_prefers_the_json_error_field() {
        assert_eq!(
            api_message(r#"{"error":"Agent not found"}"#),
            "Agent not found"
        );
        assert_eq!(api_message("  plain text  "), "plain text");
        assert_eq!(api_message(&"x".repeat(500)).len(), 200);
    }
}
