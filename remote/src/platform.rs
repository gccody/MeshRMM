#[cfg(windows)]
mod windows;

#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
mod linux;

use std::sync::Arc;
use std::sync::Mutex;

use meshrmm_protocol::{SessionCapability, SessionGrant};

/// Audio formats this viewer plays, most preferred first.
const AUDIO_FORMATS: &[meshrmm_protocol::AudioFormat] = &[
    meshrmm_protocol::AudioFormat::Opus,
    meshrmm_protocol::AudioFormat::Pcm16,
];

/// The Agent sends system audio only while the viewer is unmuted.
pub fn audio_preference(muted: bool) -> meshrmm_protocol::SessionMessage {
    meshrmm_protocol::SessionMessage::SetAudio {
        enabled: !muted,
        formats: AUDIO_FORMATS.to_vec(),
    }
}

/// A company policy for a per-session toggle, and the viewer's choice for
/// this session. Every new session starts from the company default.
#[derive(Default)]
pub struct PolicyChoice {
    pub policy: meshrmm_protocol::TogglePolicy,
    pub choice: Option<bool>,
}
impl PolicyChoice {
    fn enabled(&self) -> bool {
        self.policy.effective(self.choice)
    }

    /// Flips the choice, or returns `None` while the company manages it.
    fn toggle(&mut self) -> Option<bool> {
        if !self.policy.allow_override {
            return None;
        }
        let enabled = !self.enabled();
        self.choice = Some(enabled);
        Some(enabled)
    }
}

#[derive(Default, Clone)]
pub struct MaintenanceState {
    pub available: bool,
    pub error: Option<String>,
    pub agent_input_blocked: bool,
    pub blacked_out: bool,
    /// `Some(safe_mode)` once the agent reports it can restart its computer.
    pub power: Option<bool>,
    /// The agent's operating system, once it reports it.
    pub platform: Option<meshrmm_protocol::DevicePlatform>,
    /// The agent is typing text from the clipboard.
    pub typing: bool,
    /// A desktop whose user has not accepted the session.
    pub desktop_approval: Option<crate::desktop_approval::Notice>,
}

/// The message that types `text` on `display_id`, nothing for no text, or why
/// the text cannot be typed.
fn type_text_message(
    display_id: meshrmm_protocol::DisplayId,
    text: String,
) -> Result<Option<meshrmm_protocol::SessionMessage>, String> {
    if let Some(problem) = meshrmm_protocol::typed_text_problem(&text) {
        return Err(format!("Clipboard text cannot be typed: {problem}"));
    }
    if text.is_empty() {
        return Ok(None);
    }
    Ok(Some(meshrmm_protocol::SessionMessage::Input(
        meshrmm_protocol::RemoteInput::TypeText { display_id, text },
    )))
}

/// Sends viewer control messages and keeps the transport's input gate in sync
/// with the native window's foreground state.
#[derive(Clone)]
pub struct ControlSink {
    grant: Arc<Mutex<SessionGrant>>,
    idle: Arc<Mutex<PolicyChoice>>,
    idle_disconnect: Arc<Mutex<crate::idle_disconnect::IdleDisconnect>>,
    clear_clipboard: Arc<Mutex<PolicyChoice>>,
    display_border: Arc<Mutex<Option<bool>>>,
    support_session: bool,
    files: meshrmm_file_transfer::TransferSession,
    chat: meshrmm_chat::ChatSession,
    audio: meshrmm_audio::PlaybackState,
    recording: crate::recording::Recorder,
    send: Arc<dyn Fn(meshrmm_protocol::SessionMessage) + Send + Sync>,
    set_input_enabled: Arc<dyn Fn(bool) + Send + Sync>,
    maintenance: Arc<Mutex<MaintenanceState>>,
    credentials: Arc<Mutex<meshrmm_protocol::CredentialState>>,
    technician_blocked: Arc<std::sync::atomic::AtomicBool>,
    wallpaper_hidden: Arc<std::sync::atomic::AtomicBool>,
    remote_cursor_hidden: Arc<std::sync::atomic::AtomicBool>,
    session_close_action: Arc<Mutex<meshrmm_protocol::SessionCloseAction>>,
    restarting: Arc<Mutex<Option<bool>>>,
    toolbox: crate::toolbox::Toolbox,
    stored_credentials: crate::stored_credentials::StoredCredentials,
    quality: Arc<Mutex<meshrmm_protocol::VideoQuality>>,
    chroma: Arc<Mutex<meshrmm_protocol::ChromaMode>>,
    video_pause: crate::video_pause::VideoPause,
    #[cfg(windows)]
    profiles: Arc<Vec<meshrmm_protocol::VideoProfile>>,
}

