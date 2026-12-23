//! Keeps a remote session to the desktops whose own users accepted it.
//!
//! The user at the console answers for the console's desktop and for the
//! connection as a whole. Another user of the computer, in a Remote Desktop,
//! xrdp or VNC session or signed in at the console later, is asked the first
//! time the session is about to show their desktop. An answer belongs to one
//! sign-in of one user ([`support::sign_in`]), not to a place on the computer: it
//! follows them between the console and Remote Desktop, and never carries
//! over to whoever has the place next.
use std::sync::Arc;

use meshrmm_protocol::DesktopSession;

use super::{Answer, Asking, ConnectionApproval};
use crate::remote::config::ExecutionMode;
use crate::remote::support;

/// Whose a desktop is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owner {
    /// Nobody's: a sign-in screen.
    Nobody,
    /// This sign-in's, as [`support::sign_in`] names it.
    SignIn(String),
}

/// A desktop the Agent can show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Desktop {
    pub session: DesktopSession,
    /// `None` while the Agent can't tell, as in the middle of a sign-in.
    pub owner: Option<Owner>,
}

/// How a desktop stands with the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    Allowed,
    /// Its user has to be asked first.
    Ask,
    Refused(Answer),
}

/// Why capture didn't start: the desktop's user has not accepted the
/// session.
#[derive(Debug)]
pub struct NotAccepted(pub Desktop);

impl std::fmt::Display for NotAccepted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} has not accepted this session on their desktop",
            match &self.0.session {
                DesktopSession::Console => "the person at the computer".to_owned(),
                session => session.label(),
            }
        )
    }
}

impl std::error::Error for NotAccepted {}

/// What the technician is told while the desktop on the screen is one the
/// session may not show.
pub const HELD: &str = "The person now using this desktop has not accepted this session, so it \
     can't be shown. To go on now, choose another display.";

/// Which desktops of this computer one remote session may show.
pub struct Consent {
    approval: ConnectionApproval,
    /// The help request the session was started from.
    help_request: Option<String>,
    /// Whether a help request speaks for a sign-in now. Tests replace it.
    helps: fn(&str, &str) -> bool,
    /// The session starts on the background desktop, which is nobody's.
    in_background: bool,
    /// Whether each desktop's user is asked. Otherwise the connection's
    /// answer covers everything the session can show, as for a support
    /// session, which is kept to the person's own desktop, and an Agent that
    /// runs in a console, which sees only its own.
    each_desktop: bool,
    /// Shows a prompt on a desktop. Tests replace it.
    asks: Asks,
}

type Asks = Box<dyn Fn(&ConnectionApproval, DesktopSession) -> Asking + Send + Sync>;

impl Consent {
    pub fn new(
        approval: ConnectionApproval,
        help_request: Option<String>,
        in_background: bool,
        mode: ExecutionMode,
    ) -> Self {
        Self {
            approval,
            help_request,
            helps: |id, sign_in| {
                support::get().is_some_and(|support| support.approves(id, sign_in))
            },
            in_background,
            each_desktop: mode != ExecutionMode::Console && !crate::quick_support::active(),
            asks: Box::new(move |approval, session| {
                Asking::start(approval.prompt(), session, mode)
            }),
        }
    }

    /// A session whose users are all still to be asked; the help request
    /// `helps`, if any, speaks for the sign-in of the same name.
    #[cfg(test)]
    pub fn for_test(session_id: &str, helps: Option<&str>) -> Arc<Self> {
        Self::asking_with(session_id, helps, |_, _| unreachable!("nobody is asked"))
    }

