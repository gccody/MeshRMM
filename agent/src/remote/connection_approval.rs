//! Asks the Agent's user to accept a technician's connection before the
//! session streams anything. Company policy turns it on, and the viewer
//! cannot skip it. The user accepts or denies in a prompt on the console's
//! desktop. When nobody answers before the policy's time is up, the policy
//! accepts or refuses the connection, and a computer that has been sitting
//! idle at the lock screen does so at once, since nobody is there to answer.
//! Every other user whose desktop the session is about to show is asked the
//! same way, in their own session ([`desktops`]).
//!
//! The same prompt asks whether to restart now or later after updates (see
//! [`Question`]), for `updates::restart`.
use std::sync::Mutex;
use std::time::Duration;

use meshrmm_protocol::{AgentSessionRequest, RemoteSessionId};

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod asking;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub(crate) mod desktops;
#[cfg(windows)]
mod prompt;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod signaling;
#[cfg(windows)]
pub(crate) mod window;
#[cfg(target_os = "linux")]
pub(crate) use crate::remote::linux::approval::ask;
#[cfg(target_os = "macos")]
pub(crate) use crate::remote::macos::approval::ask;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub(crate) use asking::{Answered, Asking, Prompt};
#[cfg(windows)]
pub use prompt::ask;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub use signaling::obtain;

/// What the computer's users answered the last session that asked. A viewer
/// resume restarts the session with a new streamer, which must not ask them
/// again, and what was refused stays refused.
static ANSWERED: Mutex<Option<SessionAnswers>> = Mutex::new(None);

struct SessionAnswers {
    session_id: RemoteSessionId,
    /// The connection's answer. `None` when only a help request spoke for it.
    connection: Option<Answer>,
    /// Each desktop's, by whose it is.
    desktops: Vec<(desktops::Owner, Answer)>,
}

impl SessionAnswers {
    fn connection(session_id: &RemoteSessionId, answer: Answer) -> Self {
        Self {
            session_id: session_id.clone(),
            connection: Some(answer),
            desktops: Vec::new(),
        }
    }
}

fn answered() -> std::sync::MutexGuard<'static, Option<SessionAnswers>> {
    ANSWERED.lock().unwrap_or_else(|error| error.into_inner())
}

/// What the answer to a prompt means for its connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Accepted,
    /// The user refused it.
    Declined,
    /// Nobody answered, and the policy refuses it then.
    Unanswered,
}

/// What a prompt asks the user. [`Decision::Accepted`] is the first button's
/// answer and [`Decision::Declined`] the second's.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Question {
    /// Accept or deny a connection, which is refused rather than accepted
    /// when nobody answers if `refuse_unanswered`.
    Connection { refuse_unanswered: bool },
    /// Restart now, or postpone it, as the second button says.
    Restart { postpone: String },
}

impl Question {
    /// Whether it asks about a connection rather than a restart.
    pub fn is_connection(&self) -> bool {
        matches!(self, Self::Connection { .. })
    }

    pub fn title(&self) -> &'static str {
        match self {
            Self::Connection { .. } => "Remote connection request",
            Self::Restart { .. } => "Restart to finish updates",
        }
    }

    pub fn accept(&self) -> &'static str {
        match self {
            Self::Connection { .. } => "Accept",
            Self::Restart { .. } => "Restart now",
        }
    }

    pub fn decline(&self) -> &str {
        match self {
            Self::Connection { .. } => "Deny",
            Self::Restart { postpone } => postpone,
        }
    }

    /// The buttons' width, in points at 96 DPI.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub fn button_width(&self) -> u16 {
        match self {
            Self::Connection { .. } => 92,
            Self::Restart { .. } => 150,
        }
    }

    /// Whether it comes to the front as a window the user opened does.
    /// Asking about a restart doesn't, so that what the user is typing
    /// doesn't answer it.
    #[cfg_attr(windows, allow(dead_code))]
    pub fn takes_focus(&self) -> bool {
        self.is_connection()
    }

    /// The answer when the prompt can't be shown: none about a connection,
    /// which the policy answers in time, but a restart's countdown is then
    /// the operating system's to show, at once.
    pub fn unshown(&self) -> Option<Decision> {
        (!self.is_connection()).then_some(Decision::TimedOut)
    }

    /// What happens on its own when the time is up, in words.
    pub fn countdown(&self, timeout: Duration, elapsed: Duration) -> String {
        let seconds = remaining_seconds(timeout, elapsed);
        match self {
            Self::Connection { refuse_unanswered } => format!(
                "{} automatically in {seconds} second{}.",
                if *refuse_unanswered {
                    "Refuses"
                } else {
                    "Accepts"
                },
                if seconds == 1 { "" } else { "s" }
            ),
            Self::Restart { .. } if seconds > 60 => {
                format!(
                    "Restarts automatically in {} minutes.",
                    seconds.div_ceil(60)
                )
            }
            Self::Restart { .. } => format!(
                "Restarts automatically in {seconds} second{}.",
                if seconds == 1 { "" } else { "s" }
            ),
        }
    }
}

