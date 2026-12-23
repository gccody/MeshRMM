//! Keeps the session to the desktops whose users accepted it. Every start and
//! helper launch checks whose desktop it is for, and a check while capture
//! runs notices when the desktop shown becomes somebody else's.
use super::*;

/// How often it is checked whose desktop is shown.
const CONSENT_POLL_INTERVAL: Duration = Duration::from_millis(250);

impl DesktopCaptureStreamer {
    /// Whether the session may show `display_id`, for a viewer that picks it.
    pub fn access(&mut self, display_id: DisplayId) -> Access {
        let Some(consent) = self.consent.clone() else {
            return Access::Allowed;
        };
        if display_id == background_display().id {
            return Access::Allowed;
        }
        self.refresh_sessions();
        let Some(desktop) = self.desktop_of(Some(display_id)) else {
            return Access::Gone;
        };
        match desktop.owner.as_ref().map(|owner| consent.standing(owner)) {
            Some(Standing::Allowed) => Access::Allowed,
            Some(Standing::Refused(answer)) => Access::Refused(answer),
            Some(Standing::Ask) | None => Access::Ask(desktop),
        }
    }

    /// The desktop `display_id` is on, or `None` when it is of a Remote
    /// Desktop session that is gone.
    fn desktop_of(&self, display_id: Option<DisplayId>) -> Option<Desktop> {
        let session = match display_id.and_then(|id| self.rdp.route(id)) {
            Some((id, _)) => session_label(self.rdp.session(id)?),
            None => DesktopSession::Console,
        };
        Some(self.desktop(session))
    }

    fn desktop(&self, session: DesktopSession) -> Desktop {
        Desktop {
            owner: (self.owner_of)(&session),
            session,
        }
    }

    fn accepted(&self, desktop: &Desktop) -> bool {
        self.consent
            .as_ref()
            .is_none_or(|consent| consent.allows(desktop.owner.as_ref()))
    }

    /// The display to start on: `display_id`, if the session may show its
    /// desktop. Without one named, the first of a Remote Desktop session it
    /// may show stands in for a console it may not.
    pub(super) fn accepted_display(
        &mut self,
        display_id: Option<DisplayId>,
    ) -> anyhow::Result<Option<DisplayId>> {
        if self.consent.is_none() || display_id == Some(background_display().id) {
            self.held.store(false, Ordering::Release);
            return Ok(display_id);
        }
        let desktop = self
            .desktop_of(display_id)
            .context("selected RDP session is no longer available")?;
        if self.accepted(&desktop) {
            self.held.store(false, Ordering::Release);
            return Ok(display_id);
        }
        if display_id.is_none()
            && let Some(display) = self.rdp.displays().find(|display| {
                display.primary && self.accepted(&self.desktop(display.session.clone()))
            })
        {
            let id = display.id;
            self.held.store(false, Ordering::Release);
            return Ok(Some(id));
        }
        self.hold();
        Err(NotAccepted(desktop).into())
    }

    /// Whether `target` is on a sign-in screen's desktop: only its own
    /// secure desktop may then be shown, so that a user who signs in
    /// meanwhile is not.
    pub(super) fn sign_in_screen(&self) -> bool {
        self.consent.is_some() && self.desktop(self.shown_session()).owner == Some(Owner::Nobody)
    }

    /// The session whose desktop the helpers run on, but for the background's.
    fn shown_session(&self) -> DesktopSession {
        match self.selected_session {
            Some(id) => DesktopSession::Rdp {
                id,
                user: self
                    .rdp
                    .session(id)
                    .map(|session| session.user.clone())
                    .unwrap_or_default(),
            },
            None => DesktopSession::Console,
        }
    }

    /// Fails, stopping every helper, unless the session may show the desktop
    /// that `target` is on now.
    pub(super) fn ensure_accepted(&mut self, target: DesktopTarget) -> anyhow::Result<()> {
        if self.consent.is_none() || target == DesktopTarget::Background {
            return Ok(());
        }
        let desktop = self.desktop(self.shown_session());
        if self.accepted(&desktop) {
            return Ok(());
        }
        self.hold();
        Err(NotAccepted(desktop).into())
    }

    /// Stops everything that runs on the desktop: capture, input, the
    /// clipboard, files and chat.
    fn hold(&mut self) {
        // Audio and Ctrl+Alt+Del go by this, so it comes first.
        if !self.held.swap(true, Ordering::AcqRel) {
            tracing::info!(
                session = %self.shown_session().label(),
                "the desktop to show is somebody's who has not accepted the session"
            );
        }
        if let Err(error) = self.shutdown() {
            tracing::warn!(error = ?error, "could not stop the desktop's helpers cleanly");
        }
        self.preferred_desktop = None;
    }

    /// Notices that the desktop shown became somebody's who has not accepted
    /// the session, as when another user signs in at the console, or no
    /// longer counts as accepted, as when a help request ends.
    pub(super) fn poll_consent(&mut self) -> Option<anyhow::Error> {
        let target = self.running.as_ref()?.target;
        if self.consent.is_none() || self.consent_checked.elapsed() < CONSENT_POLL_INTERVAL {
            return None;
        }
        self.consent_checked = Instant::now();
        self.ensure_accepted(target).err()
    }
}