    /// The same, whose prompts `asks` shows.
    #[cfg(test)]
    pub fn asking_with(
        session_id: &str,
        helps: Option<&str>,
        asks: impl Fn(&ConnectionApproval, DesktopSession) -> Asking + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            approval: ConnectionApproval::for_test(session_id),
            help_request: helps.map(Into::into),
            helps: |id, sign_in| id == sign_in,
            in_background: false,
            each_desktop: true,
            asks: Box::new(asks),
        })
    }

    pub fn approval(&self) -> &ConnectionApproval {
        &self.approval
    }

    /// Itself, for a streamer that must ask it before showing a desktop.
    pub fn of_each_desktop(self: &Arc<Self>) -> Option<Arc<Self>> {
        self.each_desktop.then(|| Arc::clone(self))
    }

    /// Asks the user of `session`'s desktop. Must be called on the Agent's
    /// runtime.
    pub(crate) fn ask(&self, session: DesktopSession) -> Asking {
        (self.asks)(&self.approval, session)
    }

    pub fn standing(&self, owner: &Owner) -> Standing {
        if let (Some(id), Owner::SignIn(sign_in)) = (&self.help_request, owner)
            && (self.helps)(id, sign_in)
        {
            return Standing::Allowed;
        }
        match self.approval.desktop_answer(owner) {
            Some(Answer::Accepted) => Standing::Allowed,
            Some(refused) => Standing::Refused(refused),
            // A sign-in screen shows nobody's desktop, so whoever accepted
            // the connection accepted it too.
            None if *owner == Owner::Nobody
                && self.approval.previous_answer() == Some(Answer::Accepted) =>
            {
                Standing::Allowed
            }
            None => Standing::Ask,
        }
    }

    pub fn allows(&self, owner: Option<&Owner>) -> bool {
        owner.is_some_and(|owner| self.standing(owner) == Standing::Allowed)
    }

    /// Remembers what the user of `session`'s desktop answered, for as long
    /// as the remote session lasts. `owner` is `None` when it can't be told
    /// who answered, which nothing is remembered for.
    pub fn record(&self, session: &DesktopSession, owner: Option<Owner>, answer: Answer) {
        if let Some(owner) = owner {
            self.approval.record_desktop(owner, answer);
        }
        // Whoever is at the console accepts the connection too, when only a
        // help request spoke for it.
        if answer == Answer::Accepted
            && *session == DesktopSession::Console
            && self.approval.previous_answer().is_none()
        {
            self.approval.record(answer);
        }
    }

    /// What a connection needs before it starts, given the computer's
    /// `desktops`, the one it shows first coming first. `wanted` is the one
    /// capture could not start on for want of its user's answer.
    pub(super) fn before_start(&self, wanted: Option<Desktop>, desktops: Vec<Desktop>) -> Before {
        let connection = self.approval.previous_answer();
        if let Some(refused) = connection.filter(|answer| *answer != Answer::Accepted) {
            return Before::Refuse(refused);
        }
        if wanted.is_none()
            && (((!self.each_desktop || self.in_background) && connection.is_some())
                || desktops
                    .iter()
                    .any(|desktop| self.allows(desktop.owner.as_ref())))
        {
            return Before::Start;
        }
        let first = wanted
            .or_else(|| desktops.into_iter().next())
            .unwrap_or(Desktop {
                session: DesktopSession::Console,
                owner: None,
            });
        match first.owner.as_ref().map(|owner| self.standing(owner)) {
            Some(Standing::Allowed) => Before::Start,
            Some(Standing::Refused(answer)) => Before::Refuse(answer),
            // Capture waits until it can be told whose the desktop is.
            None if connection.is_some() => Before::Start,
            Some(Standing::Ask) | None => Before::Ask(first.session),
        }
    }
}

/// See [`Consent::before_start`].
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Before {
    Start,
    Ask(DesktopSession),
    Refuse(Answer),
}

/// Whose `session`'s desktop is now.
#[cfg(windows)]
pub fn owner_of(session: &DesktopSession) -> Option<Owner> {
    crate::remote::session_close::desktop_owner(session)
}

#[cfg(unix)]
pub fn owner_of(session: &DesktopSession) -> Option<Owner> {
    all()
        .into_iter()
        .find(|desktop| desktop.session == *session)
        .and_then(|desktop| desktop.owner)
}

/// Every desktop the Agent can show, the one a session shows first coming
/// first: the console's, unless it shows nothing.
#[cfg(windows)]
pub(super) fn all() -> Vec<Desktop> {
    crate::remote::capture_helper::desktops()
}