/// What the prompt shows and when it answers for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalPrompt {
    pub question: Question,
    pub text: String,
    /// The technician's reason, or empty.
    pub reason: String,
    pub timeout: Duration,
    pub lock_idle: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionApproval {
    session_id: RemoteSessionId,
    prompt: ApprovalPrompt,
}

impl ConnectionApproval {
    /// The approval `request` needs, when its company requires one.
    pub fn for_request(request: &AgentSessionRequest) -> Option<Self> {
        let policy = request.connection_approval.as_ref()?;
        // Out-of-range values come only from a misbehaving server; clamp them
        // so the prompt neither vanishes nor holds the technician for long.
        let timeout = policy.timeout_seconds.clamp(
            meshrmm_protocol::MIN_CONNECTION_APPROVAL_TIMEOUT_SECONDS,
            meshrmm_protocol::MAX_CONNECTION_APPROVAL_TIMEOUT_SECONDS,
        );
        let lock_idle = policy
            .lock_idle_seconds
            .min(meshrmm_protocol::MAX_CONNECTION_APPROVAL_LOCK_IDLE_SECONDS);
        Some(Self {
            session_id: request.session_id.clone(),
            prompt: ApprovalPrompt {
                question: Question::Connection {
                    refuse_unanswered: policy.refuse_unanswered,
                },
                text: meshrmm_protocol::render_connection_approval_message(
                    &policy.message,
                    &request.viewer_name,
                ),
                reason: meshrmm_protocol::connection_reason(&request.connection_reason).to_owned(),
                timeout: Duration::from_secs(timeout.into()),
                lock_idle: Duration::from_secs(lock_idle.into()),
            },
        })
    }

    #[cfg_attr(
        not(any(windows, target_os = "macos", target_os = "linux")),
        allow(dead_code)
    )]
    pub fn prompt(&self) -> &ApprovalPrompt {
        &self.prompt
    }

    /// How this session's connection was already answered, if it was.
    #[cfg_attr(
        not(any(windows, target_os = "macos", target_os = "linux")),
        allow(dead_code)
    )]
    pub fn previous_answer(&self) -> Option<Answer> {
        answered()
            .as_ref()
            .filter(|answers| answers.session_id == self.session_id)
            .and_then(|answers| answers.connection)
    }

    #[cfg_attr(
        not(any(windows, target_os = "macos", target_os = "linux")),
        allow(dead_code)
    )]
    pub fn record(&self, answer: Answer) {
        self.answers(&mut answered()).connection = Some(answer);
    }

    /// What `owner` answered about their desktop, if this session asked.
    fn desktop_answer(&self, owner: &desktops::Owner) -> Option<Answer> {
        answered()
            .as_ref()
            .filter(|answers| answers.session_id == self.session_id)?
            .desktops
            .iter()
            .find(|(whose, _)| whose == owner)
            .map(|(_, answer)| *answer)
    }

    fn record_desktop(&self, owner: desktops::Owner, answer: Answer) {
        let mut answered = answered();
        let desktops = &mut self.answers(&mut answered).desktops;
        desktops.retain(|(whose, _)| *whose != owner);
        desktops.push((owner, answer));
    }

    /// This session's answers, in place of an earlier session's.
    fn answers<'a>(&self, answered: &'a mut Option<SessionAnswers>) -> &'a mut SessionAnswers {
        if answered
            .as_ref()
            .is_none_or(|answers| answers.session_id != self.session_id)
        {
            *answered = Some(SessionAnswers {
                session_id: self.session_id.clone(),
                connection: None,
                desktops: Vec::new(),
            });
        }
        answered.as_mut().expect("just set")
    }

    #[cfg(test)]
    pub fn for_test(session_id: &str) -> Self {
        Self {
            session_id: RemoteSessionId::new(session_id),
            prompt: ApprovalPrompt {
                question: Question::Connection {
                    refuse_unanswered: true,
                },
                text: "Ada would like to connect.".into(),
                reason: String::new(),
                timeout: Duration::from_secs(30),
                lock_idle: Duration::from_secs(60),
            },
        }
    }
}

