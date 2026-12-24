//! Holds a session to its grant. The server decides the grant and gives it
//! to the Agent over the Agent's own connection, so whatever the viewer
//! sends or claims, nothing outside it is acted on here or sent from here.
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use meshrmm_protocol::{
    Direction, Display, FileDestination, FileMessage, SessionCapability, SessionGrant,
    SessionMessage,
};
use tokio::sync::mpsc;

use super::ControlCommand;

/// The grant as every channel and worker of one connection checks it.
#[derive(Clone)]
pub(super) struct Gate {
    grant: SessionGrant,
    /// What the viewer was told it lacks, once each per connection.
    reported: Arc<Mutex<Vec<SessionCapability>>>,
    errors: mpsc::UnboundedSender<ControlCommand>,
}

impl Gate {
    pub(super) fn new(grant: SessionGrant, errors: mpsc::UnboundedSender<ControlCommand>) -> Self {
        Self {
            grant,
            reported: Arc::default(),
            errors,
        }
    }

    /// A gate whose reports go nowhere.
    #[cfg(test)]
    pub(super) fn for_test(grant: SessionGrant) -> Self {
        Self::new(grant, mpsc::unbounded_channel().0)
    }

    pub(super) fn allows(&self, capability: SessionCapability) -> bool {
        self.grant.allows(capability)
    }

    /// Whether to act on a message from the viewer. File messages always
    /// pass: the file worker checks them, since it answers the ones it
    /// refuses.
    pub(super) fn admits(&self, message: &SessionMessage) -> bool {
        if matches!(message, SessionMessage::FileTransfer(_)) {
            return true;
        }
        match self.grant.check(message.viewer_needs()) {
            Ok(()) => true,
            Err(missing) => {
                self.report(missing);
                false
            }
        }
    }

    fn report(&self, missing: SessionCapability) {
        let mut reported = self.reported.lock().unwrap_or_else(|e| e.into_inner());
        if reported.contains(&missing) {
            return;
        }
        reported.push(missing);
        tracing::warn!(
            ?missing,
            "refused a viewer message the session does not grant"
        );
        let _ = self
            .errors
            .send(ControlCommand::MaintenanceError(missing.denied().into()));
    }
}

/// Which of the device's displays a connection offers the viewer. A display
/// that is not offered cannot be selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Offer {
    /// The background desktop, only when the session may show it.
    pub(super) background: bool,
}

impl Offer {
    pub(super) fn of(self, mut displays: Vec<Display>) -> Vec<Display> {
        displays.retain(|display| {
            self.background || display.id != meshrmm_protocol::BACKGROUND_DISPLAY_ID
        });
        displays
    }
}

/// Refusals waiting for the viewer. One that asks for more at once is not
/// answered for the rest.
const MAX_ANSWERS: usize = 16;
/// Refused transfers, of each side, whose later messages are dropped too.
const MAX_REFUSED_TRANSFERS: usize = 16;
/// Why files aren't dropped or pasted while a support session's program asks
/// the person something. Both click or press keys on the computer.
const QUESTION_OPEN: &str = "Files can't be dropped or pasted while the support program asks the person something. Try again once they have answered.";

/// What to do with a file message of the device's.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outgoing {
    Send(FileMessage),
    /// Refused: the device's file helper gets this answer in the viewer's
    /// place, which ends the transfer there.
    Refuse(FileMessage),
    Drop,
}

/// Checks a connection's file messages in both directions, and answers the
/// refused ones so that neither end waits for them.
pub(super) struct FileRefusals {
    gate: Gate,
    /// Whether a support session's person is deciding something.
    question_open: fn() -> bool,
    answers: VecDeque<FileMessage>,
    refused: VecDeque<u64>,
    /// The viewer's transfer under way, if its files are only stored: it does
    /// nothing to the screen. The file helper receives one at a time.
    stored: Option<u64>,
    /// The viewer's transfers refused because of a question.
    held_back: VecDeque<u64>,
}

impl FileRefusals {
    pub(super) fn new(gate: Gate, question_open: fn() -> bool) -> Self {
        Self {
            gate,
            question_open,
            answers: VecDeque::new(),
            refused: VecDeque::new(),
            stored: None,
            held_back: VecDeque::new(),
        }
    }

