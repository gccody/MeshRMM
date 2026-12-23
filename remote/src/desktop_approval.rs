//! What the window tells the technician about a desktop whose own user has
//! not accepted the session, and which display their choice then selects.
//! The Agent decides and enforces it; the viewer only shows it.

use std::time::{Duration, Instant};

use meshrmm_protocol::{DesktopApproval, DesktopApprovalState, Display, DisplayId};

/// How long the window says that a user refused or did not answer.
const REFUSAL_SHOWN: Duration = Duration::from_secs(12);

/// The Agent's last word on it, and when it came.
#[derive(Debug, Clone, PartialEq)]
pub struct Notice {
    approval: DesktopApproval,
    since: Instant,
}

impl Notice {
    /// `None` when nothing is left to tell.
    pub fn new(approval: DesktopApproval, now: Instant) -> Option<Self> {
        (approval.state != DesktopApprovalState::Over).then_some(Self {
            approval,
            since: now,
        })
    }

    /// Whether the user is still being asked.
    pub fn waiting(&self) -> bool {
        matches!(self.approval.state, DesktopApprovalState::Waiting { .. })
    }

    /// What the window shows at `now`.
    pub fn text(&self, now: Instant) -> Option<String> {
        let elapsed = now.saturating_duration_since(self.since);
        if !self.waiting() && elapsed >= REFUSAL_SHOWN {
            return None;
        }
        self.approval
            .text(u32::try_from(elapsed.as_secs()).unwrap_or(u32::MAX))
    }
}

/// The display to select when the technician picks the session at `index` of
/// the session menu: its primary one. Picking the session that is shown
/// selects something only while `waiting`, to take the question back.
pub fn session_choice(
    active: &Display,
    displays: &[Display],
    index: usize,
    waiting: bool,
) -> Option<DisplayId> {
    let sessions = Display::sessions(displays);
    let session = sessions.get(index)?;
    if *session == active.session {
        return waiting.then_some(active.id);
    }
    let mut offered = displays
        .iter()
        .filter(|display| display.session == *session);
    let first = offered.clone().next()?;
    Some(offered.find(|display| display.primary).unwrap_or(first).id)
}

/// The display to select when the technician picks the one at `index` of the
/// display menu; see [`session_choice`].
pub fn display_choice(
    active: &Display,
    displays: &[Display],
    index: usize,
    waiting: bool,
) -> Option<DisplayId> {
    let id = active.session_displays(displays).get(index)?.id;
    (id != active.id || waiting).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use meshrmm_protocol::DesktopSession;

    fn display(id: u32, session: DesktopSession, primary: bool) -> Display {
        Display {
            id: DisplayId(id),
            session,
            name: format!("display {id}"),
            x: 0,
            y: 0,
            width: 640,
            height: 480,
            primary,
        }
    }

    fn bob() -> DesktopSession {
        DesktopSession::Rdp {
            id: 3,
            user: "bob".into(),
        }
    }

    fn notice(state: DesktopApprovalState, now: Instant) -> Option<Notice> {
        Notice::new(
            DesktopApproval {
                session: bob(),
                state,
            },
            now,
        )
    }

    #[test]
    fn a_wait_counts_down_and_a_refusal_is_shown_for_a_while() {
        let now = Instant::now();
        let waiting = notice(
            DesktopApprovalState::Waiting {
                remaining_seconds: 30,
                refuse_unanswered: true,
            },
            now,
        )
        .unwrap();
        assert!(waiting.waiting());
        let later = now + Duration::from_secs(20);
        assert!(waiting.text(later).unwrap().contains("in 10 seconds"));

        let declined = notice(DesktopApprovalState::Declined, now).unwrap();
        assert!(!declined.waiting());
        assert!(declined.text(now).is_some());
        assert_eq!(declined.text(now + REFUSAL_SHOWN), None);
        assert_eq!(notice(DesktopApprovalState::Over, now), None);
    }

    #[test]
    fn picking_what_is_shown_only_takes_a_question_back() {
        let displays = [
            display(1, DesktopSession::Console, true),
            display(2, DesktopSession::Console, false),
            display(3, bob(), false),
            display(4, bob(), true),
        ];
        let active = &displays[1];
        assert_eq!(
            session_choice(active, &displays, 1, false),
            Some(DisplayId(4))
        );
        assert_eq!(session_choice(active, &displays, 0, false), None);
        assert_eq!(
            session_choice(active, &displays, 0, true),
            Some(DisplayId(2))
        );
        assert_eq!(session_choice(active, &displays, 2, true), None);
        assert_eq!(
            display_choice(active, &displays, 0, false),
            Some(DisplayId(1))
        );
        assert_eq!(display_choice(active, &displays, 1, false), None);
        assert_eq!(
            display_choice(active, &displays, 1, true),
            Some(DisplayId(2))
        );
    }
}