#[cfg(unix)]
pub(super) fn all() -> Vec<Desktop> {
    match crate::remote::helper::coordinator::registry() {
        Ok(registry) => registry.desktops(),
        // A console Agent has no helpers and shows its own session.
        Err(_) => vec![Desktop {
            session: DesktopSession::Console,
            owner: support::sign_in::console().map(Owner::SignIn),
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::super::ANSWER_LOCK;
    use super::*;

    fn owner(name: &str) -> Owner {
        Owner::SignIn(name.into())
    }

    fn desktop(session: DesktopSession, owner: Option<Owner>) -> Desktop {
        Desktop { session, owner }
    }

    fn rdp(id: u32) -> DesktopSession {
        DesktopSession::Rdp {
            id,
            user: "bob".into(),
        }
    }

    #[test]
    fn an_answer_belongs_to_one_sign_in_and_lasts_as_long_as_the_session() {
        let _answers = ANSWER_LOCK.blocking_lock();
        let consent = Consent::for_test("per-desktop", None);
        consent.approval().record(Answer::Accepted);
        assert_eq!(consent.standing(&owner("ada")), Standing::Ask);
        consent.record(
            &DesktopSession::Console,
            Some(owner("ada")),
            Answer::Accepted,
        );
        consent.record(&rdp(3), Some(owner("bob")), Answer::Declined);
        consent.record(&rdp(4), Some(owner("eve")), Answer::Unanswered);
        // The same session, after a reconnect.
        let resumed = Consent::for_test("per-desktop", None);
        assert_eq!(resumed.standing(&owner("ada")), Standing::Allowed);
        assert_eq!(
            resumed.standing(&owner("bob")),
            Standing::Refused(Answer::Declined)
        );
        assert_eq!(
            resumed.standing(&owner("eve")),
            Standing::Refused(Answer::Unanswered)
        );
        // Whoever signs in next, and the next session, is asked.
        assert_eq!(resumed.standing(&owner("carol")), Standing::Ask);
        let next = Consent::for_test("per-desktop-next", None);
        assert_eq!(next.standing(&owner("ada")), Standing::Ask);
        assert!(!next.allows(None), "an unknown desktop is nobody's to show");
    }

    #[test]
    fn a_sign_in_screen_is_covered_by_the_connections_answer_alone() {
        let _answers = ANSWER_LOCK.blocking_lock();
        let consent = Consent::for_test("sign-in-screen", Some("ada"));
        assert_eq!(consent.standing(&Owner::Nobody), Standing::Ask);
        // A help request speaks for its own sign-in only.
        assert_eq!(consent.standing(&owner("ada")), Standing::Allowed);
        assert_eq!(consent.standing(&owner("bob")), Standing::Ask);
        // Nor does somebody in another session speak for the console.
        consent.record(&rdp(3), Some(owner("bob")), Answer::Accepted);
        assert_eq!(consent.standing(&Owner::Nobody), Standing::Ask);
        consent.record(
            &DesktopSession::Console,
            Some(owner("carol")),
            Answer::Accepted,
        );
        assert_eq!(consent.standing(&Owner::Nobody), Standing::Allowed);
    }

    #[test]
    fn a_connection_starts_once_a_desktop_it_can_show_accepted_it() {
        let _answers = ANSWER_LOCK.blocking_lock();
        let desktops = |console: &str| {
            vec![
                desktop(DesktopSession::Console, Some(owner(console))),
                desktop(rdp(3), Some(owner("bob"))),
            ]
        };
        let consent = Consent::for_test("before-start", None);
        assert_eq!(
            consent.before_start(None, desktops("ada")),
            Before::Ask(DesktopSession::Console)
        );
        consent.approval().record(Answer::Accepted);
        consent.record(
            &DesktopSession::Console,
            Some(owner("ada")),
            Answer::Accepted,
        );
        assert_eq!(consent.before_start(None, desktops("ada")), Before::Start);
        // Somebody else has the console by the time the viewer resumes.
        assert_eq!(
            consent.before_start(None, desktops("carol")),
            Before::Ask(DesktopSession::Console)
        );
        consent.record(
            &DesktopSession::Console,
            Some(owner("carol")),
            Answer::Declined,
        );
        assert_eq!(
            consent.before_start(None, desktops("carol")),
            Before::Refuse(Answer::Declined)
        );
        // A desktop that may be shown is enough, whatever the console says.
        consent.record(&rdp(3), Some(owner("bob")), Answer::Accepted);
        assert_eq!(consent.before_start(None, desktops("carol")), Before::Start);
        // Capture found only this one to start on.
        assert_eq!(
            consent.before_start(Some(desktop(rdp(4), Some(owner("eve")))), desktops("carol")),
            Before::Ask(rdp(4))
        );
        // Nobody can tell whose the desktop is yet: capture waits, and
        // nobody is asked twice.
        assert_eq!(
            consent.before_start(None, vec![desktop(DesktopSession::Console, None)]),
            Before::Start
        );

        let helped = Consent::for_test("before-start-helped", Some("bob"));
        assert_eq!(
            helped.before_start(None, desktops("ada")),
            Before::Start,
            "the user who asked is in a Remote Desktop session"
        );
        let other = Consent::for_test("before-start-other", Some("dave"));
        assert_eq!(
            other.before_start(None, desktops("ada")),
            Before::Ask(DesktopSession::Console)
        );
        assert_eq!(
            other.before_start(None, Vec::new()),
            Before::Ask(DesktopSession::Console)
        );
        // The background desktop is nobody's, whoever has the console now.
        let background = Consent {
            approval: ConnectionApproval::for_test("before-start-background"),
            help_request: None,
            helps: |_, _| false,
            in_background: true,
            each_desktop: true,
            asks: Box::new(|_, _| unreachable!()),
        };
        assert_eq!(
            background.before_start(None, desktops("ada")),
            Before::Ask(DesktopSession::Console)
        );
        background.approval().record(Answer::Accepted);
        assert_eq!(
            background.before_start(None, desktops("carol")),
            Before::Start
        );
        other.approval().record(Answer::Unanswered);
        assert_eq!(
            other.before_start(None, desktops("dave")),
            Before::Refuse(Answer::Unanswered)
        );
    }
}
