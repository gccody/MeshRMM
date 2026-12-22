//! Holds the session at the approval prompt: tells the viewer it is waiting
//! for the user, and tells it when the connection is refused.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use meshrmm_protocol::{SignalErrorCode, SignalMessage};
use meshrmm_signaling_client::{
    SignalingConnection, authenticated_websocket, is_terminal_websocket_error,
};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use url::Url;

use super::{Answer, ApprovalPrompt, ConnectionApproval, Decision, Question, remaining_seconds};
use crate::remote::config::ExecutionMode;

/// How long after its own deadline the service waits for a helper that has
/// not answered, before answering for it.
const HELPER_GRACE: Duration = Duration::from_secs(5);
/// How often a lost signaling connection is tried again while waiting.
const RECONNECT_INTERVAL: Duration = Duration::from_secs(2);
/// How often a prompt that could not be shown is tried again while waiting,
/// as when the viewer reconnects before the session's helper is back after
/// an Agent restart. Only Linux and macOS ask a helper that may not be up
/// yet; Windows launches a helper of its own for each prompt.
const PROMPT_RETRY_INTERVAL: Duration = Duration::from_secs(1);
const PROMPT_RETRIES: bool = cfg!(unix);

/// Whether the connection may go ahead: asks the user unless this session
/// was already answered. A refusal is reported to the viewer.
pub async fn obtain(
    approval: &ConnectionApproval,
    signal_url: &Url,
    token: &str,
    mode: ExecutionMode,
) -> anyhow::Result<bool> {
    let (answer, socket) = match approval.previous_answer() {
        Some(answer) => (answer, None),
        None => {
            let (decision, socket) =
                ask_while_signaling(approval.prompt(), signal_url, token, mode).await?;
            let answer = decision.answer(&approval.prompt().question);
            tracing::info!(?decision, ?answer, "connection approval answered");
            approval.record(answer);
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

/// Shows the prompt, and meanwhile answers the viewer's requests to start
/// with how long it may wait. Returns the answer and the signaling
/// connection, if one is open.
async fn ask_while_signaling(
    prompt: &ApprovalPrompt,
    signal_url: &Url,
    token: &str,
    mode: ExecutionMode,
) -> anyhow::Result<(Decision, Option<SignalingConnection>)> {
    let started = Instant::now();
    let deadline = started + prompt.timeout + HELPER_GRACE;
    let mut asking = Prompt::start(prompt, mode);
    let mut socket = None;
    let mut reconnect = tokio::time::interval(RECONNECT_INTERVAL);
    reconnect.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut retry = tokio::time::interval_at(
        Instant::now() + PROMPT_RETRY_INTERVAL,
        PROMPT_RETRY_INTERVAL,
    );
    retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let waiting = SignalMessage::AwaitingApproval {
            remaining_seconds: remaining_seconds(prompt.timeout, started.elapsed()),
            refuse_unanswered: matches!(
                prompt.question,
                Question::Connection {
                    refuse_unanswered: true
                }
            ),
        };
        tokio::select! {
            answer = asking.answer() => match answer {
                Ok(decision) => return Ok((decision, socket)),
                Err(error) => {
                    // Nobody can answer a prompt that is not shown, so the
                    // policy's timeout still applies; it is shown again once
                    // it can be.
                    tracing::warn!(error = ?error, "the connection approval prompt failed");
                    asking = Prompt::Unavailable;
                }
            },
            // The session's helper may not be up yet, as after an Agent
            // restart: show the prompt as soon as it is, for the time left.
            _ = retry.tick(), if PROMPT_RETRIES && matches!(asking, Prompt::Unavailable) => {
                let left = prompt.timeout.saturating_sub(started.elapsed());
                if !left.is_zero() {
                    let remaining = ApprovalPrompt {
                        timeout: left,
                        ..prompt.clone()
                    };
                    match Prompt::try_start(&remaining, mode) {
                        Ok(shown) => {
                            tracing::info!(
                                remaining_seconds = left.as_secs(),
                                "showed the connection approval prompt once it could be"
                            );
                            asking = shown;
                        }
                        Err(error) => tracing::debug!(error = ?error, "the connection approval prompt still can't be shown"),
                    }
                }
            }
            () = tokio::time::sleep_until(deadline) => {
                tracing::warn!("the connection approval prompt did not answer in time");
                return Ok((Decision::TimedOut, socket));
            }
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

/// Where the prompt runs: a helper on the console for the service, or this
/// process in console mode.
pub(crate) enum Prompt {
    #[cfg(windows)]
    Helper(crate::remote::capture_helper::ApprovalHelper),
    #[cfg(unix)]
    Helper(crate::remote::helper::coordinator::ApprovalRequest),
    InProcess {
        answer: tokio::task::JoinHandle<Option<Decision>>,
        cancelled: Arc<AtomicBool>,
    },
    /// The window of a support session, in which only the person at the
    /// computer can accept.
    Guest(tokio::sync::oneshot::Receiver<Decision>),
    /// The prompt could not be shown.
    Unavailable,
    /// Nobody can be at the console to answer, as at a Windows login screen
    /// nobody has touched.
    #[cfg(target_os = "linux")]
    Unattended,
}

impl Prompt {
    fn start(prompt: &ApprovalPrompt, mode: ExecutionMode) -> Self {
        Self::try_start(prompt, mode).unwrap_or_else(|error| {
            tracing::warn!(error = ?error, "could not show the connection approval prompt yet; trying again");
            Self::Unavailable
        })
    }

    /// Starts the prompt, or tells why it can't be shown yet.
    pub(crate) fn try_start(prompt: &ApprovalPrompt, mode: ExecutionMode) -> anyhow::Result<Self> {
        if crate::quick_support::active() {
            return Ok(Self::Guest(crate::quick_support::ask(
                prompt.reason.clone(),
            )));
        }
        #[cfg(target_os = "linux")]
        if mode == ExecutionMode::Service && crate::remote::linux::sessions::console_unattended() {
            return Ok(Self::Unattended);
        }
        // The installed Agent asks through the helper in the console's session.
        #[cfg(windows)]
        let helper = (mode == ExecutionMode::Worker)
            .then(|| crate::remote::capture_helper::ApprovalHelper::start(prompt));
        #[cfg(unix)]
        let helper = (mode == ExecutionMode::Service)
            .then(|| crate::remote::helper::coordinator::ApprovalRequest::start(prompt));
        if let Some(helper) = helper {
            return helper.map(Self::Helper);
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&cancelled);
        let prompt = prompt.clone();
        Ok(Self::InProcess {
            answer: tokio::task::spawn_blocking(move || {
                super::ask(&prompt, || stop.load(Ordering::Acquire))
            }),
            cancelled,
        })
    }

    pub(crate) async fn answer(&mut self) -> anyhow::Result<Decision> {
        match self {
            Self::Helper(helper) => helper.answer().await,
            Self::InProcess { answer, .. } => (&mut *answer)
                .await?
                .ok_or_else(|| anyhow::anyhow!("the connection approval prompt was cancelled")),
            // Without a window to ask in, nobody can answer.
            Self::Guest(answer) => Ok(answer.await.unwrap_or(Decision::TimedOut)),
            Self::Unavailable => std::future::pending().await,
            #[cfg(target_os = "linux")]
            Self::Unattended => Ok(Decision::LockedAndIdle),
        }
    }
}

impl Drop for Prompt {
    fn drop(&mut self) {
        if let Self::InProcess { cancelled, .. } = self {
            cancelled.store(true, Ordering::Release);
        }
    }
}