/// Accepts the connection of `session_id`, as the person at the computer did
/// in the support session's window.
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub fn remember(session_id: &RemoteSessionId) {
    *answered() = Some(SessionAnswers::connection(session_id, Answer::Accepted));
}

/// Asks again when the session accepted last connects.
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub fn forget() {
    *answered() = None;
}

/// Whether the connection of `session_id` was accepted.
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub fn allowed(session_id: &RemoteSessionId) -> bool {
    answer_to_remember(session_id).is_some()
}

/// How long an accepted answer kept for a restart stays valid: long enough
/// for Windows to restart and the technician to reconnect.
const RESTART_ANSWER_LIFETIME: Duration = Duration::from_secs(30 * 60);
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
const RESTART_ANSWER_FILE: &str = "restart-approval";

/// The session to keep accepted across a restart the technician requested
/// from `session_id`, if its connection was accepted.
fn answer_to_remember(session_id: &RemoteSessionId) -> Option<RemoteSessionId> {
    answered()
        .as_ref()
        .filter(|answers| {
            answers.session_id == *session_id && answers.connection == Some(Answer::Accepted)
        })
        .map(|answers| answers.session_id.clone())
}

/// Accepts the remembered session again after the restart, when the answer
/// is recent. That covers the sign-in screen; whoever signs in there is a new
/// sign-in, and is asked.
fn restore_answer(session_id: &str, age: Duration) -> bool {
    if session_id.is_empty() || age > RESTART_ANSWER_LIFETIME {
        return false;
    }
    *answered() = Some(SessionAnswers::connection(
        &RemoteSessionId::new(session_id),
        Answer::Accepted,
    ));
    true
}

/// Keeps this session's accepted answer for the Agent that starts after the
/// restart, so resuming the session does not ask the user again. The file
/// sits in the Agent's administrator-only configuration directory.
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub fn remember_across_restart(session_id: &RemoteSessionId) -> anyhow::Result<()> {
    let path = crate::installer::config_directory()?.join(RESTART_ANSWER_FILE);
    match answer_to_remember(session_id) {
        Some(session_id) => crate::installer::replace_file(&path, session_id.as_str().as_bytes()),
        None => match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        },
    }
}

/// Run once when the coordinator starts.
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub fn restore_after_restart() {
    let Ok(path) = crate::installer::config_directory().map(|d| d.join(RESTART_ANSWER_FILE)) else {
        return;
    };
    let (Ok(session_id), Ok(metadata)) = (std::fs::read_to_string(&path), path.metadata()) else {
        return;
    };
    let _ = std::fs::remove_file(&path);
    let age = metadata
        .modified()
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .unwrap_or(Duration::MAX);
    if restore_answer(session_id.trim(), age) {
        tracing::info!(%session_id, "kept the connection approval of the session that restarted the computer");
    }
}

