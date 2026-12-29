use serde::{Deserialize, Serialize};

use crate::{CursorShape, DevicePlatform, DisplayId, RemoteInput, RemoteSessionId, VideoStreamId};

pub const CONTROL_CHANNEL_LABEL: &str = "meshrmm-control-v5";
pub const CONTROL_CHANNEL_PROTOCOL: &str = "meshrmm.control.v5";
/// Maximum UTF-8 payload for a single session chat message.
pub const MAX_CHAT_TEXT_BYTES: usize = 4 * 1024;

pub fn valid_chat_text(text: &str) -> bool {
    !text.trim().is_empty() && text.len() <= MAX_CHAT_TEXT_BYTES && !text.contains('\0')
}

/// Maximum plain-text clipboard payload on the reliable control channel.
pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 60 * 1024;

/// Reliable session-control and input messages carried by the control data channel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SessionMessage {
    Start {
        session_id: RemoteSessionId,
        format: VideoFormat,
    },
    Accepted {
        stream_id: VideoStreamId,
        format: VideoFormat,
    },
    Rejected {
        reason: String,
    },
    StreamConfiguration {
        stream_id: VideoStreamId,
        format: VideoFormat,
        codec_config: Vec<u8>,
    },
    RequestKeyframe {
        stream_id: VideoStreamId,
    },
    SetBitrate {
        bits_per_second: u32,
    },
    /// Compares the two computers' clocks; see [`ClockSync`].
    ClockSync(ClockSync),
    Stop {
        reason: String,
    },
    /// Announces the displays available on the Agent and the display whose
    /// pixels are carried by `stream_id`. Input for any other display is
    /// rejected by the Agent.
    DisplayConfiguration {
        displays: Vec<Display>,
        active_display_id: DisplayId,
        stream_id: VideoStreamId,
        format: VideoFormat,
    },
    SelectDisplay {
        display_id: DisplayId,
    },
    Input(RemoteInput),
    /// The semantic shape of the cursor currently active on the Agent. Native
    /// viewers map unsupported shapes back to their normal default cursor.
    CursorShape {
        shape: CursorShape,
    },
    /// Replaces the peer's clipboard with UTF-8 plain text (legacy wire format).
    Clipboard {
        text: String,
    },
    /// Hardware video profiles and the initial viewer preferences. Profiles
    /// are ordered from most to least preferred.
    ViewerCapabilities {
        profiles: Vec<VideoProfile>,
        quality: VideoQuality,
        chroma: ChromaMode,
        headless_resolution: HeadlessResolution,
    },
    /// Changes the preset and bandwidth limit the sender keeps the video to.
    SetQuality {
        quality: VideoQuality,
    },
    /// Changes chroma fidelity. The sender selects the best mutually supported
    /// codec profile and restarts only the video stream.
    SetChroma {
        mode: ChromaMode,
    },
    /// The viewer advertised a profile but could not initialize it for the
    /// negotiated stream. The sender must try the next compatible profile.
    VideoProfileRejected {
        profile: VideoProfile,
        reason: String,
    },
    /// Session-only plain text chat. Append variants to preserve postcard tags.
    Chat {
        text: String,
    },
    /// Announces support for session chat; both peers must opt in.
    ChatAvailable,
    FileTransfer(crate::FileMessage),
    SetAgentInputBlocked {
        blocked: bool,
    },
    MaintenanceState {
        agent_input_blocked: bool,
        blacked_out: bool,
    },
    SetBlackout {
        enabled: bool,
    },
    MaintenanceError {
        reason: String,
    },
    /// Request the Windows secure attention sequence (Ctrl+Alt+Del).
    /// Keep appended so existing postcard message tags remain stable.
    SendSecureAttention,
    /// Ordered, bounded parts of a rich clipboard payload.
    ClipboardChunk {
        offset: u32,
        total: u32,
        data: Vec<u8>,
    },
    /// Dedicated service-stream capability; appended to preserve existing tags.
    ServiceChannelReady,
    /// Include the Agent's actual cursor in captured video. Appended for wire compatibility.
    SetCursorCapture {
        enabled: bool,
    },
    /// Session wallpaper preference; appended to preserve postcard tags.
    SetWallpaperHidden {
        hidden: bool,
    },
    /// Agent-only monitor outline, excluded from captured video.
    SetDisplayBorder {
        enabled: bool,
    },
    /// Physical monitor containing the agent-side pointer; None while the viewer owns input.
    AgentPointerDisplay {
        display_id: Option<DisplayId>,
    },
    SetPreventIdleLock {
        enabled: bool,
    },
    /// Keep the cursor in encoded video while a viewer records.
    SetRecording {
        enabled: bool,
    },
    /// Action the Agent runs on the viewed Windows session when the remote
    /// session ends. Appended to preserve postcard tags.
    SetSessionCloseAction {
        action: SessionCloseAction,
    },
    /// Empty the viewed Windows session's clipboard when the remote session
    /// ends. Appended to preserve postcard tags.
    SetClearClipboardOnClose {
        enabled: bool,
    },
    /// Request a local Windows credential dialog. No secrets cross the network.
    PromptForCredentials,
    AutofillCredentials,
    ForgetCredentials,
    CredentialState(CredentialState),
    /// Viewer audio preference, sent before `ViewerCapabilities` and on each
    /// mute change. The Agent captures system audio only while `enabled`,
    /// in the first of `formats` it supports. Appended to preserve postcard
    /// tags; older Agents discard it and keep sending PCM.
    SetAudio {
        enabled: bool,
        formats: Vec<AudioFormat>,
    },
    /// The technician's drawing over the viewed display; see [`crate::Annotation`].
    Annotate(crate::Annotation),
    /// Restart the Agent's computer, optionally into Safe Mode with
    /// Networking. The session resumes once the Agent is back online.
    Restart {
        safe_mode: bool,
    },
    /// Sent by the Agent when the control channel opens, before the first
    /// `DisplayConfiguration`: its operating system, and whether Windows
    /// started in Safe Mode.
    DeviceState {
        platform: DevicePlatform,
        safe_mode: bool,
    },
    /// Size of the virtual display the Agent adds while its console has no
    /// monitor; see [`HeadlessResolution`].
    SetHeadlessResolution {
        resolution: HeadlessResolution,
    },
    /// Sent by the viewer: stop typing the last `TypeText`'s text.
    StopTyping,
    /// Sent by the Agent when it starts or stops typing a `TypeText`'s text.
    Typing {
        active: bool,
    },
    /// Sent by the Agent when the displays it offers change, such as an RDP
    /// session starting or ending, while the stream and the display it shows
    /// stay as the last `DisplayConfiguration` announced them. The viewer
    /// replaces its list of displays and leaves its decoder alone.
    DisplayCatalog {
        displays: Vec<Display>,
    },
    /// Sent by the viewer when nothing on its computer shows the session's
    /// video or keeps its frames (`paused`), and when something does again.
    /// While paused the Agent captures, encodes and sends no video; the rest
    /// of the session goes on. Resuming starts a new stream: the viewer gets
    /// a `DisplayConfiguration`, then the new stream's keyframe. Each
    /// connection starts unpaused.
    SetVideoPaused {
        paused: bool,
    },
    /// Sent by the Agent when the session it shows hands the console to
    /// another, as when someone signs in at the login screen or the login
    /// screen restarts, and again when that is over. While `reason` is
    /// `Some`, video waits for the session that took the console, and
    /// `reason` says what for; `None` once capture shows it. This is a
    /// passing state, not a failure: viewers show it in place of the video
    /// and drop it once the Agent sends `None` or video resumes.
    Switching {
        reason: Option<String>,
    },
    /// Sent by the Agent when a user is asked to accept the session on
    /// their desktop, and once it is settled. The viewer counts down.
    DesktopApproval(DesktopApproval),
    /// Sent by the viewer every [`KEYS_HELD_INTERVAL`](crate::KEYS_HELD_INTERVAL)
    /// while a key that is not a modifier is down on the device. A Linux
    /// Agent that stops hearing it lets the keys go, before the desktop
    /// repeats them for as long as their release is delayed.
    KeysHeld,
}

