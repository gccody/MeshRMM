//! Messages between the root coordinator and a session helper, one
//! length-prefixed postcard message at a time over a Unix socket.
use std::io::{Read, Write};

use anyhow::{Context, bail};
use meshrmm_protocol::{
    Annotation, ChromaMode, ClipboardContent, Codec, CursorShape, Display, DisplayId, FileMessage,
    HeadlessResolution, RemoteInput, VideoFormat,
};
use serde::{Deserialize, Serialize};

use crate::remote::connection_approval::Question;
use crate::remote::restart_notice::RestartNotice;
use crate::remote::support::menu::{FromTray, ToTray};
use crate::remote::thumbnail::{Capture, Signature};

/// Bumped whenever a message changes; the coordinator refuses other helpers.
pub(crate) const VERSION: u32 = 15;
/// A 2560x1600 keyframe is well under this.
const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

/// The helper's first message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Hello {
    pub version: u32,
    /// Whether the helper runs in the login window's session rather than a
    /// user's.
    pub login_window: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) struct StreamSettings {
    pub frames_per_second: u32,
    pub bitrate_bits_per_second: u32,
    /// The share of each side of the captured picture that is encoded, in
    /// percent: less on a slow network.
    pub scale_percent: u32,
    pub codec: Codec,
    pub chroma: ChromaMode,
    pub capture_cursor: bool,
    /// The size of the virtual display the helper adds when the session has
    /// no monitor.
    pub headless: HeadlessResolution,
}

/// What the session shows the Mac's user.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct SessionUi {
    pub viewer_name: String,
    /// Whether company policy shows the "connected remotely" banner.
    pub show_banner: bool,
    /// The connection notification, when the session has not shown it yet.
    pub notification: Option<String>,
    /// What the blackout shows the Mac's user.
    pub blackout_message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum Request {
    /// A remote session starts using this helper.
    BeginSession(SessionUi),
    /// The session no longer uses this helper: undo everything it changed.
    EndSession,
    Start {
        display_id: Option<DisplayId>,
        settings: StreamSettings,
    },
    StopCapture,
    /// The session's displays, without capturing: what the coordinator
    /// offers the viewer of a session that is not the one it shows.
    #[cfg(target_os = "linux")]
    Displays,
    /// Stops capture and the encoder until the next `Start`, keeping what
    /// the session shows, such as the display border.
    PauseCapture,
    Keyframe,
    SetBitrate(u32),
    SetCursorCapture(bool),
    Input(RemoteInput),
    /// The keys that type the start of this text in the session's keyboard
    /// layout, for the coordinator to press. On X11 the helper may bind spare
    /// keys for the plan, which it keeps until `RestoreKeyboard`.
    #[cfg(target_os = "linux")]
    PlanTyping(String),
    /// Unbinds the spare keys bound for the last `PlanTyping`.
    #[cfg(target_os = "linux")]
    RestoreKeyboard,
    /// Presses these keys, which clear the session's screen locker, type a
    /// password and submit it, through the session's own display server:
    /// the coordinator checked the locker the helper's `TypePassword` named,
    /// and uinput doesn't reach a session offered as one of its own.
    #[cfg(target_os = "linux")]
    TypeIntoLocker(crate::remote::linux::layout::KeyPlan),
    ReleaseInput,
    Annotate(Annotation),
    SetWallpaperHidden(bool),
    SetPreventIdleLock(bool),
    SetBlackout(bool),
    SetAgentInputBlocked(bool),
    Clipboard(ClipboardContent),
    Files(FileMessage),
    StartChat,
    StopChat,
    Chat(String),
    StartAudio,
    StopAudio,
    SetDisplayBorder(bool),
    /// Asks the user to accept a connection, or whether to restart now; the
    /// answer arrives as `Event::ApprovalDecision`. One prompt of each kind
    /// may show.
    PromptApproval {
        question: Question,
        text: String,
        reason: String,
        timeout_seconds: u32,
        lock_idle_seconds: u32,
    },
    CancelApproval {
        restart: bool,
    },
    ClearClipboard,
    LockScreen,
    LogOut,
    /// A JPEG of the main display for the dashboard, unless it looks like
    /// the given image.
    Thumbnail(Option<Signature>),
    /// Tells the user a terminal opened on their computer, with the
    /// company's connection notification.
    ShowTerminalNotice(String),
    /// Tells the user the computer will restart, and again as it nears,
    /// replacing any restart notice already counting down.
    ShowRestartNotice(RestartNotice),
    /// Fills a credential the server keeps into the password prompt the
    /// session shows (credential passthrough), without submitting it.
    FillCredential(Credential),
    /// Asks the user for a username and password to save for credential
    /// autofill. What they type, or nothing when they cancel, arrives as
    /// `Event::CredentialsEntered`; a session's end cancels the dialog.
    PromptCredentials,
    /// What this user's tray shows, or something to tell them.
    Tray(ToTray),
}

/// A username and password for a prompt. Its `Debug` leaves the password
/// out, and both are wiped when it is dropped.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Credential {
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Credential")
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