/// How a prompt was answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Accepted,
    Declined,
    /// Nobody answered in time.
    TimedOut,
    /// The computer was locked and idle, so nobody could answer.
    LockedAndIdle,
}

impl Decision {
    #[cfg_attr(
        not(any(windows, target_os = "macos", target_os = "linux")),
        allow(dead_code)
    )]
    pub fn answer(self, question: &Question) -> Answer {
        match self {
            Self::Accepted => Answer::Accepted,
            Self::Declined => Answer::Declined,
            Self::TimedOut | Self::LockedAndIdle => match question {
                Question::Connection {
                    refuse_unanswered: true,
                } => Answer::Unanswered,
                _ => Answer::Accepted,
            },
        }
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn to_byte(self) -> u8 {
        match self {
            Self::Accepted => 0,
            Self::Declined => 1,
            Self::TimedOut => 2,
            Self::LockedAndIdle => 3,
        }
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn from_byte(byte: u8) -> Option<Self> {
        Some(match byte {
            0 => Self::Accepted,
            1 => Self::Declined,
            2 => Self::TimedOut,
            3 => Self::LockedAndIdle,
            _ => return None,
        })
    }
}

/// The answer the policy gives for the user `elapsed` into the prompt, if it
/// gives one yet. `locked` covers the lock screen and a console nobody is
/// signed in to; `idle` is how long the console has had no input.
#[cfg_attr(
    not(any(windows, target_os = "macos", target_os = "linux")),
    allow(dead_code)
)]
pub fn automatic_decision(
    prompt: &ApprovalPrompt,
    elapsed: Duration,
    locked: bool,
    idle: Duration,
) -> Option<Decision> {
    if locked && idle >= prompt.lock_idle {
        Some(Decision::LockedAndIdle)
    } else if elapsed >= prompt.timeout {
        Some(Decision::TimedOut)
    } else {
        None
    }
}

/// Whole seconds until the prompt is answered for the user, rounded up
/// so the countdown reaches zero only when it is.
#[cfg_attr(
    not(any(windows, target_os = "macos", target_os = "linux")),
    allow(dead_code)
)]
pub fn remaining_seconds(timeout: Duration, elapsed: Duration) -> u32 {
    let remaining = timeout.saturating_sub(elapsed);
    u32::try_from(remaining.as_millis().div_ceil(1000)).unwrap_or(u32::MAX)
}

/// Tests that change the process-wide answers run one at a time.
#[cfg(test)]
pub(crate) static ANSWER_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
mod tests {
    use super::*;

    fn request(session_id: &str) -> AgentSessionRequest {
        AgentSessionRequest {
            grant: Default::default(),
            start_in_background: false,
            idle_policy: Default::default(),
            clear_clipboard_policy: Default::default(),
            blackout_message: String::new(),
            session_banner: true,
            connection_notification: true,
            background_connection_notification: false,
            connection_notification_message: String::new(),
            connection_approval: Some(meshrmm_protocol::ConnectionApproval {
                message: "{user_name} asks\nOK?".into(),
                timeout_seconds: 30,
                lock_idle_seconds: 60,
                refuse_unanswered: false,
            }),
            connection_reason: "  Printer queue\nticket 42 ".into(),
            help_request_id: None,
            viewer_name: "Zoë 王".into(),
            session_id: RemoteSessionId::new(session_id),
            signaling_token: "token".into(),
            expires_at_unix_ms: 1,
            ice_servers: vec![],
        }
    }

    #[test]
    fn only_a_recent_accepted_answer_survives_a_restart() {
        let _answer = ANSWER_LOCK.blocking_lock();
        let approval = ConnectionApproval::for_request(&request("restarting")).unwrap();
        let other = RemoteSessionId::new("other");
        approval.record(Answer::Unanswered);
        assert_eq!(answer_to_remember(&approval.session_id), None);
        approval.record(Answer::Declined);
        assert_eq!(answer_to_remember(&approval.session_id), None);
        approval.record(Answer::Accepted);
        assert_eq!(answer_to_remember(&other), None);
        let remembered = answer_to_remember(&approval.session_id).unwrap();

        *ANSWERED.lock().unwrap() = None;
        assert!(!restore_answer(
            remembered.as_str(),
            RESTART_ANSWER_LIFETIME + Duration::from_secs(1)
        ));
        assert_eq!(approval.previous_answer(), None);
        assert!(restore_answer(remembered.as_str(), Duration::from_secs(90)));
        assert_eq!(approval.previous_answer(), Some(Answer::Accepted));
        *ANSWERED.lock().unwrap() = None;
    }

