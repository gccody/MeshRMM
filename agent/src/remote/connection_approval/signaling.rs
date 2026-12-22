//! Holds the session at the approval prompt before it starts: tells the
//! viewer it is waiting for the user, and tells it when the connection is
//! refused.
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use meshrmm_protocol::{SignalErrorCode, SignalMessage};
use meshrmm_signaling_client::{
    SignalingConnection, authenticated_websocket, is_terminal_websocket_error,
};
use tokio_tungstenite::tungstenite::Message;
use url::Url;

use super::desktops::{self, Before, Consent, Desktop};
use super::{Answer, Answered, Asking};

/// How often a lost signaling connection is tried again while waiting.
const RECONNECT_INTERVAL: Duration = Duration::from_secs(2);

/// Whether the connection may go ahead: asks the user of the desktop it
/// would show, unless it can show one whose user accepted it. `wanted` is the
/// desktop capture could not start on for want of that. A refusal is reported
/// to the viewer.
pub async fn obtain(
    consent: &Arc<Consent>,
    wanted: Option<Desktop>,
    signal_url: &Url,
    token: &str,
) -> anyhow::Result<bool> {
    let asked = Arc::clone(consent);
    let before = tokio::task::spawn_blocking(move || asked.before_start(wanted, desktops::all()))
        .await
        .context("could not tell whose desktops the computer has")?;
    let approval = consent.approval();
    let (answer, socket) = match before {
        Before::Start => return Ok(true),
        Before::Refuse(answer) => (answer, None),
        Before::Ask(session) => {
            let mut asking = consent.ask(session.clone());
            let (Answered { decision, owner }, socket) =
                ask_while_signaling(&mut asking, signal_url, token).await?;
            let answer = decision.answer(&approval.prompt().question);
            tracing::info!(session = %session.label(), ?decision, ?answer, "connection approval answered");
            if approval.previous_answer().is_none() {
                approval.record(answer);
            }
            consent.record(&session, owner, answer);
            (answer, socket)
        }
    };
    let (code, message) = match answer {
        Answer::Accepted => return Ok(true),
        Answer::Declined => (
            SignalErrorCode::ConnectionDeclined,
            "the remote user declined the connection",
        ),
        Answer::Unanswered => (
            SignalErrorCode::ConnectionUnanswered,
            "nobody answered the connection request",
        ),
    };
    let refused = SignalMessage::Error {
        message: message.into(),
        code: Some(code),
    };
    report_refused(socket, signal_url, token, &refused).await;
    Ok(false)
}

/// Waits for the answer, and meanwhile answers the viewer's requests to start
/// with how long it may wait. Returns the answer and the signaling
/// connection, if one is open.
async fn ask_while_signaling(
    asking: &mut Asking,
    signal_url: &Url,
    token: &str,
) -> anyhow::Result<(Answered, Option<SignalingConnection>)> {
    let mut socket = None;
    let mut reconnect = tokio::time::interval(RECONNECT_INTERVAL);
    reconnect.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let waiting = SignalMessage::AwaitingApproval {
            remaining_seconds: asking.remaining_seconds(),
            refuse_unanswered: asking.refuses_unanswered(),
        };
        tokio::select! {
            answered = asking.answer() => return Ok((answered, socket)),
            _ = reconnect.tick(), if socket.is_none() => {
                match authenticated_websocket(signal_url.clone(), token).await {
                    Ok((connected, _)) => {
                        let connected = SignalingConnection::new(connected);
                        // The viewer may be waiting already.
                        if send(&connected, &waiting).await.is_ok() {
                            socket = Some(connected);
                        }
                    }
                    Err(error) if is_terminal_websocket_error(&error) => return Err(error),
                    Err(error) => {
                        tracing::warn!(error = %error, "approval signaling connection failed; retrying");
                    }
                }
            }
            incoming = next(&mut socket) => match incoming {
                Some(Ok(Message::Text(text))) => {
                    if matches!(serde_json::from_str(text.as_str()), Ok(SignalMessage::Ready))
                        && let Some(connected) = socket.as_ref()
                        && send(connected, &waiting).await.is_err()
                    {
                        socket = None;
                    }
                }
                Some(Ok(_)) => {}
                Some(Err(error)) if is_terminal_websocket_error(&error) => return Err(error),
                Some(Err(_)) | None => socket = None,
            },
        }
    }
}

async fn next(socket: &mut Option<SignalingConnection>) -> Option<anyhow::Result<Message>> {
    match socket {
        Some(socket) => socket.next().await,
        None => std::future::pending().await,
    }
}

async fn send(socket: &SignalingConnection, message: &SignalMessage) -> anyhow::Result<()> {
    socket
        .send(Message::Text(serde_json::to_string(message)?.into()))
        .await
}

/// Tells the viewer the connection was refused. The server keeps the message
/// for a viewer that has not connected yet.
async fn report_refused(
    socket: Option<SignalingConnection>,
    signal_url: &Url,
    token: &str,
    refused: &SignalMessage,
) {
    let socket = match socket {
        Some(socket) => Ok(socket),
        None => authenticated_websocket(signal_url.clone(), token)
            .await
            .map(|(socket, _)| SignalingConnection::new(socket)),
    };
    if let Err(error) = match socket {
        Ok(socket) => send(&socket, refused).await,
        Err(error) => Err(error),
    } {
        tracing::warn!(error = %error, "could not tell the viewer the connection was refused");
    }
}
