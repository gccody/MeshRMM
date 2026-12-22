use anyhow::Context;
use meshrmm_protocol::SessionBootstrap;
use meshrmm_signaling_client::{endpoint_url, local_network};
use url::Url;

use crate::config::Config;

/// Redeems the handoff for a session. On a Mac that hasn't yet answered the
/// Local Network prompt, waits for the answer rather than failing.
pub async fn create_session(config: &Config) -> anyhow::Result<SessionBootstrap> {
    let started = std::time::Instant::now();
    loop {
        match request_session(config).await {
            Err(error) if local_network::refused(&error) => {
                if started.elapsed() >= local_network::WAIT {
                    tracing::warn!(error = ?error, "macOS refused the viewer the local network");
                    return Err(crate::errors::UserFacing(
                        crate::errors::LOCAL_NETWORK_REFUSED.to_owned(),
                    )
                    .into());
                }
                crate::launch_status::report(
                    crate::launch_status::LaunchStatus::WaitingForLocalNetwork,
                );
                tokio::time::sleep(local_network::RETRY).await;
            }
            result => return result,
        }
    }
}

async fn request_session(config: &Config) -> anyhow::Result<SessionBootstrap> {
    let url = endpoint_url(
        config.server.as_str(),
        &["v1", "remote", "handoffs", "redeem"],
        &[],
        false,
    )?;
    let response = crate::http::client_builder()
        .https_only(true)
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(20))
        .build()?
        .post(url)
        .bearer_auth(&config.handoff_token)
        .send()
        .await
        .context("session API request failed")?;
    if !response.status().is_success() {
        return Err(crate::errors::ApiError::from_response(response)
            .await
            .into());
    }
    response
        .json()
        .await
        .context("session API returned an invalid bootstrap response")
}

pub async fn resume_session(
    config: &Config,
    bootstrap: &SessionBootstrap,
) -> anyhow::Result<SessionBootstrap> {
    let url = endpoint_url(
        config.server.as_str(),
        &[
            "v1",
            "remote",
            "sessions",
            bootstrap.session_id.as_str(),
            "resume",
        ],
        &[],
        false,
    )?;
    let response = crate::http::client_builder()
        .https_only(true)
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .context("failed to build the session resume client")?
        .post(url)
        .bearer_auth(&bootstrap.signaling_token)
        .send()
        .await
        .context("session resume API request failed")?;
    accepted_resume(response)
        .await
        .context("session resume API rejected the session")?
        .json()
        .await
        .context("session resume API returned an invalid bootstrap response")
}

/// `response` unless it refuses to resume the session. For a session that has
/// ended the server says why, as it does when it closes signaling.
async fn accepted_resume(response: reqwest::Response) -> anyhow::Result<reqwest::Response> {
    if response.status().is_success() {
        return Ok(response);
    }
    let refused = crate::errors::ApiError::from_response(response).await;
    if refused.status == 410 {
        return Err(meshrmm_signaling_client::TerminalClose(refused.message).into());
    }
    Err(refused.into())
}

/// `error`, or why the session ended when `error` is a signaling handshake the
/// server refused because it had: that refusal doesn't say why, and a refused
/// `resume` does.
pub async fn with_ended_reason(
    error: anyhow::Error,
    resume: impl Future<Output = anyhow::Result<SessionBootstrap>>,
) -> anyhow::Error {
    if meshrmm_signaling_client::handshake_status(&error) != Some(410) {
        return error;
    }
    match resume.await {
        Err(refused) if is_terminal_session_error(&refused) => refused,
        _ => error,
    }
}

pub fn is_terminal_session_error(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<meshrmm_session_transport::identity::IdentityError>()
        .is_some()
        || meshrmm_signaling_client::is_terminal_websocket_error(error)
        || error.chain().any(|cause| {
            cause
                .downcast_ref::<reqwest::Error>()
                .and_then(reqwest::Error::status)
                .is_some_and(|status| matches!(status.as_u16(), 400 | 401 | 403 | 404 | 410))
        })
        || error.chain().any(|cause| {
            cause
                .downcast_ref::<crate::errors::ApiError>()
                .is_some_and(|api| matches!(api.status, 400 | 401 | 403 | 404 | 410))
        })
}