    fn prompt(timeout: u64, lock_idle: u64) -> ApprovalPrompt {
        ApprovalPrompt {
            question: Question::Connection {
                refuse_unanswered: false,
            },
            text: String::new(),
            reason: String::new(),
            timeout: Duration::from_secs(timeout),
            lock_idle: Duration::from_secs(lock_idle),
        }
    }

    #[test]
    fn only_companies_that_require_approval_prompt_and_the_prompt_is_rendered() {
        let mut off = request("approval-off");
        off.connection_approval = None;
        assert_eq!(ConnectionApproval::for_request(&off), None);
        let approval = ConnectionApproval::for_request(&request("approval-on")).unwrap();
        assert_eq!(
            approval.prompt(),
            &ApprovalPrompt {
                question: Question::Connection {
                    refuse_unanswered: false,
                },
                text: "Zoë 王 asks\nOK?".into(),
                reason: "Printer queue\nticket 42".into(),
                timeout: Duration::from_secs(30),
                lock_idle: Duration::from_secs(60),
            }
        );
    }

    #[test]
    fn a_missing_reason_or_template_falls_back_and_bad_limits_are_clamped() {
        let mut plain = request("approval-plain");
        plain.connection_reason = "bad\ttext".into();
        let policy = plain.connection_approval.as_mut().unwrap();
        policy.message.clear();
        policy.timeout_seconds = 0;
        policy.lock_idle_seconds = u32::MAX;
        let approval = ConnectionApproval::for_request(&plain).unwrap();
        assert_eq!(approval.prompt().text, "Zoë 王 would like to connect.");
        assert_eq!(approval.prompt().reason, "");
        assert_eq!(approval.prompt().timeout, Duration::from_secs(5));
        assert_eq!(approval.prompt().lock_idle, Duration::from_secs(3600));
        plain.connection_approval.as_mut().unwrap().timeout_seconds = u32::MAX;
        assert_eq!(
            ConnectionApproval::for_request(&plain)
                .unwrap()
                .prompt()
                .timeout,
            Duration::from_secs(300)
        );
    }

    #[test]
    fn the_policy_for_no_answer_reaches_the_prompt() {
        let mut refusing = request("approval-refuse");
        refusing
            .connection_approval
            .as_mut()
            .unwrap()
            .refuse_unanswered = true;
        let approval = ConnectionApproval::for_request(&refusing).unwrap();
        assert_eq!(
            approval.prompt().question,
            Question::Connection {
                refuse_unanswered: true
            }
        );
    }

    #[test]
    fn a_resumed_session_keeps_its_answer_and_the_next_session_asks_again() {
        let _answer = ANSWER_LOCK.blocking_lock();
        let first = ConnectionApproval::for_request(&request("approval-first")).unwrap();
        let resumed = ConnectionApproval::for_request(&request("approval-first")).unwrap();
        assert_eq!(first.previous_answer(), None);
        // A refused session stays refused, for the reason it was.
        for answer in [Answer::Declined, Answer::Unanswered, Answer::Accepted] {
            first.record(answer);
            assert_eq!(resumed.previous_answer(), Some(answer));
        }
        let next = ConnectionApproval::for_request(&request("approval-next")).unwrap();
        assert_eq!(next.previous_answer(), None);
    }

    #[test]
    fn the_policy_answers_when_the_time_is_up() {
        let prompt = prompt(30, 60);
        let idle = Duration::from_secs(600);
        assert_eq!(
            automatic_decision(&prompt, Duration::from_secs(29), false, idle),
            None
        );
        assert_eq!(
            automatic_decision(&prompt, Duration::from_secs(30), false, idle),
            Some(Decision::TimedOut)
        );
    }