/// Where the Agent stands with a desktop whose user has not accepted the
/// session: the one the viewer picked, or the one on the console now. The
/// session goes on with the display it shows meanwhile. Picking another
/// display takes the question back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopApproval {
    pub session: DesktopSession,
    pub state: DesktopApprovalState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DesktopApprovalState {
    /// Its user is being asked.
    Waiting {
        /// How long until they count as not answering.
        remaining_seconds: u32,
        /// Whether that refuses the session rather than accepting it.
        refuse_unanswered: bool,
    },
    /// Its user refused, now or earlier in this session.
    Declined,
    /// Nobody answered, which company policy takes as a refusal.
    Unanswered,
    /// Nobody is asked any more: they accepted, the viewer picked another
    /// display, or the desktop is gone.
    Over,
}

impl DesktopApproval {
    /// What the viewer tells the technician, `elapsed_seconds` after the
    /// message came, or `None` when there is nothing to tell.
    pub fn text(&self, elapsed_seconds: u32) -> Option<String> {
        let who = match &self.session {
            DesktopSession::Console => "the person at the computer".to_owned(),
            session => session.label(),
        };
        Some(match self.state {
            DesktopApprovalState::Waiting {
                remaining_seconds,
                refuse_unanswered,
            } => {
                let seconds = remaining_seconds.saturating_sub(elapsed_seconds);
                format!(
                    "Waiting for {who} to accept. If nobody answers, their desktop {} in {seconds} second{}. \
                     To cancel, choose another display or the one you are viewing.",
                    if refuse_unanswered {
                        "stays closed"
                    } else {
                        "opens"
                    },
                    if seconds == 1 { "" } else { "s" },
                )
            }
            DesktopApprovalState::Declined => {
                format!("Declined: {who} did not accept this session on their desktop.")
            }
            DesktopApprovalState::Unanswered => {
                format!("No answer from {who}, so this session can't show their desktop.")
            }
            DesktopApprovalState::Over => return None,
        })
    }
}