pub fn session_signal_url(server: &str, session_id: &str) -> anyhow::Result<Url> {
    endpoint_url(
        server,
        &["v1", "remote", "sessions", session_id, "signal"],
        &[("role", "client")],
        true,
    )
}

/// The viewer's tunnel to the TURN relay, for networks that block UDP.
pub fn session_relay_url(server: &str, session_id: &str) -> anyhow::Result<Url> {
    endpoint_url(
        server,
        &["v1", "remote", "sessions", session_id, "relay"],
        &[("role", "client")],
        true,
    )
}

/// End via a separate authenticated request even if the signaling socket died.
/// The server acknowledges only after releasing the device lease.
pub async fn end_session(config: &Config, bootstrap: &SessionBootstrap) -> anyhow::Result<()> {
    let url = endpoint_url(
        config.server.as_str(),
        &[
            "v1",
            "remote",
            "sessions",
            bootstrap.session_id.as_str(),
            "end",
        ],
        &[],
        false,
    )?;
    let client = crate::http::client_builder()
        .https_only(true)
        .timeout(std::time::Duration::from_secs(5))
        .build()?;
    let mut last_error = None;
    for attempt in 0..3 {
        match client
            .post(url.clone())
            .bearer_auth(&bootstrap.signaling_token)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
        {
            Ok(_) => return Ok(()),
            Err(error) if error.status() == Some(reqwest::StatusCode::NOT_FOUND) => {
                // Rolling upgrades: older servers only understand the EndSession
                // WebSocket message already sent by the transport. Keep their
                // existing close behavior while making the missing guarantee visible.
                tracing::warn!(
                    "server lacks acknowledged close; used legacy WebSocket session end"
                );
                return Ok(());
            }
            Err(error) => {
                let terminal = error.status().is_some_and(|status| {
                    status.is_client_error() && status != reqwest::StatusCode::TOO_MANY_REQUESTS
                });
                last_error = Some(error);
                if terminal {
                    break;
                }
            }
        }
        if attempt < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    }
    Err(last_error.expect("at least one close attempt"))
        .context("server did not acknowledge session cleanup")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::{Closing, user_message};

    #[tokio::test]
    async fn a_refused_resume_says_why_the_session_ended() {
        let refused = async |status: u16, reason: &str| {
            let body = format!(r#"{{"error":"{reason}","code":"session_ended"}}"#);
            let response = tokio_tungstenite::tungstenite::http::Response::builder()
                .status(status)
                .body(body)
                .unwrap();
            accepted_resume(response.into())
                .await
                .unwrap_err()
                .context("session resume API rejected the session")
        };
        for (reason, expected) in [
            (
                "the technician may no longer connect",
                "This remote session was ended: the technician may no longer connect.",
            ),
            (
                "The person at the computer ended the support session.",
                "The person at the computer ended the support session.",
            ),
            (
                "the remote session has ended",
                "This remote session was ended.",
            ),
        ] {
            let error = refused(410, reason).await;
            assert!(is_terminal_session_error(&error));
            let closing = Closing::after(&error);
            assert!(closing.ended);
            assert_eq!(closing.message, expected);
        }
        // Other refusals are explained by their status.
        let error = refused(403, "raw server text").await;
        assert!(is_terminal_session_error(&error));
        assert!(user_message(&error).contains("permission"));
        assert!(!is_terminal_session_error(&refused(503, "busy").await));
    }

    #[tokio::test]
    async fn a_refused_handshake_takes_its_reason_from_the_resume() {
        use tokio_tungstenite::tungstenite::{Error, http::Response};

        let handshake = |status: u16| {
            let response = Response::builder().status(status).body(None).unwrap();
            anyhow::Error::new(Error::Http(Box::new(response)))
        };
        let reason = "The person at the computer ended the support session.";
        let ended = async || {
            Err(anyhow::Error::new(meshrmm_signaling_client::TerminalClose(
                reason.into(),
            )))
        };
        let error = with_ended_reason(handshake(410), ended()).await;
        assert_eq!(user_message(&error), reason);
        // Without an answer, the refusal itself says that the session ended.
        let error = with_ended_reason(handshake(410), async { anyhow::bail!("offline") }).await;
        assert_eq!(user_message(&error), "This remote session was ended.");
        // Any other failure isn't about an ended session.
        let error = with_ended_reason(handshake(503), ended()).await;
        assert_ne!(user_message(&error), reason);
    }
}