impl Drop for Credential {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.username.zeroize();
        self.password.zeroize();
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Call {
    pub id: u64,
    pub request: Request,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum Reply {
    Done,
    Started {
        displays: Vec<Display>,
        active_display: Display,
        format: VideoFormat,
        /// Whether the helper added a virtual display for this stream.
        virtual_display: bool,
    },
    Thumbnail(Capture),
    #[cfg(target_os = "linux")]
    Displays(Vec<Display>),
    #[cfg(target_os = "linux")]
    Typing(crate::remote::linux::layout::KeyPlan),
    /// The keys that type the password of a `FillCredential` in the
    /// session's keyboard layout: its prompt is the screen locker `locker`,
    /// a process, which only the keyboard reaches, so the coordinator
    /// checks that process and types the password.
    #[cfg(target_os = "linux")]
    TypePassword {
        plan: crate::remote::linux::layout::KeyPlan,
        locker: u32,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Frame {
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub capture_timestamp_us: u64,
    pub encode_complete_timestamp_us: u64,
}

/// Input state the transport polls for.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) struct InputState {
    pub cursor: CursorShape,
    pub viewer_controls_input: bool,
    pub agent_pointer_display: Option<DisplayId>,
    pub agent_input_blocked: bool,
    pub blacked_out: bool,
}

impl Default for InputState {
    fn default() -> Self {
        Self {
            cursor: CursorShape::Default,
            viewer_controls_input: false,
            agent_pointer_display: None,
            agent_input_blocked: false,
            blacked_out: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum Event {
    Reply {
        id: u64,
        result: Result<Reply, String>,
    },
    /// A frame and its sequence number, which shows the coordinator when the
    /// helper had to drop frames.
    Frame(u64, Frame),
    /// Capture stopped on its own, for example when the display went away.
    CaptureEnded(String),
    InputState(InputState),
    Clipboard(ClipboardContent),
    Files(FileMessage),
    Chat(String),
    /// A PCM16 system audio packet.
    Audio(Vec<u8>),
    /// System audio capture stopped on its own.
    AudioEnded,
    /// The answer to `Request::PromptApproval`, as `Decision::to_byte`.
    ApprovalDecision {
        restart: bool,
        decision: u8,
    },
    /// The session pasted files onto `display_id` and asks the coordinator,
    /// which holds the uinput descriptors on Linux, to press Ctrl+V there.
    /// The coordinator honours it only for the helper on the console with a
    /// running session; a helper never injects input itself.
    RequestPaste(DisplayId),
    /// Whether a password prompt a credential can fill shows, when it
    /// changes during a session.
    CredentialPrompt(bool),
    /// The answer to `Request::PromptCredentials`: what the user typed, or
    /// `None` when they cancelled. The coordinator checks it before saving.
    CredentialsEntered(Option<Credential>),
    /// What the user chose in the tray. The coordinator trusts none of it
    /// (`support/mod.rs`).
    Tray(FromTray),
}

pub(crate) fn write<T: Serialize>(writer: &mut impl Write, message: &T) -> anyhow::Result<()> {
    // Wiped afterwards: a message may carry a credential.
    let bytes = zeroize::Zeroizing::new(
        postcard::to_stdvec(message).context("could not encode a helper message")?,
    );
    anyhow::ensure!(
        bytes.len() <= MAX_MESSAGE_BYTES,
        "helper message is too large"
    );
    writer.write_all(&(bytes.len() as u32).to_le_bytes())?;
    writer.write_all(&bytes)?;
    writer.flush()?;
    Ok(())
}

/// The next message, or `None` when the other side closed the connection.
pub(crate) fn read<T: for<'de> Deserialize<'de>>(
    reader: &mut impl Read,
) -> anyhow::Result<Option<T>> {
    let mut length = [0; 4];
    match reader.read_exact(&mut length) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let length = u32::from_le_bytes(length) as usize;
    if length > MAX_MESSAGE_BYTES {
        bail!("helper message of {length} bytes is too large");
    }
    let mut bytes = zeroize::Zeroizing::new(vec![0; length]);
    reader.read_exact(&mut bytes)?;
    Ok(Some(
        postcard::from_bytes(&bytes).context("could not decode a helper message")?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_round_trip_through_the_framing() {
        let mut buffer = Vec::new();
        let call = Call {
            id: 7,
            request: Request::Input(RemoteInput::TypeText {
                display_id: DisplayId(1),
                text: "hello".into(),
            }),
        };
        write(&mut buffer, &call).unwrap();
        write(
            &mut buffer,
            &Event::Frame(
                0,
                Frame {
                    data: vec![0, 0, 0, 1, 0x65],
                    keyframe: true,
                    capture_timestamp_us: 1,
                    encode_complete_timestamp_us: 2,
                },
            ),
        )
        .unwrap();
        let mut reader = buffer.as_slice();
        let decoded: Call = read(&mut reader).unwrap().unwrap();
        assert_eq!(decoded.id, 7);
        assert!(
            matches!(read::<Event>(&mut reader).unwrap(), Some(Event::Frame(0, frame)) if frame.keyframe)
        );
        assert!(read::<Event>(&mut reader).unwrap().is_none());
    }

    #[test]
    fn oversized_messages_are_refused() {
        let mut bytes = (MAX_MESSAGE_BYTES as u32 + 1).to_le_bytes().to_vec();
        bytes.extend_from_slice(&[0; 8]);
        assert!(read::<Event>(&mut bytes.as_slice()).is_err());
    }
}