    #[test]
    fn a_locked_computer_does_not_wait_only_after_sitting_idle() {
        let prompt = prompt(30, 60);
        assert_eq!(
            automatic_decision(&prompt, Duration::ZERO, true, Duration::from_secs(59)),
            None,
            "someone may have just locked it"
        );
        assert_eq!(
            automatic_decision(&prompt, Duration::ZERO, true, Duration::from_secs(60)),
            Some(Decision::LockedAndIdle)
        );
        assert_eq!(
            automatic_decision(
                &prompt,
                Duration::from_secs(5),
                false,
                Duration::from_secs(600)
            ),
            None,
            "an idle but unlocked computer still asks"
        );
        assert_eq!(
            automatic_decision(&self::prompt(30, 0), Duration::ZERO, true, Duration::ZERO),
            Some(Decision::LockedAndIdle),
            "zero never waits while it is locked"
        );
    }

    #[test]
    fn the_countdown_rounds_up_and_stops_at_zero() {
        let timeout = Duration::from_secs(30);
        assert_eq!(remaining_seconds(timeout, Duration::ZERO), 30);
        assert_eq!(remaining_seconds(timeout, Duration::from_millis(100)), 30);
        assert_eq!(remaining_seconds(timeout, Duration::from_millis(29_001)), 1);
        assert_eq!(remaining_seconds(timeout, Duration::from_secs(31)), 0);
    }

    #[test]
    fn each_question_has_its_own_words() {
        let connection = Question::Connection {
            refuse_unanswered: false,
        };
        let refusing = Question::Connection {
            refuse_unanswered: true,
        };
        let restart = Question::Restart {
            postpone: "Postpone 1 hour".into(),
        };
        assert_eq!(
            (connection.accept(), connection.decline()),
            ("Accept", "Deny")
        );
        assert_eq!(
            (restart.accept(), restart.decline()),
            ("Restart now", "Postpone 1 hour")
        );
        assert!(connection.takes_focus() && !restart.takes_focus());
        assert_eq!(connection.unshown(), None);
        assert_eq!(restart.unshown(), Some(Decision::TimedOut));
        let hour = Duration::from_secs(3600);
        let left = |seconds| hour - Duration::from_secs(seconds);
        assert_eq!(
            connection.countdown(hour, left(1)),
            "Accepts automatically in 1 second."
        );
        assert_eq!(
            refusing.countdown(hour, left(2)),
            "Refuses automatically in 2 seconds."
        );
        for (seconds, expected) in [
            (3600, "Restarts automatically in 60 minutes."),
            (601, "Restarts automatically in 11 minutes."),
            (61, "Restarts automatically in 2 minutes."),
            (60, "Restarts automatically in 60 seconds."),
            (1, "Restarts automatically in 1 second."),
        ] {
            assert_eq!(restart.countdown(hour, left(seconds)), expected);
        }
    }

    #[test]
    fn no_answer_follows_the_policy_and_decisions_survive_the_helper_pipe() {
        for decision in [
            Decision::Accepted,
            Decision::Declined,
            Decision::TimedOut,
            Decision::LockedAndIdle,
        ] {
            for refuse_unanswered in [false, true] {
                let expected = match decision {
                    Decision::Accepted => Answer::Accepted,
                    Decision::Declined => Answer::Declined,
                    // Sitting locked is no answer either, so it can't let a
                    // connection in that the policy refuses unanswered.
                    Decision::TimedOut | Decision::LockedAndIdle if refuse_unanswered => {
                        Answer::Unanswered
                    }
                    Decision::TimedOut | Decision::LockedAndIdle => Answer::Accepted,
                };
                let question = Question::Connection { refuse_unanswered };
                assert_eq!(decision.answer(&question), expected, "{decision:?}");
            }
            assert_eq!(Decision::from_byte(decision.to_byte()), Some(decision));
        }
        assert_eq!(Decision::from_byte(4), None);
    }
}