/// Size of the virtual monitor an Agent adds to a console that has no
/// display attached, so there is a desktop to view. The viewer chooses it;
/// the Agent ignores it while a real monitor is connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HeadlessResolution {
    pub width: u32,
    pub height: u32,
}

impl HeadlessResolution {
    pub const HD: Self = Self::new(1280, 720);
    /// The sizes viewers offer, smallest first.
    pub const PRESETS: [Self; 6] = [
        Self::HD,
        Self::new(1366, 768),
        Self::new(1600, 900),
        Self::new(1920, 1080),
        Self::new(2560, 1440),
        Self::new(3840, 2160),
    ];

    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    /// Whether the virtual display driver can create a monitor of this size.
    pub fn valid(self) -> bool {
        (640..=7680).contains(&self.width) && (480..=4320).contains(&self.height)
    }

    pub fn label(self) -> String {
        format!("{} × {}", self.width, self.height)
    }
}

impl Default for HeadlessResolution {
    fn default() -> Self {
        Self::HD
    }
}

/// System-audio encodings, in the viewer's order of preference. Append new
/// formats before `Unsupported` so older peers still decode the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioFormat {
    /// Interleaved PCM16 on the `meshrmm-audio-v1` channel.
    Pcm16,
    /// 48 kHz stereo Opus on the `meshrmm-audio-opus-v1` channel.
    Opus,
    /// A format added after this build; never sent.
    #[serde(other)]
    Unsupported,
}

/// Session-scoped status only; never contains a password or protected credential blob.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialState {
    pub available: bool,
    pub saved: bool,
    pub prompt_active: bool,
    /// The endpoint's saved credential can fill the prompt showing now.
    pub can_autofill: bool,
    /// A supported sign-in, lock screen or system password prompt is
    /// showing, so a credential the server keeps can fill it (credential
    /// passthrough).
    pub prompt_ready: bool,
    pub message: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionCloseAction {
    #[default]
    NoAction,
    Lock,
    Logout,
}

impl SessionCloseAction {
    pub const ALL: [Self; 3] = [Self::NoAction, Self::Lock, Self::Logout];

    pub fn label(self) -> &'static str {
        match self {
            Self::NoAction => "No action",
            Self::Lock => "Lock",
            Self::Logout => "Logout",
        }
    }
}

