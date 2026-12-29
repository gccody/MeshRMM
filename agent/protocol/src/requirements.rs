//! What a session must be granted for each message it carries. The Agent
//! refuses messages by this; viewers use it to offer nothing they would be
//! refused. There is no catch-all arm, so a new message cannot be added
//! without deciding what it needs.

use crate::{
    BACKGROUND_DISPLAY_ID, FileDestination, FileMessage, RemoteInput, SessionCapability,
    SessionCapability as Needs, SessionMessage,
};

impl SessionMessage {
    /// What the session must be granted for the viewer to send this. The
    /// session's screen, sound, chat and annotations need nothing more than
    /// the session itself. File messages go through [`FileMessage`]'s own
    /// requirements.
    pub fn viewer_needs(&self) -> &'static [SessionCapability] {
        match self {
            // Acting on the device.
            Self::Input(RemoteInput::TypeText { .. }) => {
                &[Needs::Control, Needs::ClipboardToDevice]
            }
            Self::Input(_)
            | Self::KeysHeld
            | Self::StopTyping
            | Self::SendSecureAttention
            | Self::SetAgentInputBlocked { .. }
            | Self::SetBlackout { .. }
            | Self::SetWallpaperHidden { .. }
            | Self::Restart { .. }
            | Self::PromptForCredentials
            | Self::AutofillCredentials
            | Self::ForgetCredentials
            | Self::SetSessionCloseAction { .. }
            | Self::SetClearClipboardOnClose { .. } => &[Needs::Control],
            Self::Clipboard { .. } | Self::ClipboardChunk { .. } => &[Needs::ClipboardToDevice],
            Self::FileTransfer(message) => message.needs(Direction::ToDevice),
            Self::SelectDisplay { display_id } if *display_id == BACKGROUND_DISPLAY_ID => {
                &[Needs::Background]
            }
            // What the session shows, and how.
            Self::SelectDisplay { .. }
            | Self::RequestKeyframe { .. }
            | Self::SetBitrate { .. }
            | Self::ViewerCapabilities { .. }
            | Self::SetQuality { .. }
            | Self::SetChroma { .. }
            | Self::VideoProfileRejected { .. }
            | Self::SetVideoPaused { .. }
            // Only the size of the virtual display the session itself adds.
            | Self::SetHeadlessResolution { .. }
            | Self::SetCursorCapture { .. }
            | Self::SetRecording { .. }
            | Self::SetDisplayBorder { .. }
            | Self::SetAudio { .. }
            // Company policy decides whether the viewer may choose this.
            | Self::SetPreventIdleLock { .. }
            | Self::Annotate(_)
            | Self::Chat { .. }
            | Self::ChatAvailable
            | Self::ServiceChannelReady
            // Measures the delay, for the viewer's diagnostics.
            | Self::ClockSync(_)
            | Self::Stop { .. } => &[],
            // The Agent's own messages, which it ignores from a viewer.
            Self::Start { .. }
            | Self::Accepted { .. }
            | Self::Rejected { .. }
            | Self::StreamConfiguration { .. }
            | Self::DisplayConfiguration { .. }
            | Self::DisplayCatalog { .. }
            | Self::CursorShape { .. }
            | Self::AgentPointerDisplay { .. }
            | Self::MaintenanceState { .. }
            | Self::MaintenanceError { .. }
            | Self::CredentialState(_)
            | Self::DeviceState { .. }
            | Self::Typing { .. }
            | Self::Switching { .. }
            | Self::DesktopApproval(_) => &[],
        }
    }
}

/// Which way a session's data goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    ToDevice,
    FromDevice,
}

impl FileMessage {
    /// What the session must be granted for this to go in `direction`.
    pub fn needs(&self, direction: Direction) -> &'static [SessionCapability] {
        match (self, direction) {
            // Neither moves a file: they announce support and answer a
            // transfer the other way.
            (Self::Available | Self::Ack { .. } | Self::Error { .. }, _) => &[],
            // Asks the other end to send files.
            (Self::Pick, Direction::ToDevice) => &[Needs::FilesFromDevice],
            (Self::Pick, Direction::FromDevice) => &[Needs::FilesToDevice],
            (Self::Begin { destination, .. }, Direction::ToDevice) => match destination {
                FileDestination::Documents => &[Needs::FilesToDevice],
                FileDestination::Clipboard => &[Needs::FilesToDevice, Needs::ClipboardToDevice],
                // Pastes into the focused app.
                FileDestination::ClipboardPaste { .. } => &[
                    Needs::FilesToDevice,
                    Needs::ClipboardToDevice,
                    Needs::Control,
                ],
                FileDestination::Drop { .. } => &[Needs::FilesToDevice, Needs::Control],
            },
            (Self::Begin { destination, .. }, Direction::FromDevice) => match destination {
                FileDestination::Documents | FileDestination::Drop { .. } => {
                    &[Needs::FilesFromDevice]
                }
                FileDestination::Clipboard | FileDestination::ClipboardPaste { .. } => {
                    &[Needs::FilesFromDevice, Needs::ClipboardFromDevice]
                }
            },
            (
                Self::Totals { .. }
                | Self::Entry { .. }
                | Self::Chunk { .. }
                | Self::EndEntry { .. }
                | Self::Finish { .. },
                Direction::ToDevice,
            ) => &[Needs::FilesToDevice],
            (
                Self::Totals { .. }
                | Self::Entry { .. }
                | Self::Chunk { .. }
                | Self::EndEntry { .. }
                | Self::Finish { .. },
                Direction::FromDevice,
            ) => &[Needs::FilesFromDevice],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowed(grant: crate::SessionGrant, message: SessionMessage) -> bool {
        grant.check(message.viewer_needs()).is_ok()
    }

    #[test]
    fn typing_text_needs_control_and_the_clipboard() {
        let text = || {
            SessionMessage::Input(RemoteInput::TypeText {
                display_id: crate::DisplayId(1),
                text: "a".into(),
            })
        };
        let control = crate::SessionGrant {
            control: true,
            ..Default::default()
        };
        assert!(allowed(control, SessionMessage::StopTyping));
        assert!(!allowed(control, text()));
        assert!(allowed(
            crate::SessionGrant {
                clipboard_to_device: true,
                ..control
            },
            text()
        ));
    }

    #[test]
    fn only_the_background_display_needs_more_than_the_session() {
        let select = |display_id| SessionMessage::SelectDisplay { display_id };
        let none = crate::SessionGrant::default();
        assert!(allowed(none, select(crate::DisplayId(1))));
        assert!(!allowed(none, select(BACKGROUND_DISPLAY_ID)));
    }

    #[test]
    fn a_file_drop_or_paste_also_acts_on_the_device() {
        let needs = |destination| {
            FileMessage::Begin { id: 1, destination }
                .needs(Direction::ToDevice)
                .contains(&Needs::Control)
        };
        assert!(!needs(FileDestination::Documents));
        assert!(!needs(FileDestination::Clipboard));
        assert!(needs(FileDestination::Drop {
            display_id: crate::DisplayId(1),
            x: 1,
            y: 1
        }));
        assert_eq!(
            FileMessage::Pick.needs(Direction::ToDevice),
            [Needs::FilesFromDevice]
        );
    }
}