/// What a [`ControlSink`] is made of: the session state the viewer window
/// reads and changes, and the transport callbacks it sends through.
pub struct ControlSinkParts {
    /// What the session may do.
    pub grant: Arc<Mutex<SessionGrant>>,
    pub idle: Arc<Mutex<PolicyChoice>>,
    pub idle_disconnect: Arc<Mutex<crate::idle_disconnect::IdleDisconnect>>,
    pub clear_clipboard: Arc<Mutex<PolicyChoice>>,
    pub display_border: Arc<Mutex<Option<bool>>>,
    /// Whether this is a Quick Support session.
    pub support_session: bool,
    pub files: meshrmm_file_transfer::TransferSession,
    pub chat: meshrmm_chat::ChatSession,
    pub audio: meshrmm_audio::PlaybackState,
    pub recording: crate::recording::Recorder,
    pub send: Arc<dyn Fn(meshrmm_protocol::SessionMessage) + Send + Sync>,
    pub set_input_enabled: Arc<dyn Fn(bool) + Send + Sync>,
    pub maintenance: Arc<Mutex<MaintenanceState>>,
    pub credentials: Arc<Mutex<meshrmm_protocol::CredentialState>>,
    pub technician_blocked: Arc<std::sync::atomic::AtomicBool>,
    pub wallpaper_hidden: Arc<std::sync::atomic::AtomicBool>,
    pub remote_cursor_hidden: Arc<std::sync::atomic::AtomicBool>,
    pub session_close_action: Arc<Mutex<meshrmm_protocol::SessionCloseAction>>,
    /// Survives reconnects, so the window says the computer is restarting.
    pub restarting: Arc<Mutex<Option<bool>>>,
    /// The technician's toolbox, which outlives reconnects.
    pub toolbox: crate::toolbox::Toolbox,
    /// The credentials the server keeps for the device, which outlive
    /// reconnects.
    pub stored_credentials: crate::stored_credentials::StoredCredentials,
    pub quality: Arc<Mutex<meshrmm_protocol::VideoQuality>>,
    pub chroma: Arc<Mutex<meshrmm_protocol::ChromaMode>>,
    /// What shows the session's video, which each window reports itself to.
    pub video_pause: crate::video_pause::VideoPause,
    #[cfg(windows)]
    pub profiles: Arc<Vec<meshrmm_protocol::VideoProfile>>,
}

impl ControlSink {
    pub fn new(parts: ControlSinkParts) -> Self {
        let ControlSinkParts {
            grant,
            idle,
            idle_disconnect,
            clear_clipboard,
            display_border,
            support_session,
            files,
            chat,
            audio,
            recording,
            send,
            set_input_enabled,
            maintenance,
            credentials,
            technician_blocked,
            wallpaper_hidden,
            remote_cursor_hidden,
            session_close_action,
            restarting,
            toolbox,
            stored_credentials,
            quality,
            chroma,
            video_pause,
            #[cfg(windows)]
            profiles,
        } = parts;
        Self {
            grant,
            idle,
            idle_disconnect,
            clear_clipboard,
            display_border,
            support_session,
            files,
            chat,
            audio,
            recording,
            send,
            set_input_enabled,
            maintenance,
            credentials,
            technician_blocked,
            wallpaper_hidden,
            remote_cursor_hidden,
            session_close_action,
            restarting,
            toolbox,
            stored_credentials,
            quality,
            chroma,
            video_pause,
            #[cfg(windows)]
            profiles,
        }
    }

    /// A window that can show the session's video, counted until dropped;
    /// see [`crate::video_pause`].
    pub fn video_window(&self, shown: bool) -> crate::video_pause::VideoWindow {
        self.video_pause.window(shown)
    }