    /// The viewer's message, if it is granted. A refused transfer or request
    /// for files is answered with an error; the rest of a refused transfer
    /// is dropped. One that ends only now that a question is open gives the
    /// file helper an error in its place, which discards it there.
    pub(super) fn incoming(&mut self, message: FileMessage) -> Option<FileMessage> {
        let Err(missing) = self.gate.grant.check(message.needs(Direction::ToDevice)) else {
            return self.unless_question(message);
        };
        let id = match message {
            FileMessage::Begin { id, .. } => id,
            FileMessage::Pick => meshrmm_file_transfer::PEER_PICK_ID,
            _ => return None,
        };
        tracing::warn!(
            id,
            ?missing,
            "refused a file transfer the session does not grant"
        );
        self.refuse(id, missing.denied());
        None
    }

    /// The viewer's granted message, unless it would click or press keys
    /// while the person decides something.
    fn unless_question(&mut self, message: FileMessage) -> Option<FileMessage> {
        match &message {
            FileMessage::Begin { id, destination } => {
                let stores = match destination {
                    FileDestination::Documents | FileDestination::Clipboard => true,
                    FileDestination::ClipboardPaste { .. } | FileDestination::Drop { .. } => false,
                };
                if !stores && (self.question_open)() {
                    self.hold_back(*id);
                    return None;
                }
                self.stored = stores.then_some(*id);
                self.held_back.retain(|held_back| held_back != id);
            }
            FileMessage::Entry { id, .. }
            | FileMessage::Chunk { id, .. }
            | FileMessage::EndEntry { id, .. }
            | FileMessage::Totals { id, .. }
            | FileMessage::Finish { id }
                if self.held_back.contains(id) =>
            {
                return None;
            }
            FileMessage::Finish { id } if self.stored != Some(*id) && (self.question_open)() => {
                self.hold_back(*id);
                return Some(FileMessage::Error {
                    id: *id,
                    reason: QUESTION_OPEN.into(),
                });
            }
            _ => {}
        }
        Some(message)
    }

    fn hold_back(&mut self, id: u64) {
        tracing::info!(
            id,
            "refused files dropped or pasted while a question is open"
        );
        if self.held_back.len() == MAX_REFUSED_TRANSFERS {
            self.held_back.pop_front();
        }
        self.held_back.push_back(id);
        self.refuse(id, QUESTION_OPEN);
    }

    fn refuse(&mut self, id: u64, reason: &str) {
        if self.answers.len() < MAX_ANSWERS {
            self.answers.push_back(refusal(id, reason));
        }
    }

    pub(super) fn waiting(&self) -> bool {
        !self.answers.is_empty()
    }

    /// The next answer for the viewer.
    pub(super) fn answer(&mut self) -> Option<FileMessage> {
        self.answers.pop_front()
    }

    /// What to do with a message of the device's for the viewer.
    pub(super) fn outgoing(&mut self, message: FileMessage) -> Outgoing {
        let checked = self.gate.grant.check(message.needs(Direction::FromDevice));
        match (&message, checked) {
            (FileMessage::Begin { id, .. }, Err(missing)) => {
                tracing::info!(
                    id,
                    ?missing,
                    "kept a file transfer the session does not grant"
                );
                if self.refused.len() == MAX_REFUSED_TRANSFERS {
                    self.refused.pop_front();
                }
                self.refused.push_back(*id);
                Outgoing::Refuse(refusal(*id, missing.denied()))
            }
            (_, Err(_)) => Outgoing::Drop,
            // The device's own report that a refused transfer ended.
            (FileMessage::Error { id, .. }, Ok(())) if self.refused.contains(id) => Outgoing::Drop,
            _ => Outgoing::Send(message),
        }
    }
}

fn refusal(id: u64, reason: &str) -> FileMessage {
    FileMessage::Error {
        id,
        reason: reason.into(),
    }
}

#[cfg(test)]
mod tests {
    use meshrmm_protocol::{BACKGROUND_DISPLAY_ID, ClipboardContent, DesktopSession, RemoteInput};

    use super::*;