impl SessionMessage {
    pub fn encode(&self) -> Result<Vec<u8>, postcard::Error> {
        postcard::to_stdvec(self)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, postcard::Error> {
        let message: Self = postcard::from_bytes(bytes)?;
        if let Self::Chat { text } = &message
            && !valid_chat_text(text)
        {
            return Err(postcard::Error::DeserializeBadEncoding);
        }
        if let Self::Input(RemoteInput::TypeText { text, .. }) = &message
            && (text.len() > crate::MAX_TYPED_TEXT_BYTES || text.contains('\0'))
        {
            return Err(postcard::Error::DeserializeBadEncoding);
        }
        Ok(message)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DesktopSession {
    Console,
    Background,
    Rdp {
        id: u32,
        user: String,
    },
    /// A Linux graphical session with a display server of its own that
    /// draws while it is not on the console, such as an xrdp, VNC or GNOME
    /// remote login session. `id` is the Agent's name for it, `kind` what
    /// it is, such as `xrdp :10`.
    Graphical {
        id: String,
        user: String,
        kind: String,
    },
}

impl DesktopSession {
    pub fn label(&self) -> String {
        match self {
            Self::Console => "Console".into(),
            Self::Background => "Background".into(),
            Self::Rdp { id, user } => format!("{user} (RDP {id})"),
            Self::Graphical { user, kind, .. } => format!("{user} ({kind})"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Display {
    pub session: DesktopSession,
    pub id: DisplayId,
    pub name: String,
    /// Desktop-space coordinates. These may be negative when a display is to
    /// the left of or above the primary display.
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

impl Display {
    pub fn session_displays<'a>(&self, displays: &'a [Self]) -> Vec<&'a Self> {
        displays
            .iter()
            .filter(|d| d.session == self.session)
            .collect()
    }

    pub fn sessions(displays: &[Self]) -> Vec<DesktopSession> {
        let mut sessions = Vec::new();
        for display in displays {
            if !sessions.contains(&display.session) {
                sessions.push(display.session.clone());
            }
        }
        sessions
    }

    pub fn selection_label(&self, index: usize) -> String {
        if self.id == crate::ALL_DISPLAYS_ID || self.name == "All monitors" {
            "All displays".into()
        } else {
            format!("Display {}", index + 1)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Codec {
    H264,
    H265,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChromaMode {
    #[default]
    Yuv420,
    Yuv444,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoProfile {
    pub codec: Codec,
    pub chroma: ChromaMode,
}

/// What the person asks of the picture when the network cannot carry it in
/// full. Within the network's capacity the sender spends bits on each frame
/// first, then gives up frames, then picture size, in the order the preset
/// prefers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum QualityPreset {
    /// Sharp frames at the full frame rate while the network allows, then
    /// fewer frames, then a smaller picture.
    #[default]
    Auto,
    /// Keeps each frame sharp: gives up frames first, down to 5 a second,
    /// and never makes the picture smaller.
    Sharp,
    /// Keeps motion smooth: at least 30 frames a second, giving up sharpness
    /// and then picture size instead.
    Smooth,
}

impl QualityPreset {
    /// The presets in the order viewers list them.
    pub const ALL: [Self; 3] = [Self::Auto, Self::Sharp, Self::Smooth];

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Sharp => "Sharp",
            Self::Smooth => "Smooth",
        }
    }
}

/// The picture the person asks for: a preset and, for a metered link, the
/// most video bits a second the sender may use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoQuality {
    pub preset: QualityPreset,
    pub bandwidth_limit_bits_per_second: Option<u32>,
}

impl VideoQuality {
    /// The limits viewers offer, largest first.
    pub const BANDWIDTH_LIMITS: [u32; 4] = [10_000_000, 5_000_000, 2_000_000, 1_000_000];

    pub fn bandwidth_limit_label(limit: Option<u32>) -> String {
        match limit {
            None => "No limit".to_owned(),
            Some(bits) => format!("{} Mbps", f64::from(bits) / 1_000_000.0),
        }
    }
}

/// The most video bits a second any session uses.
pub const MAX_VIDEO_BITRATE_BITS_PER_SECOND: u32 = 40_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PixelFormat {
    Nv12,
    Ayuv,
}

impl PixelFormat {
    pub fn chroma(self) -> ChromaMode {
        match self {
            Self::Nv12 => ChromaMode::Yuv420,
            Self::Ayuv => ChromaMode::Yuv444,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoFormat {
    /// The encoded picture's size.
    pub width: u32,
    pub height: u32,
    /// The picture's size before the Agent scaled it down for a slow
    /// network: the size it streams at full scale. Viewers lay the picture
    /// out at this size, so a downscaled stream does not shrink the window.
    /// It equals `width` and `height` when the picture is not scaled.
    pub source_width: u32,
    pub source_height: u32,
    pub frames_per_second: u16,
    pub codec: Codec,
    pub pixel_format: PixelFormat,
    pub bitrate_bits_per_second: u32,
}

/// `width` × `height` scaled to `percent` of each side, rounded down to even
/// sides of at least 2 pixels, as encoders need.
pub fn scaled_picture_size(width: u32, height: u32, percent: u32) -> (u32, u32) {
    let side = |length: u32| {
        let scaled = u64::from(length) * u64::from(percent.min(100)) / 100;
        (u32::try_from(scaled).unwrap_or(u32::MAX) & !1).max(2)
    };
    (side(width), side(height))
}

impl VideoFormat {
    /// The percentage of each side of the source picture this stream
    /// encodes, nearest to a whole percent.
    pub fn scale_percent(self) -> u32 {
        if self.source_width == 0 {
            return 100;
        }
        let percent = (u64::from(self.width) * 100 + u64::from(self.source_width) / 2)
            / u64::from(self.source_width);
        u32::try_from(percent).unwrap_or(100).min(100)
    }

    pub fn profile(self) -> VideoProfile {
        VideoProfile {
            codec: self.codec,
            chroma: self.pixel_format.chroma(),
        }
    }
}

/// Lets the viewer place the Agent's timestamps, such as a frame's in its
/// [`VideoPacket`](crate::VideoPacket)s, on its own clock. The viewer sends a
/// `Probe` about once a second, and the Agent answers each at once. What the
/// round trip leaves open is how it divides between the two directions, so
/// one exchange fixes the difference between the clocks to within half of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClockSync {
    Probe {
        /// Monotonic microseconds in the viewer's clock.
        sent_us: u64,
    },
    Reply {
        /// The probe's `sent_us`.
        probe_sent_us: u64,
        /// When the probe arrived, in the clock video timestamps use.
        received_us: u64,
        /// When this left, in the same clock.
        sent_us: u64,
    },
}

#[cfg(test)]
mod tests {
    #[test]
    fn recording_override_round_trips_and_preserves_idle_tag() {
        for enabled in [false, true] {
            let message = super::SessionMessage::SetRecording { enabled };
            assert_eq!(
                super::SessionMessage::decode(&message.encode().unwrap()).unwrap(),
                message
            );
        }
        assert_eq!(
            super::SessionMessage::SetPreventIdleLock { enabled: true }
                .encode()
                .unwrap(),
            vec![31, 1]
        );
    }

    use super::*;

    #[test]
    fn a_desktop_approval_says_whom_it_waits_for_and_how_it_ended() {
        let of = |session, state| DesktopApproval { session, state };
        let bob = DesktopSession::Rdp {
            id: 3,
            user: "bob".into(),
        };
        let waiting = |refuse_unanswered| DesktopApprovalState::Waiting {
            remaining_seconds: 30,
            refuse_unanswered,
        };
        assert_eq!(
            of(bob.clone(), waiting(true)).text(0).unwrap(),
            "Waiting for bob (RDP 3) to accept. If nobody answers, their desktop stays closed \
             in 30 seconds. To cancel, choose another display or the one you are viewing."
        );
        assert_eq!(
            of(DesktopSession::Console, waiting(false))
                .text(29)
                .unwrap(),
            "Waiting for the person at the computer to accept. If nobody answers, their \
             desktop opens in 1 second. To cancel, choose another display or the one you are \
             viewing."
        );
        assert!(
            of(bob.clone(), waiting(true))
                .text(99)
                .unwrap()
                .contains("in 0 seconds")
        );
        assert!(
            of(bob.clone(), DesktopApprovalState::Declined)
                .text(0)
                .unwrap()
                .starts_with("Declined: bob (RDP 3)")
        );
        assert!(
            of(bob.clone(), DesktopApprovalState::Unanswered)
                .text(0)
                .unwrap()
                .starts_with("No answer from bob (RDP 3)")
        );
        assert_eq!(of(bob, DesktopApprovalState::Over).text(0), None);
    }

    #[test]
    fn video_pause_round_trips() {
        for paused in [false, true] {
            let message = SessionMessage::SetVideoPaused { paused };
            assert_eq!(
                SessionMessage::decode(&message.encode().unwrap()).unwrap(),
                message
            );
        }
    }

    #[test]
    fn keys_held_is_appended_and_round_trips() {
        assert_eq!(SessionMessage::KeysHeld.encode().unwrap(), vec![50]);
        assert_eq!(
            SessionMessage::decode(&[50]).unwrap(),
            SessionMessage::KeysHeld
        );
    }

    #[test]
    fn session_close_action_is_appended_and_round_trips() {
        for (index, action) in SessionCloseAction::ALL.into_iter().enumerate() {
            let message = SessionMessage::SetSessionCloseAction { action };
            assert_eq!(message.encode().unwrap(), vec![33, index as u8]);
            assert_eq!(
                SessionMessage::decode(&message.encode().unwrap()).unwrap(),
                message
            );
        }
    }

    #[test]
    fn clear_clipboard_on_close_is_appended_and_round_trips() {
        for enabled in [false, true] {
            let message = SessionMessage::SetClearClipboardOnClose { enabled };
            assert_eq!(message.encode().unwrap(), vec![34, u8::from(enabled)]);
            assert_eq!(
                SessionMessage::decode(&message.encode().unwrap()).unwrap(),
                message
            );
        }
    }

    #[test]
    fn idle_preference_round_trips_without_changing_pointer_tag() {
        for enabled in [true, false] {
            let message = SessionMessage::SetPreventIdleLock { enabled };
            assert_eq!(message.encode().unwrap(), vec![31, u8::from(enabled)]);
            assert_eq!(
                SessionMessage::decode(&message.encode().unwrap()).unwrap(),
                message
            );
        }
        assert_eq!(
            SessionMessage::AgentPointerDisplay { display_id: None }
                .encode()
                .unwrap(),
            vec![30, 0]
        );
    }

    #[test]
    fn quality_presets_and_limits_have_stable_wire_tags() {
        for (preset, tag) in [
            (QualityPreset::Auto, 0),
            (QualityPreset::Sharp, 1),
            (QualityPreset::Smooth, 2),
        ] {
            assert_eq!(postcard::to_stdvec(&preset).unwrap(), vec![tag]);
            assert_eq!(
                postcard::from_bytes::<QualityPreset>(&[tag]).unwrap(),
                preset
            );
        }
        let quality = VideoQuality {
            preset: QualityPreset::Sharp,
            bandwidth_limit_bits_per_second: Some(2_000_000),
        };
        assert_eq!(
            SessionMessage::SetQuality { quality }.encode().unwrap(),
            vec![14, 1, 1, 0x80, 0x89, 0x7a]
        );
        assert_eq!(
            VideoQuality::bandwidth_limit_label(Some(2_000_000)),
            "2 Mbps"
        );
        assert_eq!(VideoQuality::bandwidth_limit_label(None), "No limit");
    }

    #[test]
    fn secure_attention_appends_a_stable_control_message() {
        let message = SessionMessage::SendSecureAttention;
        assert_eq!(message.encode().unwrap(), vec![24]);
        assert_eq!(SessionMessage::decode(&[24]).unwrap(), message);
        assert_eq!(
            SessionMessage::SetBlackout { enabled: true }
                .encode()
                .unwrap(),
            vec![22, 1]
        );
    }

    #[test]
    fn control_message_round_trip() {
        let message = SessionMessage::Start {
            session_id: RemoteSessionId::new("session_opaque_123"),
            format: VideoFormat {
                width: 1920,
                height: 1080,
                source_width: 1920,
                source_height: 1080,
                frames_per_second: 60,
                codec: Codec::H264,
                pixel_format: PixelFormat::Nv12,
                bitrate_bits_per_second: 12_000_000,
            },
        };

        let encoded = message.encode().unwrap();
        assert_eq!(SessionMessage::decode(&encoded).unwrap(), message);
    }

    #[test]
    fn display_configuration_round_trip_preserves_negative_coordinates() {
        let format = VideoFormat {
            width: 2_560,
            height: 1_440,
            source_width: 2_560,
            source_height: 1_440,
            frames_per_second: 60,
            codec: Codec::H264,
            pixel_format: PixelFormat::Nv12,
            bitrate_bits_per_second: 12_000_000,
        };
        let message = SessionMessage::DisplayConfiguration {
            displays: vec![Display {
                session: DesktopSession::Console,
                id: DisplayId(2),
                name: "Left display".into(),
                x: -2_560,
                y: -180,
                width: 2_560,
                height: 1_440,
                primary: false,
            }],
            active_display_id: DisplayId(2),
            stream_id: VideoStreamId(9),
            format,
        };

        let encoded = message.encode().unwrap();
        assert_eq!(SessionMessage::decode(&encoded).unwrap(), message);
    }

    #[test]
    fn pointer_monitor_round_trip_preserves_existing_tags() {
        for display_id in [None, Some(DisplayId(2))] {
            let message = SessionMessage::AgentPointerDisplay { display_id };
            assert_eq!(
                SessionMessage::decode(&message.encode().unwrap()).unwrap(),
                message
            );
            assert_eq!(message.encode().unwrap()[0], 30);
        }
        assert_eq!(
            SessionMessage::SetDisplayBorder { enabled: true }
                .encode()
                .unwrap(),
            vec![29, 1]
        );
    }

    #[test]
    fn display_border_preserves_wire_tags() {
        for enabled in [true, false] {
            let message = SessionMessage::SetDisplayBorder { enabled };
            assert_eq!(message.encode().unwrap(), vec![29, u8::from(enabled)]);
            assert_eq!(
                SessionMessage::decode(&message.encode().unwrap()).unwrap(),
                message
            );
        }
        assert_eq!(
            SessionMessage::SetWallpaperHidden { hidden: true }
                .encode()
                .unwrap(),
            vec![28, 1]
        );
    }

    #[test]
    fn wallpaper_preference_round_trips_and_keeps_existing_tags() {
        for hidden in [false, true] {
            let message = SessionMessage::SetWallpaperHidden { hidden };
            assert_eq!(
                SessionMessage::decode(&message.encode().unwrap()).unwrap(),
                message
            );
        }
        assert_eq!(
            SessionMessage::SetCursorCapture { enabled: true }
                .encode()
                .unwrap(),
            vec![27, 1]
        );
    }

    #[test]
    fn cursor_capture_round_trips_without_changing_cursor_shape_messages() {
        for enabled in [false, true] {
            let message = SessionMessage::SetCursorCapture { enabled };
            assert_eq!(
                SessionMessage::decode(&message.encode().unwrap()).unwrap(),
                message
            );
        }
        // The existing cursor-shape postcard discriminant must remain unchanged.
        assert_eq!(
            SessionMessage::CursorShape {
                shape: CursorShape::Text
            }
            .encode()
            .unwrap(),
            vec![11, 1]
        );
    }

    #[test]
    fn cursor_shape_round_trips_through_control_channel() {
        let message = SessionMessage::CursorShape {
            shape: CursorShape::Text,
        };

        let encoded = message.encode().unwrap();
        assert_eq!(SessionMessage::decode(&encoded).unwrap(), message);
    }

    #[test]
    fn clipboard_text_round_trips_through_control_channel() {
        let message = SessionMessage::Clipboard {
            text: "copied on the other computer — 📋".into(),
        };

        let encoded = message.encode().unwrap();
        assert_eq!(SessionMessage::decode(&encoded).unwrap(), message);
    }

    #[test]
    fn maximum_clipboard_text_fits_the_sctp_message_limit() {
        let message = SessionMessage::Clipboard {
            text: "a".repeat(MAX_CLIPBOARD_TEXT_BYTES),
        };

        assert!(message.encode().unwrap().len() <= 65_536);
    }

    #[test]
    fn viewer_capabilities_round_trip() {
        let message = SessionMessage::ViewerCapabilities {
            profiles: vec![
                VideoProfile {
                    codec: Codec::H265,
                    chroma: ChromaMode::Yuv444,
                },
                VideoProfile {
                    codec: Codec::H265,
                    chroma: ChromaMode::Yuv420,
                },
            ],
            quality: VideoQuality {
                preset: QualityPreset::Smooth,
                bandwidth_limit_bits_per_second: None,
            },
            chroma: ChromaMode::Yuv444,
            headless_resolution: HeadlessResolution::new(1920, 1080),
        };
        let encoded = message.encode().unwrap();
        assert_eq!(SessionMessage::decode(&encoded).unwrap(), message);
    }
}

#[cfg(test)]
mod power_tests {
    use super::*;

    #[test]
    fn power_messages_append_after_annotations() {
        let annotate = SessionMessage::Annotate(crate::Annotation::Clear)
            .encode()
            .unwrap()[0];
        assert_eq!(annotate, 40);
        for (message, bytes) in [
            (SessionMessage::Restart { safe_mode: false }, vec![41, 0]),
            (SessionMessage::Restart { safe_mode: true }, vec![41, 1]),
            (
                SessionMessage::DeviceState {
                    platform: DevicePlatform::Windows,
                    safe_mode: true,
                },
                vec![42, 0, 1],
            ),
            (
                SessionMessage::DeviceState {
                    platform: DevicePlatform::Macos,
                    safe_mode: false,
                },
                vec![42, 1, 0],
            ),
            (
                SessionMessage::DeviceState {
                    platform: DevicePlatform::Linux,
                    safe_mode: false,
                },
                vec![42, 2, 0],
            ),
        ] {
            assert_eq!(message.encode().unwrap(), bytes);
            assert_eq!(SessionMessage::decode(&bytes).unwrap(), message);
        }
    }

    #[test]
    fn headless_resolution_appends_after_power_messages() {
        let message = SessionMessage::SetHeadlessResolution {
            resolution: HeadlessResolution::default(),
        };
        // Postcard varints: 1280 = 0x80 0x0a, 720 = 0xd0 0x05.
        let bytes = vec![43, 0x80, 0x0a, 0xd0, 0x05];
        assert_eq!(message.encode().unwrap(), bytes);
        assert_eq!(SessionMessage::decode(&bytes).unwrap(), message);
    }

    #[test]
    fn headless_resolutions_default_to_720p_and_offer_valid_presets() {
        assert_eq!(
            HeadlessResolution::default(),
            HeadlessResolution::new(1280, 720)
        );
        assert_eq!(
            HeadlessResolution::PRESETS[0],
            HeadlessResolution::default()
        );
        assert!(
            HeadlessResolution::PRESETS
                .iter()
                .all(|preset| preset.valid())
        );
        assert!(
            HeadlessResolution::PRESETS
                .windows(2)
                .all(|pair| pair[0].width < pair[1].width)
        );
        assert_eq!(HeadlessResolution::HD.label(), "1280 × 720");
        for invalid in [
            HeadlessResolution::new(0, 720),
            HeadlessResolution::new(639, 480),
            HeadlessResolution::new(1280, 479),
            HeadlessResolution::new(7681, 4320),
            HeadlessResolution::new(7680, 4321),
        ] {
            assert!(!invalid.valid(), "{invalid:?}");
        }
    }
}

#[cfg(test)]
mod chat_tests {
    use super::*;
    #[test]
    fn unicode_chat_round_trips_and_rejects_invalid_payloads() {
        for text in [
            "Hello 👋\nHow can I help?".to_owned(),
            "é".repeat(MAX_CHAT_TEXT_BYTES / 2),
        ] {
            let message = SessionMessage::Chat { text };
            assert_eq!(
                SessionMessage::decode(&message.encode().unwrap()).unwrap(),
                message
            );
        }
        for text in [
            "".to_owned(),
            " \n".to_owned(),
            "bad\0text".to_owned(),
            "é".repeat(MAX_CHAT_TEXT_BYTES / 2 + 1),
        ] {
            assert!(
                SessionMessage::decode(&SessionMessage::Chat { text }.encode().unwrap()).is_err()
            );
        }
    }
    #[test]
    fn chat_is_appended_without_changing_existing_wire_tags() {
        assert_eq!(
            SessionMessage::Clipboard { text: "x".into() }
                .encode()
                .unwrap(),
            vec![12, 1, b'x']
        );
        assert_eq!(
            SessionMessage::Chat { text: "x".into() }.encode().unwrap(),
            vec![17, 1, b'x']
        );
        assert_eq!(SessionMessage::ChatAvailable.encode().unwrap(), vec![18]);
    }
}

#[cfg(test)]
mod desktop_session_tests {
    use super::*;

    fn display(id: u32, session: DesktopSession) -> Display {
        Display {
            id: DisplayId(id),
            session,
            name: "Monitor".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: false,
        }
    }

    #[test]
    fn linux_graphical_sessions_are_named_by_user_and_kind() {
        let xrdp = DesktopSession::Graphical {
            id: "7".into(),
            user: "alice".into(),
            kind: "xrdp :10".into(),
        };
        assert_eq!(xrdp.label(), "alice (xrdp :10)");
        let displays = vec![
            display(1, DesktopSession::Console),
            display(0x8000_0001, xrdp.clone()),
        ];
        assert_eq!(
            Display::sessions(&displays),
            vec![DesktopSession::Console, xrdp]
        );
        let catalog = SessionMessage::DisplayCatalog { displays };
        assert_eq!(
            SessionMessage::decode(&catalog.encode().unwrap()).unwrap(),
            catalog
        );
    }

    #[test]
    fn selectors_keep_console_background_and_each_rdp_user_separate() {
        let alice = DesktopSession::Rdp {
            id: 3,
            user: "Alice".into(),
        };
        let bob = DesktopSession::Rdp {
            id: 4,
            user: "Alice".into(),
        };
        let displays = vec![
            display(1, DesktopSession::Console),
            display(2, DesktopSession::Console),
            display(crate::BACKGROUND_DISPLAY_ID.0, DesktopSession::Background),
            display(101, alice.clone()),
            display(102, alice.clone()),
            display(103, alice.clone()),
            display(201, bob.clone()),
        ];
        assert_eq!(
            Display::sessions(&displays),
            vec![
                DesktopSession::Console,
                DesktopSession::Background,
                alice,
                bob
            ]
        );
        assert_eq!(displays[0].session_displays(&displays).len(), 2);
        assert_eq!(displays[2].session_displays(&displays).len(), 1);
        assert_eq!(
            displays[3]
                .session_displays(&displays)
                .iter()
                .map(|d| d.id.0)
                .collect::<Vec<_>>(),
            vec![101, 102, 103]
        );
        assert_eq!(displays[6].session_displays(&displays).len(), 1);
        for (index, display) in displays[3].session_displays(&displays).iter().enumerate() {
            assert_eq!(
                display.selection_label(index),
                format!("Display {}", index + 1)
            );
        }
        let catalog = SessionMessage::DisplayCatalog {
            displays: displays.clone(),
        };
        assert_eq!(
            SessionMessage::decode(&catalog.encode().unwrap()).unwrap(),
            catalog
        );
        let message = SessionMessage::DisplayConfiguration {
            displays,
            active_display_id: DisplayId(102),
            stream_id: VideoStreamId(1),
            format: VideoFormat {
                width: 1920,
                height: 1080,
                source_width: 1920,
                source_height: 1080,
                frames_per_second: 30,
                bitrate_bits_per_second: 8_000_000,
                codec: Codec::H264,
                pixel_format: PixelFormat::Nv12,
            },
        };
        assert_eq!(
            SessionMessage::decode(&message.encode().unwrap()).unwrap(),
            message
        );
    }
}

#[cfg(test)]
mod credential_tests {
    use super::*;
    #[test]
    fn credential_messages_append_after_existing_tags() {
        let old = SessionMessage::SetClearClipboardOnClose { enabled: true }
            .encode()
            .unwrap()[0];
        assert_eq!(
            SessionMessage::PromptForCredentials.encode().unwrap()[0],
            old + 1
        );
        for message in [
            SessionMessage::PromptForCredentials,
            SessionMessage::AutofillCredentials,
            SessionMessage::ForgetCredentials,
            SessionMessage::CredentialState(CredentialState {
                available: true,
                saved: true,
                can_autofill: true,
                ..Default::default()
            }),
        ] {
            assert_eq!(
                SessionMessage::decode(&message.encode().unwrap()).unwrap(),
                message
            );
        }
    }

    #[test]
    fn audio_preference_appends_after_credential_state() {
        let credential = SessionMessage::CredentialState(CredentialState::default())
            .encode()
            .unwrap()[0];
        assert_eq!(credential, 38);
        let message = SessionMessage::SetAudio {
            enabled: true,
            formats: vec![AudioFormat::Opus, AudioFormat::Pcm16],
        };
        let bytes = message.encode().unwrap();
        assert_eq!(bytes, vec![39, 1, 2, 1, 0]);
        assert_eq!(SessionMessage::decode(&bytes).unwrap(), message);
        for (format, tag) in [(AudioFormat::Pcm16, 0), (AudioFormat::Opus, 1)] {
            assert_eq!(postcard::to_stdvec(&format).unwrap(), vec![tag]);
        }
        // A format from a newer viewer must not make the whole list unreadable.
        assert_eq!(
            SessionMessage::decode(&[39, 1, 3, 7, 1, 0]).unwrap(),
            SessionMessage::SetAudio {
                enabled: true,
                formats: vec![
                    AudioFormat::Unsupported,
                    AudioFormat::Opus,
                    AudioFormat::Pcm16
                ],
            }
        );
    }
}
