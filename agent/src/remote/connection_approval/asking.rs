//! A prompt while it is open: shown as soon as it can be, and answered by the
//! policy when it can't be shown or nobody answers it.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use meshrmm_protocol::DesktopSession;
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout_at};

use super::desktops::{Owner, owner_of};
use super::{ApprovalPrompt, Decision, Question, remaining_seconds};
use crate::remote::config::ExecutionMode;

/// How long after its own deadline the service waits for a helper that has
/// not answered, before answering for it.
const HELPER_GRACE: Duration = Duration::from_secs(5);
/// How often a prompt that could not be shown is tried again while waiting,
/// as when the viewer reconnects before the session's helper is back after
/// an Agent restart. Only Linux and macOS ask a helper that may not be up
/// yet; Windows launches a helper of its own for each prompt.
const PROMPT_RETRY_INTERVAL: Duration = Duration::from_secs(1);
const PROMPT_RETRIES: bool = cfg!(unix);

/// How a prompt was answered, and by whom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Answered {
    pub(crate) decision: Decision,
    /// Whose desktop it was asked on, or `None` when that can't be told, or
    /// changed meanwhile.
    pub(crate) owner: Option<Owner>,
}

/// Asks the user of one desktop. Dropping it closes the prompt.
pub(crate) struct Asking {
    prompt: ApprovalPrompt,
    session: DesktopSession,
    mode: ExecutionMode,
    started: Instant,
    state: State,
}

enum State {
    Starting(JoinHandle<anyhow::Result<Prompt>>),
    Shown(Prompt),
    Answered(Decision, Prompt),
    /// It can't be shown now, and is tried again then.
    Unavailable(Option<Instant>),
}

impl Asking {
    /// Must be called on the Agent's runtime.
    pub(crate) fn start(
        prompt: &ApprovalPrompt,
        session: DesktopSession,
        mode: ExecutionMode,
    ) -> Self {
        Self {
            state: start(prompt.clone(), session.clone(), mode),
            prompt: prompt.clone(),
            session,
            mode,
            started: Instant::now(),
        }
    }

    /// A prompt shown on `session`'s desktop, which `answer` answers.
    #[cfg(test)]
    pub(crate) fn for_test(
        prompt: &ApprovalPrompt,
        session: DesktopSession,
        answer: tokio::sync::oneshot::Receiver<Decision>,
    ) -> Self {
        Self {
            prompt: prompt.clone(),
            session,
            mode: ExecutionMode::Console,
            started: Instant::now(),
            state: State::Shown(Prompt::Guest(answer)),
        }
    }

    /// Whole seconds until the policy answers.
    pub(crate) fn remaining_seconds(&self) -> u32 {
        remaining_seconds(self.prompt.timeout, self.started.elapsed())
    }

    /// Whether the policy refuses when nobody answers.
    pub(crate) fn refuses_unanswered(&self) -> bool {
        matches!(
            self.prompt.question,
            Question::Connection {
                refuse_unanswered: true
            }
        )
    }

    /// The answer, once somebody or the policy gives it. It can be dropped
    /// and called again while there is none.
    pub(crate) async fn answer(&mut self) -> Answered {
        let deadline = self.started + self.prompt.timeout + HELPER_GRACE;
        loop {
            let failed = match &mut self.state {
                State::Starting(starting) => match timeout_at(deadline, starting).await {
                    Ok(Ok(Ok(shown))) => {
                        self.state = State::Shown(shown);
                        continue;
                    }
                    Ok(Ok(Err(error))) => error,
                    Ok(Err(error)) => error.into(),
                    Err(_) => return self.unanswered().await,
                },
                State::Shown(shown) => match timeout_at(deadline, shown.answer()).await {
                    Ok(Ok(decision)) => {
                        let State::Shown(shown) =
                            std::mem::replace(&mut self.state, State::Unavailable(None))
                        else {
                            unreachable!("it was shown just now");
                        };
                        self.state = State::Answered(decision, shown);
                        continue;
                    }
                    Ok(Err(error)) => error,
                    Err(_) => return self.unanswered().await,
                },
                State::Answered(decision, shown) => {
                    let decision = *decision;
                    let owner = match shown {
                        Prompt::Helper(helper) => helper.owner(),
                        _ => owner_now(self.session.clone()).await,
                    };
                    return Answered { decision, owner };
                }
                State::Unavailable(retry) => {
                    let retry = retry.unwrap_or(deadline).min(deadline);
                    tokio::time::sleep_until(retry).await;
                    let left = self.prompt.timeout.saturating_sub(self.started.elapsed());
                    if Instant::now() >= deadline {
                        return self.unanswered().await;
                    }
                    self.state = if left.is_zero() {
                        State::Unavailable(None)
                    } else {
                        let prompt = ApprovalPrompt {
                            timeout: left,
                            ..self.prompt.clone()
                        };
                        start(prompt, self.session.clone(), self.mode)
                    };
                    continue;
                }
            };
            // Nobody can answer a prompt that is not shown, so the policy's
            // timeout still applies; it is shown once it can be, as when the
            // session's helper comes up, for the time left.
            tracing::debug!(session = %self.session.label(), error = ?failed, "the connection approval prompt can't be shown yet");
            self.state =
                State::Unavailable(PROMPT_RETRIES.then(|| Instant::now() + PROMPT_RETRY_INTERVAL));
        }
    }