    fn begin(id: u64, destination: FileDestination) -> FileMessage {
        FileMessage::Begin { id, destination }
    }

    fn error_of(message: Option<FileMessage>) -> (u64, String) {
        match message {
            Some(FileMessage::Error { id, reason }) => (id, reason),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_view_only_session_acts_on_nothing_and_says_so_once() {
        let (errors, mut reports) = mpsc::unbounded_channel();
        let gate = Gate::new(SessionGrant::default(), errors);
        for _ in 0..3 {
            assert!(
                !gate.admits(&SessionMessage::Input(RemoteInput::PointerMove {
                    display_id: meshrmm_protocol::DisplayId(1),
                    x: 1,
                    y: 1,
                }))
            );
            assert!(!gate.admits(&SessionMessage::SendSecureAttention));
            assert!(!gate.admits(&SessionMessage::Restart { safe_mode: false }));
        }
        let copied = ClipboardContent {
            text: Some("secret".into()),
            ..Default::default()
        };
        for message in copied.messages().unwrap() {
            assert!(!gate.admits(&message));
        }
        assert!(gate.admits(&SessionMessage::ChatAvailable));
        let mut told = Vec::new();
        while let Ok(ControlCommand::MaintenanceError(text)) = reports.try_recv() {
            told.push(text);
        }
        assert_eq!(
            told,
            [
                SessionCapability::Control.denied(),
                SessionCapability::ClipboardToDevice.denied()
            ]
        );
    }

    #[test]
    fn control_alone_types_keys_but_not_the_viewers_clipboard() {
        let control = SessionGrant {
            control: true,
            ..SessionGrant::default()
        };
        let display_id = meshrmm_protocol::DisplayId(1);
        let typed = SessionMessage::Input(RemoteInput::TypeText {
            display_id,
            text: "secret".into(),
        });
        let (errors, mut reports) = mpsc::unbounded_channel();
        let gate = Gate::new(control, errors);
        assert!(
            gate.admits(&SessionMessage::Input(RemoteInput::PointerMove {
                display_id,
                x: 1,
                y: 1,
            }))
        );
        assert!(!gate.admits(&typed));
        let copied = ClipboardContent {
            text: Some("secret".into()),
            ..Default::default()
        };
        for message in copied.messages().unwrap() {
            assert!(!gate.admits(&message));
        }
        let Ok(ControlCommand::MaintenanceError(told)) = reports.try_recv() else {
            panic!("the viewer was not told why");
        };
        assert_eq!(told, SessionCapability::ClipboardToDevice.denied());
        assert!(
            Gate::for_test(SessionGrant {
                clipboard_to_device: true,
                ..control
            })
            .admits(&typed)
        );
    }

    #[test]
    fn only_the_displays_a_session_may_show_are_offered() {
        let rdp = DesktopSession::Rdp {
            id: 3,
            user: "bob".into(),
        };
        let displays = [
            (DesktopSession::Console, meshrmm_protocol::DisplayId(1)),
            (DesktopSession::Background, BACKGROUND_DISPLAY_ID),
            (rdp, meshrmm_protocol::DisplayId(3)),
        ]
        .map(|(session, id)| Display {
            session,
            id,
            name: String::new(),
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            primary: true,
        });
        let offered = |background| {
            Offer { background }
                .of(displays.to_vec())
                .iter()
                .map(|display| display.id.0)
                .collect::<Vec<_>>()
        };
        assert_eq!(offered(true), [1, BACKGROUND_DISPLAY_ID.0, 3]);
        assert_eq!(offered(false), [1, 3]);
    }

    #[test]
    fn files_go_only_the_granted_way() {
        let to_device = SessionGrant {
            files_to_device: true,
            ..SessionGrant::default()
        };
        let mut files = FileRefusals::new(Gate::for_test(to_device), || false);
        let upload = begin(1, FileDestination::Documents);
        assert_eq!(files.incoming(upload.clone()), Some(upload));
        assert!(!files.waiting());
        // Asking the device for files, and what the device sends by itself.
        assert_eq!(files.incoming(FileMessage::Pick), None);
        assert_eq!(
            error_of(files.answer()),
            (
                meshrmm_file_transfer::PEER_PICK_ID,
                SessionCapability::FilesFromDevice.denied().into()
            )
        );
        let Outgoing::Refuse(answer) = files.outgoing(begin(7, FileDestination::Documents)) else {
            panic!("the device's files were not refused");
        };
        assert_eq!(error_of(Some(answer)).0, 7);
        let chunk = FileMessage::Finish { id: 7 };
        assert_eq!(files.outgoing(chunk), Outgoing::Drop);
        // The helper's report of the refusal is not another error for the
        // viewer, but its answers to an upload are passed on.
        let report = |id| FileMessage::Error {
            id,
            reason: "cancelled".into(),
        };
        assert_eq!(files.outgoing(report(7)), Outgoing::Drop);
        assert_eq!(files.outgoing(report(1)), Outgoing::Send(report(1)));

        let from_device = SessionGrant {
            files_from_device: true,
            ..SessionGrant::default()
        };
        let mut files = FileRefusals::new(Gate::for_test(from_device), || false);
        assert_eq!(files.incoming(begin(2, FileDestination::Documents)), None);
        assert_eq!(
            error_of(files.answer()),
            (2, SessionCapability::FilesToDevice.denied().into())
        );
        assert_eq!(files.incoming(FileMessage::Pick), Some(FileMessage::Pick));
        let download = begin(8, FileDestination::Documents);
        assert_eq!(files.outgoing(download.clone()), Outgoing::Send(download));
        // Copied files also need the clipboard that way.
        assert!(matches!(
            files.outgoing(begin(9, FileDestination::Clipboard)),
            Outgoing::Refuse(_)
        ));
    }

    #[test]
    fn files_are_not_dropped_or_pasted_while_a_question_is_open() {
        thread_local! {
            static ASKING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        let everything = SessionGrant {
            control: true,
            clipboard_to_device: true,
            files_to_device: true,
            ..SessionGrant::default()
        };
        let mut files = FileRefusals::new(Gate::for_test(everything), || ASKING.get());
        let display_id = meshrmm_protocol::DisplayId(1);
        let acting = [
            FileDestination::Drop {
                display_id,
                x: 1,
                y: 1,
            },
            FileDestination::ClipboardPaste { display_id },
        ];
        let finish = |id| FileMessage::Finish { id };
        for (id, destination) in (1..).zip(acting) {
            // Asked for during the question.
            ASKING.set(true);
            assert_eq!(files.incoming(begin(id, destination.clone())), None);
            assert_eq!(error_of(files.answer()), (id, QUESTION_OPEN.into()));
            ASKING.set(false);
            assert_eq!(files.incoming(finish(id)), None, "it was refused");

            // Arrived when the question came up: the helper discards it.
            let id = id + 10;
            assert!(files.incoming(begin(id, destination.clone())).is_some());
            ASKING.set(true);
            assert_eq!(
                error_of(files.incoming(finish(id))),
                (id, QUESTION_OPEN.into())
            );
            assert_eq!(error_of(files.answer()), (id, QUESTION_OPEN.into()));
            assert_eq!(files.incoming(finish(id)), None);

            ASKING.set(false);
            let id = id + 10;
            assert!(files.incoming(begin(id, destination)).is_some());
            assert_eq!(files.incoming(finish(id)), Some(finish(id)));
        }
        // Files that are only stored don't answer for the person.
        ASKING.set(true);
        for (id, destination) in
            (31..).zip([FileDestination::Documents, FileDestination::Clipboard])
        {
            assert!(files.incoming(begin(id, destination)).is_some());
            assert_eq!(files.incoming(finish(id)), Some(finish(id)));
        }
        assert!(!files.waiting());
    }

    #[test]
    fn a_viewer_that_keeps_asking_gets_a_bounded_number_of_answers() {
        let mut files = FileRefusals::new(Gate::for_test(SessionGrant::default()), || false);
        for id in 0..1000 {
            assert_eq!(files.incoming(begin(id, FileDestination::Documents)), None);
        }
        assert_eq!(files.answers.len(), MAX_ANSWERS);
        for id in 0..1000 {
            files.outgoing(begin(id, FileDestination::Documents));
        }
        assert_eq!(files.refused.len(), MAX_REFUSED_TRANSFERS);
    }
}