    /// What the session may do on the device. The Agent refuses the rest, so
    /// the window offers none of it and says why.
    pub fn grant(&self) -> SessionGrant {
        *self.grant.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether the session may act on the device, or only view it.
    pub fn may_control(&self) -> bool {
        self.grant().control
    }

    /// Whether the session may do something that needs `required`; tells the
    /// technician why when it may not.
    fn granted(&self, required: &[SessionCapability]) -> bool {
        match self.grant().check(required) {
            Ok(()) => true,
            Err(missing) => {
                if let Ok(mut state) = self.maintenance.lock() {
                    state.error = Some(format!("{}.", missing.denied()));
                }
                false
            }
        }
    }

    pub fn credential_state(&self) -> meshrmm_protocol::CredentialState {
        self.credentials
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    /// Sends a message from the viewer window. It restarts the idle time only
    /// when its type is one that only a person's action sends; see
    /// [`crate::idle_disconnect::is_activity`].
    pub fn send(&self, message: meshrmm_protocol::SessionMessage) {
        self.send_at(message, std::time::Instant::now());
    }

    /// [`Self::send`] at `now`, which tests choose.
    pub(crate) fn send_at(
        &self,
        message: meshrmm_protocol::SessionMessage,
        now: std::time::Instant,
    ) {
        if crate::idle_disconnect::is_activity(&message) {
            self.idle_disconnect().note_activity(now);
        }
        self.deliver(message);
    }

    /// Sends a message the viewer generates by itself although a person's
    /// action usually sends its type: releasing the keys and buttons still
    /// held when the window loses focus or changes display. It never
    /// restarts the idle time.
    pub fn send_automatic(&self, message: meshrmm_protocol::SessionMessage) {
        self.deliver(message);
    }

    fn deliver(&self, message: meshrmm_protocol::SessionMessage) {
        if self.technician_blocked()
            && matches!(
                &message,
                meshrmm_protocol::SessionMessage::Input(_)
                    | meshrmm_protocol::SessionMessage::SendSecureAttention
                    | meshrmm_protocol::SessionMessage::PromptForCredentials
                    | meshrmm_protocol::SessionMessage::AutofillCredentials
            )
        {
            return;
        }
        if let meshrmm_protocol::SessionMessage::SetQuality { quality: chosen } = &message
            && let Ok(mut quality) = self.quality.lock()
        {
            *quality = *chosen;
        }
        if let meshrmm_protocol::SessionMessage::SetChroma { mode } = &message
            && let Ok(mut chroma) = self.chroma.lock()
        {
            *chroma = *mode;
        }
        (self.send)(message);
    }

    pub fn recording(&self) -> &crate::recording::Recorder {
        &self.recording
    }

    pub fn toggle_recording(&self) {
        if let Some(stream_id) = self.recording.toggle() {
            self.send(meshrmm_protocol::SessionMessage::RequestKeyframe { stream_id });
        }
    }

    pub fn audio_muted(&self) -> bool {
        self.audio.muted()
    }

    /// Mutes or unmutes remote audio, tells the Agent, and remembers the
    /// choice for later sessions.
    pub fn toggle_audio(&self) {
        let muted = self.audio.toggle();
        self.send(audio_preference(muted));
        if let Err(error) = crate::preferences::set_audio_muted(muted)
            && let Ok(mut state) = self.maintenance.lock()
        {
            state.error = Some(error.to_string());
        }
    }

    /// Changes the size of the virtual display that an Agent without a
    /// monitor shows, and remembers it for later sessions.
    pub fn set_headless_resolution(&self, resolution: meshrmm_protocol::HeadlessResolution) {
        self.send(meshrmm_protocol::SessionMessage::SetHeadlessResolution { resolution });
        if let Err(error) = crate::preferences::set_headless_resolution(resolution)
            && let Ok(mut state) = self.maintenance.lock()
        {
            state.error = Some(error.to_string());
        }
    }

    /// Whether the Agent is typing text from the clipboard.
    pub fn typing(&self) -> bool {
        self.maintenance_state().typing
    }

    /// Types the clipboard's text into the remote computer, or stops the
    /// typing while the Agent is at it.
    pub fn type_clipboard(&self, display_id: meshrmm_protocol::DisplayId) {
        if self.typing() {
            self.send(meshrmm_protocol::SessionMessage::StopTyping);
            return;
        }
        if self.technician_blocked()
            || !self.granted(&[
                SessionCapability::Control,
                SessionCapability::ClipboardToDevice,
            ])
        {
            return;
        }
        let result = (|| -> anyhow::Result<()> {
            let text = crate::clipboard::ClipboardSync::new(false)?.text()?;
            if let Some(message) =
                type_text_message(display_id, text).map_err(anyhow::Error::msg)?
            {
                self.set_input_enabled(true);
                self.send(message);
            }
            Ok(())
        })();
        if let Err(error) = result
            && let Ok(mut state) = self.maintenance.lock()
        {
            state.error = Some(format!("Type clipboard: {error}"));
        }
    }

    pub fn send_secure_attention(&self) {
        self.send(meshrmm_protocol::SessionMessage::SendSecureAttention);
    }

    /// Whether the agent can restart its computer, and whether Windows is in
    /// Safe Mode.
    pub fn power_state(&self) -> Option<bool> {
        self.maintenance_state().power
    }

    /// The agent's operating system, once it reports it. It decides what
    /// the viewer offers: Ctrl+Alt+Del and Safe Mode only on Windows, and
    /// Command for Command only on a Mac.
    pub fn device_platform(&self) -> Option<meshrmm_protocol::DevicePlatform> {
        self.maintenance_state().platform
    }

    /// Restarts the remote computer. The platform asks the technician first.
    pub fn restart(&self, safe_mode: bool) {
        if self.power_state().is_some() && self.granted(&[SessionCapability::Control]) {
            self.send(meshrmm_protocol::SessionMessage::Restart { safe_mode });
            if let Ok(mut restarting) = self.restarting.lock() {
                *restarting = Some(safe_mode);
            }
        }
    }

    /// The latest file transfer's progress or result.
    pub fn file_status(&self) -> String {
        self.files.status()
    }

    /// Lets the technician choose files and sends them to the device's
    /// Documents folder.
    pub fn pick_files(&self) {
        if self.granted(&[SessionCapability::FilesToDevice]) {
            self.files.pick();
        }
    }

    /// Asks the device for files.
    pub fn request_files(&self) {
        if self.granted(&[SessionCapability::FilesFromDevice]) {
            self.files.request_peer_pick();
        }
    }

    /// Sends files dropped on the window. A session that may send files but
    /// not control the device can't drop them on an app there, so they go to
    /// its Documents folder.
    pub fn drop_files(
        &self,
        paths: Vec<std::path::PathBuf>,
        destination: meshrmm_protocol::FileDestination,
    ) {
        let destination = if self.may_control() {
            destination
        } else {
            meshrmm_protocol::FileDestination::Documents
        };
        if self.granted(&[SessionCapability::FilesToDevice]) {
            self.files.send(paths, destination);
        }
    }

    /// Pastes the files copied on this computer into the device's focused
    /// app. False when there are none to paste, or the session may not.
    pub fn paste_files(&self, display_id: meshrmm_protocol::DisplayId) -> bool {
        self.may_control() && self.files.paste_files(display_id)
    }

    pub fn chat(&self) -> meshrmm_chat::ChatSession {
        self.chat.clone()
    }

    pub fn toolbox(&self) -> &crate::toolbox::Toolbox {
        &self.toolbox
    }

    pub fn stored_credentials(&self) -> &crate::stored_credentials::StoredCredentials {
        &self.stored_credentials
    }

    pub fn maintenance_state(&self) -> MaintenanceState {
        self.maintenance
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }
    /// What the window says about a desktop whose user has not accepted the
    /// session, now.
    pub fn desktop_approval_text(&self) -> Option<String> {
        self.maintenance
            .lock()
            .ok()?
            .desktop_approval
            .as_ref()?
            .text(std::time::Instant::now())
    }
    /// Whether another desktop's user is being asked, which picking the
    /// display that is shown takes back.
    pub fn desktop_approval_waiting(&self) -> bool {
        self.maintenance.lock().is_ok_and(|state| {
            state
                .desktop_approval
                .as_ref()
                .is_some_and(crate::desktop_approval::Notice::waiting)
        })
    }
    pub fn take_maintenance_error(&self) -> Option<String> {
        self.maintenance
            .lock()
            .ok()
            .and_then(|mut s| s.error.take())
    }
    /// Whether the device can black out its screens. Linux display servers
    /// let no window cover everything else.
    pub fn blackout_available(&self) -> bool {
        self.may_control()
            && self.maintenance_state().available
            && self.device_platform() != Some(meshrmm_protocol::DevicePlatform::Linux)
    }
    pub fn toggle_blackout(&self) {
        let state = self.maintenance_state();
        if self.blackout_available() {
            self.send(meshrmm_protocol::SessionMessage::SetBlackout {
                enabled: !state.blacked_out,
            });
        }
    }
    /// Whether the session can block the device user's input now.
    pub fn agent_input_available(&self) -> bool {
        let state = self.maintenance_state();
        self.may_control() && state.available && !state.blacked_out
    }
    pub fn toggle_agent_input(&self) {
        let state = self.maintenance_state();
        if self.agent_input_available() {
            self.send(meshrmm_protocol::SessionMessage::SetAgentInputBlocked {
                blocked: !state.agent_input_blocked,
            });
        }
    }
    pub fn agent_blocked(&self) -> bool {
        self.maintenance_state().agent_input_blocked
    }

    /// Whether the session only views the device, by the technician's own
    /// choice or because it may do no more.
    pub fn technician_blocked(&self) -> bool {
        !self.may_control()
            || self
                .technician_blocked
                .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn disconnect_confirmation(&self) -> bool {
        crate::preferences::disconnect_confirmation()
    }

    pub fn toggle_disconnect_confirmation(&self) {
        if let Err(error) = crate::preferences::toggle_disconnect_confirmation()
            && let Ok(mut state) = self.maintenance.lock()
        {
            state.error = Some(error.to_string());
        }
    }

    #[cfg(target_os = "macos")]
    pub fn command_as_control(&self) -> bool {
        crate::preferences::command_as_control()
    }

    #[cfg(target_os = "macos")]
    pub fn toggle_command_as_control(&self) {
        if let Err(error) = crate::preferences::toggle_command_as_control()
            && let Ok(mut state) = self.maintenance.lock()
        {
            state.error = Some(error.to_string());
        }
    }

    pub fn shortcut_key(
        &self,
        shortcut: crate::shortcuts::ViewerShortcut,
    ) -> crate::shortcuts::ShortcutKey {
        crate::preferences::shortcut_key(shortcut)
    }

    pub fn set_shortcut_key(
        &self,
        shortcut: crate::shortcuts::ViewerShortcut,
        key: crate::shortcuts::ShortcutKey,
    ) {
        if let Err(error) = crate::preferences::set_shortcut_key(shortcut, key)
            && let Ok(mut state) = self.maintenance.lock()
        {
            state.error = Some(error.to_string());
        }
    }

    #[cfg(windows)]
    pub fn send_windows_shortcuts(&self) -> bool {
        crate::preferences::send_windows_shortcuts()
    }

    #[cfg(windows)]
    pub fn toggle_send_windows_shortcuts(&self) {
        if let Err(error) = crate::preferences::toggle_send_windows_shortcuts()
            && let Ok(mut state) = self.maintenance.lock()
        {
            state.error = Some(error.to_string());
        }
    }

    pub fn clipboard_sync(&self) -> bool {
        crate::preferences::clipboard_sync()
    }

    /// The clipboard setting's label, which says when it works one way only,
    /// or not at all, and whether it can be changed.
    pub fn clipboard_sync_label(&self) -> (&'static str, bool) {
        let grant = self.grant();
        match (grant.clipboard_to_device, grant.clipboard_from_device) {
            (true, true) => ("Sync clipboard", true),
            (true, false) => ("Sync clipboard (to the device only)", true),
            (false, true) => ("Sync clipboard (from the device only)", true),
            (false, false) => ("Sync clipboard (not allowed by your role)", false),
        }
    }

    pub fn toggle_clipboard_sync(&self) {
        if let Err(error) = crate::preferences::toggle_clipboard_sync()
            && let Ok(mut state) = self.maintenance.lock()
        {
            state.error = Some(error.to_string());
        }
    }

    /// Starts from the company default; changeable for this session only
    /// when the company allows it.
    pub fn clear_clipboard_on_close(&self) -> bool {
        self.clear_clipboard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .enabled()
    }

    pub fn allow_clear_clipboard_override(&self) -> bool {
        self.clear_clipboard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .policy
            .allow_override
    }

    pub fn toggle_clear_clipboard_on_close(&self) {
        let toggled = self
            .clear_clipboard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .toggle();
        if let Some(enabled) = toggled {
            self.send(meshrmm_protocol::SessionMessage::SetClearClipboardOnClose { enabled });
        }
    }

    /// Chosen per remote session; every new session starts with No action.
    pub fn session_close_action(&self) -> meshrmm_protocol::SessionCloseAction {
        *self
            .session_close_action
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_session_close_action(&self, action: meshrmm_protocol::SessionCloseAction) {
        *self
            .session_close_action
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = action;
        self.send(meshrmm_protocol::SessionMessage::SetSessionCloseAction { action });
    }

    pub fn prevent_idle_lock(&self) -> bool {
        self.idle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .enabled()
    }

    pub fn allow_idle_override(&self) -> bool {
        self.idle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .policy
            .allow_override
    }

    pub fn toggle_prevent_idle_lock(&self) {
        let toggled = self.idle.lock().unwrap_or_else(|e| e.into_inner()).toggle();
        if let Some(enabled) = toggled {
            self.send(meshrmm_protocol::SessionMessage::SetPreventIdleLock { enabled });
        }
    }

    fn idle_disconnect(&self) -> std::sync::MutexGuard<'_, crate::idle_disconnect::IdleDisconnect> {
        self.idle_disconnect
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Restarts the idle time before the session is disconnected. The window
    /// calls it for a person's action that sends nothing, or nothing that
    /// [`crate::idle_disconnect::is_activity`] counts: a toolbar click, a
    /// menu or settings choice, a viewer shortcut key, dropping or pasting
    /// files.
    pub fn note_activity(&self) {
        self.idle_disconnect()
            .note_activity(std::time::Instant::now());
    }

    /// How long this session may be idle before it is disconnected, in
    /// minutes; `None` never disconnects.
    pub fn idle_disconnect_minutes(&self) -> Option<u32> {
        self.idle_disconnect().minutes()
    }

    pub fn allow_idle_disconnect_override(&self) -> bool {
        self.idle_disconnect().allow_override()
    }

    /// Chosen per remote session; every new session starts with the company
    /// default. Ignored when the company does not allow a choice.
    pub fn set_idle_disconnect_minutes(&self, minutes: Option<u32>) {
        self.idle_disconnect()
            .choose(minutes, std::time::Instant::now());
    }

    /// Whether the session is with a Quick Support computer, which offers no
    /// restart, stored credentials or toolbox.
    pub fn support_session(&self) -> bool {
        self.support_session
    }

    pub fn display_border(&self) -> bool {
        self.display_border
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unwrap_or(true)
    }

    /// Whether the device can draw a border around the viewed monitor that
    /// the capture leaves out. Linux display servers can't.
    pub fn display_border_available(&self) -> bool {
        self.device_platform() != Some(meshrmm_protocol::DevicePlatform::Linux)
    }

    pub fn toggle_display_border(&self) {
        if !self.display_border_available() {
            return;
        }
        let enabled = {
            let mut choice = self
                .display_border
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let enabled = !choice.unwrap_or(true);
            *choice = Some(enabled);
            enabled
        };
        self.send(meshrmm_protocol::SessionMessage::SetDisplayBorder { enabled });
    }

    pub fn wallpaper_hidden(&self) -> bool {
        self.wallpaper_hidden
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn toggle_wallpaper(&self) {
        let hidden = !self
            .wallpaper_hidden
            .fetch_xor(true, std::sync::atomic::Ordering::SeqCst);
        self.send(meshrmm_protocol::SessionMessage::SetWallpaperHidden { hidden });
    }

    pub fn show_remote_cursor(&self) -> bool {
        !self
            .remote_cursor_hidden
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn toggle_remote_cursor(&self) {
        let was_hidden = self
            .remote_cursor_hidden
            .fetch_xor(true, std::sync::atomic::Ordering::SeqCst);
        self.send(meshrmm_protocol::SessionMessage::SetCursorCapture {
            enabled: was_hidden,
        });
    }

    pub fn effective_cursor_shape(
        &self,
        shape: meshrmm_protocol::CursorShape,
    ) -> meshrmm_protocol::CursorShape {
        if self.technician_blocked() {
            meshrmm_protocol::CursorShape::Default
        } else {
            shape
        }
    }

    /// Call after releasing held keys/buttons, before changing the gate.
    pub fn set_technician_blocked(&self, blocked: bool) {
        self.technician_blocked
            .store(blocked, std::sync::atomic::Ordering::SeqCst);
        if blocked {
            (self.set_input_enabled)(false);
        }
    }

    pub fn set_input_enabled(&self, enabled: bool) {
        (self.set_input_enabled)(enabled && !self.chat.visible() && !self.technician_blocked());
    }

    pub fn video_quality(&self) -> meshrmm_protocol::VideoQuality {
        self.quality.lock().map_or_else(
            |_| meshrmm_protocol::VideoQuality::default(),
            |quality| *quality,
        )
    }

    /// Asks the device for `preset`, keeping the bandwidth limit.
    pub fn set_quality_preset(&self, preset: meshrmm_protocol::QualityPreset) {
        let quality = meshrmm_protocol::VideoQuality {
            preset,
            ..self.video_quality()
        };
        self.send(meshrmm_protocol::SessionMessage::SetQuality { quality });
    }

    /// Asks the device to keep video under `limit`, keeping the preset.
    pub fn set_bandwidth_limit(&self, limit: Option<u32>) {
        let quality = meshrmm_protocol::VideoQuality {
            bandwidth_limit_bits_per_second: limit,
            ..self.video_quality()
        };
        self.send(meshrmm_protocol::SessionMessage::SetQuality { quality });
    }

    pub fn chroma_mode(&self) -> meshrmm_protocol::ChromaMode {
        self.chroma.lock().map_or_else(
            |_| meshrmm_protocol::ChromaMode::default(),
            |chroma| *chroma,
        )
    }

    #[cfg(windows)]
    pub fn supports_chroma(&self, chroma: meshrmm_protocol::ChromaMode) -> bool {
        self.profiles.iter().any(|profile| profile.chroma == chroma)
    }
}

#[cfg(windows)]
pub use windows::{
    Presenter, attach_parent_console, close_launch_status, confirm, enable_dpi_awareness,
    monotonic_timestamp_us, show_fatal_error, show_launch_status, show_notice,
    supported_video_profiles,
};

#[cfg(target_os = "macos")]
pub use macos::{
    Presenter, confirm, install, install_if_needed, is_install_invocation, launch_installed,
    monotonic_timestamp_us, refresh_open_controls, run_application, show_launch_status,
    show_notice, supported_video_profiles,
};

#[cfg(target_os = "linux")]
pub use linux::{
    Presenter, claim_instance, confirm, install, install_if_needed, is_install_invocation,
    is_uninstall_invocation, monotonic_timestamp_us, refresh_open_controls, register,
    run_application, show_launch_status, show_notice, supported_video_profiles, uninstall,
};

/// Windows pumps its window's messages every few milliseconds, which shows
/// any change.
#[cfg(windows)]
pub fn refresh_open_controls() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_preference_enables_audio_only_while_unmuted() {
        use meshrmm_protocol::{AudioFormat, SessionMessage};
        assert_eq!(
            audio_preference(true),
            SessionMessage::SetAudio {
                enabled: false,
                formats: vec![AudioFormat::Opus, AudioFormat::Pcm16],
            }
        );
        assert!(matches!(
            audio_preference(false),
            SessionMessage::SetAudio { enabled: true, .. }
        ));
        // Sessions start muted unless the saved preference says otherwise,
        // and tests never read the user's preference file.
        assert!(crate::transport::ViewerResumeState::default().audio_muted());
        assert!(!crate::transport::ViewerResumeState::with_audio_muted(false).audio_muted());
    }

    #[test]
    fn clipboard_text_over_the_typing_maximum_is_not_sent() {
        use meshrmm_protocol::{DisplayId, MAX_TYPED_TEXT_CHARS, RemoteInput, SessionMessage};
        let longest = "é".repeat(MAX_TYPED_TEXT_CHARS);
        assert_eq!(
            type_text_message(DisplayId(3), longest.clone()),
            Ok(Some(SessionMessage::Input(RemoteInput::TypeText {
                display_id: DisplayId(3),
                text: longest,
            })))
        );
        assert_eq!(
            type_text_message(DisplayId(3), "a".repeat(MAX_TYPED_TEXT_CHARS + 1)),
            Err(
                "Clipboard text cannot be typed: the text has 5001 characters, and at most \
                 5000 can be typed"
                    .into()
            )
        );
        assert_eq!(type_text_message(DisplayId(3), String::new()), Ok(None));
    }
}