    async fn unanswered(&mut self) -> Answered {
        tracing::warn!(session = %self.session.label(), "the connection approval prompt did not answer in time");
        Answered {
            decision: Decision::TimedOut,
            owner: owner_now(self.session.clone()).await,
        }
    }
}

/// Whose `session`'s desktop is now, for an answer no prompt on it gave.
async fn owner_now(session: DesktopSession) -> Option<Owner> {
    tokio::task::spawn_blocking(move || owner_of(&session))
        .await
        .ok()
        .flatten()
}

fn start(prompt: ApprovalPrompt, session: DesktopSession, mode: ExecutionMode) -> State {
    State::Starting(tokio::task::spawn_blocking(move || {
        Prompt::try_start(&prompt, &session, mode).inspect_err(|error| {
            tracing::warn!(session = %session.label(), error = ?error, "could not show the connection approval prompt");
        })
    }))
}

impl Drop for Asking {
    fn drop(&mut self) {
        // Closing a helper's prompt waits for the helper.
        if let State::Shown(shown) | State::Answered(_, shown) =
            std::mem::replace(&mut self.state, State::Unavailable(None))
        {
            let _ = std::thread::Builder::new()
                .name("meshrmm-approval-close".into())
                .spawn(move || drop(shown));
        }
    }
}

/// Where the prompt runs: a helper in the desktop's session for the service,
/// or this process in console mode.
pub(crate) enum Prompt {
    #[cfg(windows)]
    Helper(crate::remote::capture_helper::ApprovalHelper),
    #[cfg(unix)]
    Helper(crate::remote::helper::coordinator::ApprovalRequest),
    InProcess {
        answer: JoinHandle<Option<Decision>>,
        cancelled: Arc<AtomicBool>,
    },
    /// The window of a support session, in which only the person at the
    /// computer can accept.
    Guest(tokio::sync::oneshot::Receiver<Decision>),
    /// Nobody can be at the console to answer, as at a Windows login screen
    /// nobody has touched.
    #[cfg(target_os = "linux")]
    Unattended,
}

impl Prompt {
    /// Starts the prompt on the desktop of `session`, or tells why it can't
    /// be shown yet.
    pub(crate) fn try_start(
        prompt: &ApprovalPrompt,
        session: &DesktopSession,
        mode: ExecutionMode,
    ) -> anyhow::Result<Self> {
        if crate::quick_support::active() {
            return Ok(Self::Guest(crate::quick_support::ask(
                prompt.reason.clone(),
            )));
        }
        #[cfg(target_os = "linux")]
        if mode == ExecutionMode::Service
            && *session == DesktopSession::Console
            && crate::remote::linux::sessions::console_unattended()
        {
            return Ok(Self::Unattended);
        }
        // The installed Agent asks through a helper in the desktop's session.
        #[cfg(windows)]
        let helper = (mode == ExecutionMode::Worker)
            .then(|| crate::remote::capture_helper::ApprovalHelper::start(prompt, session));
        #[cfg(unix)]
        let helper = (mode == ExecutionMode::Service)
            .then(|| crate::remote::helper::coordinator::ApprovalRequest::start(prompt, session));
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

#[cfg(test)]
mod tests {
    use super::super::ConnectionApproval;
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn an_answer_is_not_lost_when_nobody_waits_for_it_just_then() {
        let approval = ConnectionApproval::for_test("asking");
        let (answers, answer) = tokio::sync::oneshot::channel();
        let mut asking = Asking::for_test(approval.prompt(), DesktopSession::Console, answer);
        assert!(asking.refuses_unanswered());
        let briefly = Duration::from_millis(1);
        assert!(
            tokio::time::timeout(briefly, asking.answer())
                .await
                .is_err()
        );
        answers.send(Decision::Declined).unwrap();
        // Capture control stops waiting again for whatever comes first.
        let _ = tokio::time::timeout(Duration::ZERO, asking.answer()).await;
        assert_eq!(asking.answer().await.decision, Decision::Declined);
    }
}
