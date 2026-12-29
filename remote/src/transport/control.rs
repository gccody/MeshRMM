//! The control channel: queues the viewer's input and session messages for
//! the device, and applies the display configuration and session state the
//! device sends back.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use meshrmm_protocol::{
    CONTROL_CHANNEL_LABEL, ChromaMode, Codec, CursorShape, Display, DisplayId, FileDestination,
    FileMessage, SessionMessage, VideoFormat, VideoProfile, VideoStreamId,
};
use meshrmm_session_transport::ServiceChannel;
use tokio::sync::{Notify, mpsc};

use super::keyframe::KeyframeRequests;
use super::services::ServiceInbox;
use super::{ActivePresenter, ViewerResumeState};
use crate::debug::DebugInfo;
use crate::platform::{ControlSink, ControlSinkParts, Presenter, monotonic_timestamp_us};
use crate::reconnect::{ReconnectPhase, ReconnectReason, ReconnectStatus};

const POINTER_FLUSH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(8);

/// Mouse-move events can arrive substantially faster than the network can
/// usefully deliver them. Keep only the newest unsent position so transient
/// congestion cannot put keyboard and button events behind an unbounded trail
/// of stale pointer positions on the reliable control stream.
#[derive(Clone)]
pub(super) struct ViewerControlQueue {
    pub(super) recording: crate::recording::Recorder,
    /// This connection's number in the recording, which its frames go in
    /// with.
    pub(super) recording_connection: u64,
    pub(super) maintenance: Arc<Mutex<crate::platform::MaintenanceState>>,
    pub(super) credentials: Arc<Mutex<meshrmm_protocol::CredentialState>>,
    pub(super) files: meshrmm_file_transfer::TransferSession,
    pub(super) chat: meshrmm_chat::ChatSession,
    outgoing: mpsc::UnboundedSender<SessionMessage>,
    pub(super) service_senders: Arc<Mutex<HashMap<&'static str, mpsc::Sender<SessionMessage>>>>,
    input: Arc<Mutex<ViewerInputState>>,
    pointer_changed: Arc<Notify>,
    keyframes: Arc<Mutex<KeyframeRequests>>,
    /// Whether this connection's video is up and how many streams it had,
    /// for telling the device whether to pause it.
    pub(super) video: Arc<tokio::sync::watch::Sender<crate::video_pause::ConnectionVideo>>,
    /// The device was last told to pause the video.
    pub(super) video_paused: Arc<AtomicBool>,
    pub(super) resume_state: ViewerResumeState,
}

struct ViewerInputState {
    enabled: bool,
    pending_pointer: Option<SessionMessage>,
    /// The keys sent down and not yet up, modifiers aside.
    held_keys: Vec<(u16, bool)>,
}

/// Asks the device for a keyframe of `stream_id` unless one was just asked
/// for: every request the viewer makes comes through here.
fn request_keyframe(
    keyframes: &Mutex<KeyframeRequests>,
    outgoing: &mpsc::UnboundedSender<SessionMessage>,
    stream_id: VideoStreamId,
    now_us: u64,
) {
    let due = keyframes
        .lock()
        .is_ok_and(|mut requests| requests.request(stream_id, now_us));
    if due {
        send_keyframe_request(outgoing, stream_id);
    } else {
        tracing::trace!(
            stream_id = stream_id.0,
            "a keyframe was asked for recently; waiting for it"
        );
    }
}

fn send_keyframe_request(
    outgoing: &mpsc::UnboundedSender<SessionMessage>,
    stream_id: VideoStreamId,
) {
    tracing::info!(stream_id = stream_id.0, "requesting a video keyframe");
    let _ = outgoing.send(SessionMessage::RequestKeyframe { stream_id });
}

/// Copied files follow the clipboard setting, and go to the device only when
/// the session may send it both files and the clipboard. The Agent sends none
/// the session may not have.
fn clipboard_files_switch(
    resume_state: ViewerResumeState,
) -> meshrmm_file_transfer::ClipboardSwitch {
    Arc::new(move |direction| {
        let copied = FileMessage::Begin {
            id: 0,
            destination: FileDestination::Clipboard,
        };
        crate::preferences::clipboard_sync()
            && resume_state.grant().check(copied.needs(direction)).is_ok()
    })
}

impl ViewerControlQueue {
    pub(super) fn new(
        outgoing: mpsc::UnboundedSender<SessionMessage>,
        resume_state: ViewerResumeState,
    ) -> Self {
        *resume_state
            .recording_outgoing
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(outgoing.clone());
        let keyframes: Arc<Mutex<KeyframeRequests>> = Default::default();
        let recording_connection = {
            // A recording that fell behind asks for its keyframe through the
            // same limiter, on the newest connection. A weak sender, so the
            // recorder never keeps a closed connection's queue open.
            let keyframes = Arc::clone(&keyframes);
            let outgoing = outgoing.downgrade();
            resume_state.recording.connect(move |stream_id| {
                if let Some(outgoing) = outgoing.upgrade() {
                    request_keyframe(&keyframes, &outgoing, stream_id, monotonic_timestamp_us());
                }
            })
        };
        Self {
            recording: resume_state.recording.clone(),
            recording_connection,
            maintenance: Arc::new(Mutex::new(crate::platform::MaintenanceState::default())),
            credentials: Arc::new(Mutex::new(Default::default())),
            files: meshrmm_file_transfer::TransferSession::viewer(clipboard_files_switch(
                resume_state.clone(),
            )),
            chat: meshrmm_chat::ChatSession::default(),
            outgoing,
            service_senders: Arc::new(Mutex::new(HashMap::new())),
            input: Arc::new(Mutex::new(ViewerInputState {
                enabled: false,
                pending_pointer: None,
                held_keys: Vec::new(),
            })),
            pointer_changed: Arc::new(Notify::new()),
            keyframes,
            video: Arc::new(tokio::sync::watch::Sender::new(Default::default())),
            video_paused: Arc::new(AtomicBool::new(false)),
            resume_state,
        }
    }

    /// Tells the device whether to pause the video for as long as this
    /// connection lasts; see [`crate::video_pause::tell_device`].
    pub(super) fn tell_device_of_pauses(&self) -> tokio::task::JoinHandle<()> {
        let queue = self.clone();
        tokio::spawn(crate::video_pause::tell_device(
            self.resume_state.video_pause.watch(),
            self.video.subscribe(),
            Arc::clone(&self.video_paused),
            move |paused| {
                if paused && let Ok(mut requests) = queue.keyframes.lock() {
                    // A keyframe asked for before the pause is not coming.
                    *requests = KeyframeRequests::default();
                }
                queue.send(SessionMessage::SetVideoPaused { paused });
            },
        ))
    }

    /// Notes whether the window shows this connection's stream yet.
    pub(super) fn set_video_presented(&self, presented: bool) {
        self.video.send_if_modified(|video| {
            let changed = video.presented != presented;
            video.presented = presented;
            changed
        });
    }

    pub(super) fn send(&self, message: SessionMessage) {
        // The Agent would refuse it. The window says why it offers nothing
        // that sends one; settings sent on connecting are simply left out.
        if self
            .resume_state
            .grant()
            .check(message.viewer_needs())
            .is_err()
        {
            return;
        }
        if let SessionMessage::RequestKeyframe { stream_id } = message {
            self.request_keyframe(stream_id, monotonic_timestamp_us());
            return;
        }
        if let SessionMessage::SelectDisplay { display_id } = &message
            && let Ok(mut display) = self.resume_state.display.lock()
            && display.current != Some(*display_id)
        {
            display.current = Some(*display_id);
            display.pending = Some(*display_id);
        }
        let is_input = matches!(&message, SessionMessage::Input(_));
        let Ok(mut input) = self.input.lock() else {
            return;
        };
        if is_input
            && (!input.enabled || self.resume_state.technician_blocked.load(Ordering::SeqCst))
        {
            return;
        }
        if let SessionMessage::Input(meshrmm_protocol::RemoteInput::Key {
            scan_code,
            extended,
            pressed,
            ..
        }) = message
            && !meshrmm_protocol::is_modifier(scan_code, extended)
        {
            input
                .held_keys
                .retain(|held| *held != (scan_code, extended));
            if pressed {
                input.held_keys.push((scan_code, extended));
            }
        }
        if matches!(
            &message,
            SessionMessage::Input(meshrmm_protocol::RemoteInput::PointerMove { .. })
        ) {
            input.pending_pointer = Some(message);
            drop(input);
            self.pointer_changed.notify_one();
            return;
        }

        let pending_pointer = if matches!(
            &message,
            SessionMessage::Input(
                meshrmm_protocol::RemoteInput::PointerButtonAt { .. }
                    | meshrmm_protocol::RemoteInput::WheelAt { .. }
            )
        ) {
            // The positioned action supersedes any older unsent motion.
            input.pending_pointer.take();
            None
        } else {
            // Preserve pointer-before-action ordering for legacy/non-positioned
            // messages while still coalescing ordinary motion.
            input.pending_pointer.take()
        };
        drop(input);
        if let Some(pending_pointer) = pending_pointer {
            let _ = self.outgoing.send(pending_pointer);
        }
        if let Some(label) = meshrmm_session_transport::service_label(&message)
            && let Some(sender) = self
                .service_senders
                .lock()
                .ok()
                .and_then(|map| map.get(label).cloned())
        {
            if sender.try_send(message).is_err() {
                tracing::warn!(label, "viewer service queue full or closed");
            }
        } else {
            let _ = self.outgoing.send(message);
        }
    }

    fn request_keyframe(&self, stream_id: VideoStreamId, now_us: u64) {
        request_keyframe(&self.keyframes, &self.outgoing, stream_id, now_us);
    }

    /// Sends a keyframe request that had to wait, or one that went
    /// unanswered, once it is due.
    pub(super) fn poll_keyframe_request(&self, now_us: u64) {
        // A paused device sends no keyframe; the stream that resumes it
        // starts with one, and its new stream ID starts the requests over.
        if self.video_paused.load(Ordering::Acquire) {
            return;
        }
        let due = self
            .keyframes
            .lock()
            .ok()
            .and_then(|mut requests| requests.poll(now_us));
        if let Some(stream_id) = due {
            self.send_keyframe_request(stream_id);
        }
    }

    /// A keyframe of `stream_id` arrived, which answers its requests.
    pub(super) fn keyframe_arrived(&self, stream_id: VideoStreamId) {
        if let Ok(mut requests) = self.keyframes.lock() {
            requests.keyframe_arrived(stream_id);
        }
    }

    fn send_keyframe_request(&self, stream_id: VideoStreamId) {
        send_keyframe_request(&self.outgoing, stream_id);
    }

    /// What the viewer window and its presenter send through. Only the
    /// sink's messages can count as the technician's activity; what the
    /// transport sends itself through this queue never does.
    fn control_sink(&self, profiles: &Arc<Vec<VideoProfile>>) -> ControlSink {
        #[cfg(not(windows))]
        let _ = profiles;
        let message_queue = self.clone();
        let input_gate = self.clone();
        let resume_state = &self.resume_state;
        ControlSink::new(ControlSinkParts {
            grant: Arc::clone(&resume_state.grant),
            idle: Arc::clone(&resume_state.idle),
            idle_disconnect: Arc::clone(&resume_state.idle_disconnect),
            clear_clipboard: Arc::clone(&resume_state.clear_clipboard),
            display_border: Arc::clone(&resume_state.display_border),
            support_session: resume_state.support_session.load(Ordering::SeqCst),
            files: self.files.clone(),
            chat: self.chat.clone(),
            audio: resume_state.audio.clone(),
            recording: self.recording.clone(),
            send: Arc::new(move |message| message_queue.send(message)),
            set_input_enabled: Arc::new(move |enabled| input_gate.set_input_enabled(enabled)),
            maintenance: Arc::clone(&self.maintenance),
            credentials: Arc::clone(&self.credentials),
            technician_blocked: Arc::clone(&resume_state.technician_blocked),
            wallpaper_hidden: Arc::clone(&resume_state.wallpaper_hidden),
            remote_cursor_hidden: Arc::clone(&resume_state.remote_cursor_hidden),
            session_close_action: Arc::clone(&resume_state.session_close_action),
            restarting: Arc::clone(&resume_state.restarting),
            toolbox: resume_state.toolbox.clone(),
            stored_credentials: resume_state.stored_credentials.clone(),
            quality: Arc::clone(&resume_state.quality),
            chroma: Arc::clone(&resume_state.chroma),
            video_pause: resume_state.video_pause.clone(),
            #[cfg(windows)]
            profiles: Arc::clone(profiles),
        })
    }

    fn flush_pointer(&self) {
        let pending = self.input.lock().ok().and_then(|mut input| {
            input
                .enabled
                .then(|| input.pending_pointer.take())
                .flatten()
        });
        if let Some(message) = pending {
            let _ = self.outgoing.send(message);
        }
    }

    fn set_input_enabled(&self, enabled: bool) {
        if let Ok(mut input) = self.input.lock() {
            input.enabled = enabled;
            if !enabled {
                input.pending_pointer = None;
                input.held_keys.clear();
            }
        }
    }

    /// Says that keys are still down on the device, if any are and input
    /// goes there.
    fn tell_keys_held(&self) {
        let held = self
            .input
            .lock()
            .is_ok_and(|input| input.enabled && !input.held_keys.is_empty());
        if held && !self.resume_state.technician_blocked.load(Ordering::SeqCst) {
            let _ = self.outgoing.send(SessionMessage::KeysHeld);
        }
    }
}

/// Tells the device again and again that keys are held, for as long as any
/// are: a Linux device lets them go when it stops hearing it.
pub(super) async fn tell_device_of_held_keys(queue: ViewerControlQueue) {
    let mut interval = tokio::time::interval(meshrmm_protocol::KEYS_HELD_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        queue.tell_keys_held();
    }
}

pub(super) async fn flush_pointer_motion(queue: ViewerControlQueue) {
    loop {
        queue.pointer_changed.notified().await;
        tokio::time::sleep(POINTER_FLUSH_INTERVAL).await;
        queue.flush_pointer();
    }
}

pub(super) fn install_control_handler(
    channel: ServiceChannel,
    presenter: Arc<Mutex<Option<ActivePresenter>>>,
    viewer_control: ViewerControlQueue,
    remote_text: ServiceInbox,
    presentation_failure: mpsc::UnboundedSender<String>,
    debug: DebugInfo,
    shutting_down: Arc<AtomicBool>,
) {
    install_close_handler(
        &channel,
        Arc::clone(&viewer_control.maintenance),
        presentation_failure.clone(),
        debug.clone(),
        shutting_down,
    );
    let handler = ControlHandler {
        presenter,
        viewer_control,
        remote_text,
        presentation_failure,
        debug,
        cursor_shape: Arc::new(Mutex::new(CursorShape::Default)),
        pointer_display: Arc::new(Mutex::new(None)),
        catalog: Arc::new(Mutex::new(None)),
        capabilities_sent: Arc::new(AtomicBool::new(false)),
        supported_profiles: Arc::new(OnceLock::new()),
        configurations_seen: Arc::new(AtomicU64::new(0)),
        switching_since: Arc::new(Mutex::new(None)),
    };
    channel.on_message(Box::new(move |message| {
        let handler = handler.clone();
        Box::pin(async move { handler.handle(&message.data).await })
    }));
}

fn install_close_handler(
    channel: &ServiceChannel,
    maintenance: Arc<Mutex<crate::platform::MaintenanceState>>,
    presentation_failure: mpsc::UnboundedSender<String>,
    debug: DebugInfo,
    shutting_down: Arc<AtomicBool>,
) {
    let closing = channel.notifier();
    channel.on_close(Box::new(move || {
        closing.notify_waiters();
        // The device takes back what it asks a desktop's user.
        if let Ok(mut state) = maintenance.lock() {
            state.desktop_approval = None;
        }
        let presentation_failure = presentation_failure.clone();
        let debug = debug.clone();
        let shutting_down = Arc::clone(&shutting_down);
        Box::pin(async move {
            debug.set_data_channel(CONTROL_CHANNEL_LABEL, "closed");
            if shutting_down.load(Ordering::Acquire) {
                tracing::info!("viewer control data channel closed during viewer shutdown");
                return;
            }
            tracing::warn!("viewer control data channel closed while video was active");
            let _ = presentation_failure
                .send("remote input/control channel closed while video was still active".into());
        })
    }));
}

/// Applies the messages the device sends on the control channel. The state
/// lasts for one control channel.
#[derive(Clone)]
struct ControlHandler {
    presenter: Arc<Mutex<Option<ActivePresenter>>>,
    viewer_control: ViewerControlQueue,
    remote_text: ServiceInbox,
    presentation_failure: mpsc::UnboundedSender<String>,
    debug: DebugInfo,
    cursor_shape: Arc<Mutex<CursorShape>>,
    pointer_display: Arc<Mutex<Option<DisplayId>>>,
    /// The displays the device offered since its last configuration, for
    /// a presenter that configuration starts.
    catalog: Arc<Mutex<Option<Vec<Display>>>>,
    capabilities_sent: Arc<AtomicBool>,
    supported_profiles: Arc<OnceLock<Arc<Vec<VideoProfile>>>>,
    configurations_seen: Arc<AtomicU64>,
    /// When the console moved to another session, while the window shows
    /// that video waits for it.
    switching_since: Arc<Mutex<Option<Instant>>>,
}

// Some virtual monitors on Windows report a successful but empty name.
// Use the same numbering as the toolbar, local to the desktop session.
fn configured_display(displays: &[Display], id: DisplayId) -> Option<Display> {
    let index = displays.iter().position(|display| display.id == id)?;
    let mut active = displays[index].clone();
    if active.name.trim().is_empty() {
        let number = displays[..index]
            .iter()
            .filter(|display| display.session == active.session)
            .count();
        active.name = active.selection_label(number);
    }
    Some(active)
}

/// A display configuration from the device, with the display it shows.
struct Configuration {
    sequence: u64,
    displays: Vec<Display>,
    active_display: Display,
    stream_id: VideoStreamId,
    format: VideoFormat,
}

impl ViewerResumeState {
    /// Configuration 1 always negotiates capabilities and returns before a
    /// window opens. Restore once on the settled configuration (#2). Later
    /// ones acknowledge a switch or recover from a rejected selection.
    fn resumed_display(
        &self,
        sequence: u64,
        active: &Display,
        displays: &[Display],
    ) -> Option<DisplayId> {
        use meshrmm_protocol::DesktopSession;
        if sequence == 1 {
            return None;
        }
        let mut display = self.display.lock().ok()?;
        if sequence == 2 {
            // Within the same session keep its desktop. Across sessions
            // restore only a monitor of the console we are already viewing.
            let target = match display.current {
                Some(id) => displays.iter().find(|d| d.id == id),
                None if active.session == DesktopSession::Console => displays.iter().find(|d| {
                    Some(d.id) == display.monitor && d.session == DesktopSession::Console
                }),
                None => None,
            };
            if let Some(target) = target
                && target.id != active.id
            {
                return Some(target.id);
            }
        }
        if display.pending.take() == Some(active.id) && active.session == DesktopSession::Console {
            display.monitor = Some(active.id);
        }
        display.current = Some(active.id);
        None
    }
}

impl ControlHandler {
    async fn handle(&self, data: &[u8]) {
        let received_at_us = monotonic_timestamp_us();
        match SessionMessage::decode(data) {
            Ok(SessionMessage::DisplayConfiguration {
                displays,
                active_display_id,
                stream_id,
                format,
            }) => {
                self.apply_display_configuration(displays, active_display_id, stream_id, format)
                    .await
            }
            Ok(SessionMessage::CredentialState(state)) => {
                if let Ok(mut current) = self.viewer_control.credentials.lock() {
                    *current = state;
                }
                self.refresh_controls();
            }
            Ok(SessionMessage::MaintenanceError { reason }) => {
                // A failed restart leaves the computer running.
                if let Ok(mut restarting) = self.viewer_control.resume_state.restarting.lock() {
                    restarting.take();
                }
                if let Ok(mut state) = self.viewer_control.maintenance.lock() {
                    state.error = Some(reason);
                }
                self.refresh_controls();
            }
            // Not a failure, so not the maintenance error the windows alert
            // with: the window shows it over the video until it is over.
            Ok(SessionMessage::Switching {
                reason: Some(reason),
            }) => {
                tracing::info!(reason, "the device's console moves to another session");
                self.show_switching(reason);
            }
            Ok(SessionMessage::Switching { reason: None }) => {
                tracing::info!("the device's console moved to another session");
                self.end_switching();
            }
            Ok(SessionMessage::MaintenanceState {
                agent_input_blocked,
                blacked_out,
            }) => {
                if let Ok(mut state) = self.viewer_control.maintenance.lock() {
                    *state = crate::platform::MaintenanceState {
                        available: true,
                        agent_input_blocked,
                        blacked_out,
                        error: None,
                        power: state.power,
                        platform: state.platform,
                        typing: state.typing,
                        desktop_approval: state.desktop_approval.take(),
                    };
                }
            }
            Ok(SessionMessage::Typing { active }) => {
                if let Ok(mut state) = self.viewer_control.maintenance.lock() {
                    state.typing = active;
                }
                self.refresh_controls();
            }
            Ok(SessionMessage::DesktopApproval(approval)) => {
                tracing::info!(?approval, "a desktop's user is asked to accept the session");
                if let Ok(mut state) = self.viewer_control.maintenance.lock() {
                    state.desktop_approval =
                        crate::desktop_approval::Notice::new(approval, Instant::now());
                }
                self.refresh_controls();
            }
            Ok(SessionMessage::DeviceState {
                platform,
                safe_mode,
            }) => {
                if let Ok(mut state) = self.viewer_control.maintenance.lock() {
                    state.power = Some(safe_mode);
                    state.platform = Some(platform);
                }
                self.refresh_controls();
            }
            Ok(SessionMessage::ClockSync(reply)) => {
                self.debug.latency.clock_reply(reply, received_at_us);
            }
            Ok(SessionMessage::Stop { reason }) => tracing::info!(reason, "Agent stopped stream"),
            Ok(SessionMessage::DisplayCatalog { displays }) => {
                tracing::info!(
                    displays = displays.len(),
                    "the device offers other displays; the stream goes on"
                );
                if let Ok(mut current) = self.catalog.lock() {
                    *current = Some(displays.clone());
                }
                if let Ok(guard) = self.presenter.lock()
                    && let Some(active) = guard.as_ref()
                {
                    active.presenter.set_displays(displays);
                }
            }
            Ok(SessionMessage::AgentPointerDisplay { display_id }) => {
                if let Ok(mut current) = self.pointer_display.lock() {
                    *current = display_id;
                }
                if let Ok(guard) = self.presenter.lock()
                    && let Some(active) = guard.as_ref()
                {
                    active.presenter.set_agent_pointer_display(display_id);
                }
            }
            Ok(SessionMessage::CursorShape { shape }) => {
                if let Ok(mut current) = self.cursor_shape.lock() {
                    *current = shape;
                }
                if let Ok(guard) = self.presenter.lock()
                    && let Some(active) = guard.as_ref()
                {
                    active.presenter.set_cursor_shape(shape);
                }
            }
            Ok(
                message @ (SessionMessage::FileTransfer(_)
                | SessionMessage::Clipboard { .. }
                | SessionMessage::ClipboardChunk { .. }
                | SessionMessage::Chat { .. }
                | SessionMessage::ChatAvailable),
            ) => {
                self.remote_text.send(message);
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(error = %error, "discarding invalid control message"),
        }
    }

    /// Shows that video waits for the session that took the console, and
    /// why. A new reason replaces the last but keeps counting from the first.
    fn show_switching(&self, reason: String) {
        let since = {
            let Ok(mut since) = self.switching_since.lock() else {
                return;
            };
            *since.get_or_insert_with(Instant::now)
        };
        if let Ok(guard) = self.presenter.lock()
            && let Some(active) = guard.as_ref()
        {
            active.presenter.set_reconnect_status(Some(ReconnectStatus {
                reason: ReconnectReason::SwitchingSession {
                    reason: reason.into(),
                },
                since,
                phase: ReconnectPhase::Attempting,
            }));
        }
    }

    /// Hides what [`Self::show_switching`] showed. The window this handler
    /// reaches never shows a reconnect: a failed connection takes it away
    /// first, so this hides nothing else.
    fn end_switching(&self) {
        let switching = self
            .switching_since
            .lock()
            .ok()
            .and_then(|mut since| since.take());
        if switching.is_some()
            && let Ok(guard) = self.presenter.lock()
            && let Some(active) = guard.as_ref()
        {
            active.presenter.set_reconnect_status(None);
        }
    }

    fn refresh_controls(&self) {
        if let Ok(guard) = self.presenter.lock()
            && let Some(active) = guard.as_ref()
        {
            active.presenter.refresh_controls();
        }
    }

    async fn apply_display_configuration(
        &self,
        displays: Vec<Display>,
        active_display_id: DisplayId,
        stream_id: VideoStreamId,
        format: VideoFormat,
    ) {
        // A new stream is the new session's video, whichever of it and the
        // Agent's word that the switch is over comes first.
        self.end_switching();
        // The configuration's displays are the device's latest; a catalog
        // that follows it replaces them again.
        if let Ok(mut catalog) = self.catalog.lock() {
            catalog.take();
        }
        let configuration_sequence = self.configurations_seen.fetch_add(1, Ordering::AcqRel) + 1;
        // Each new stream is told whether to pause again.
        self.viewer_control
            .video
            .send_modify(|video| video.streams += 1);
        let previous = self.presenter.lock().ok().and_then(|guard| {
            guard
                .as_ref()
                .map(|active| (active.stream_id, active.profile))
        });
        tracing::info!(
            configuration_sequence,
            previous_stream_id = previous.map(|value| value.0.0),
            previous_profile = ?previous.map(|value| value.1),
            stream_id = stream_id.0,
            display_id = active_display_id.0,
            width = format.width,
            height = format.height,
            fps = format.frames_per_second,
            bitrate_bits_per_second = format.bitrate_bits_per_second,
            codec = ?format.codec,
            "viewer received display configuration"
        );
        let Some(active_display) = configured_display(&displays, active_display_id) else {
            tracing::error!(
                display_id = active_display_id.0,
                "Agent selected an unknown display"
            );
            return;
        };
        // Probing Windows hardware MFTs can take noticeable time.
        // Codec support is a viewer capability, so do it once per
        // connection rather than again for the negotiated echo.
        let profiles = self
            .supported_profiles
            .get_or_init(|| Arc::new(crate::platform::supported_video_profiles(format)))
            .clone();
        let resumed_display = self.viewer_control.resume_state.resumed_display(
            configuration_sequence,
            &active_display,
            &displays,
        );
        let sink = self.viewer_control.control_sink(&profiles);
        self.debug.configure_stream(
            active_display.name.clone(),
            format.width,
            format.height,
            format.frames_per_second,
            format.codec,
        );
        let configuration = Configuration {
            sequence: configuration_sequence,
            displays,
            active_display,
            stream_id,
            format,
        };
        if self.reset_in_place(&configuration).await {
            self.viewer_control
                .send(SessionMessage::RequestKeyframe { stream_id });
            if let Some(display_id) = resumed_display {
                self.viewer_control
                    .send(SessionMessage::SelectDisplay { display_id });
            }
            tracing::info!(configuration_sequence, stream_id = stream_id.0, display_id = active_display_id.0, display_name = %configuration.active_display.name, width = format.width, height = format.height, fps = format.frames_per_second, bitrate_bits_per_second = format.bitrate_bits_per_second, codec = ?format.codec, "remote control stream reconfigured without replacing its window");
            return;
        }
        if !self.capabilities_sent.swap(true, Ordering::AcqRel) {
            self.send_capabilities(&sink, &profiles, &configuration);
            return;
        }
        self.start_presenter(configuration, &sink, resumed_display)
            .await;
    }

    /// Resets the active presenter for a replacement stream, keeping its
    /// window. False when it has to be replaced instead.
    ///
    /// A modal loop on the presenter's window thread, such as a drag of the
    /// window, holds the reset up for as long as it runs, so it is awaited
    /// with the presenter released: meanwhile the video channel publishes to
    /// it, which drops the frames, and the session's checks read it. A
    /// presenter they take away meanwhile is theirs to follow up.
    async fn reset_in_place(&self, configuration: &Configuration) -> bool {
        let Configuration {
            sequence: configuration_sequence,
            stream_id,
            format,
            ..
        } = *configuration;
        if !self.capabilities_sent.load(Ordering::Acquire) {
            return false;
        }
        let (previous_stream_id, reset) = {
            let Ok(guard) = self.presenter.lock() else {
                return false;
            };
            let Some(active) = guard.as_ref() else {
                return false;
            };
            if !Presenter::can_reset_in_place(active.format, format) {
                return false;
            }
            let reset = active.presenter.reset_stream(
                format,
                configuration.active_display.clone(),
                configuration.displays.clone(),
            );
            (active.stream_id, reset)
        };
        let result = reset.await;
        // Only this handler replaces the presenter, and it waited here; the
        // session's failure path and its end may have taken it meanwhile.
        let Ok(mut guard) = self.presenter.lock() else {
            return true;
        };
        let Some(active) = guard
            .as_mut()
            .filter(|active| active.stream_id == previous_stream_id)
        else {
            tracing::info!(
                configuration_sequence,
                previous_stream_id = previous_stream_id.0,
                stream_id = stream_id.0,
                "the presenter ended while it reset its stream"
            );
            return true;
        };
        match result {
            Ok(()) => {
                active.stream_id = stream_id;
                active.format = format;
                active.profile = format.profile();
                tracing::info!(
                    configuration_sequence,
                    previous_stream_id = previous_stream_id.0,
                    stream_id = stream_id.0,
                    bitrate_bits_per_second = format.bitrate_bits_per_second,
                    codec = ?format.codec,
                    "reconfigured the video decoder in place for a replacement stream"
                );
                true
            }
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    configuration_sequence,
                    previous_stream_id = previous_stream_id.0,
                    stream_id = stream_id.0,
                    "could not reconfigure the video decoder in place; replacing the presenter"
                );
                false
            }
        }
    }

    /// The first configuration describes the Agent's mandatory bootstrap
    /// profile. Negotiate the best common profile before creating a visible
    /// presenter; the Agent echoes a settled configuration even when that
    /// profile is retained.
    fn send_capabilities(
        &self,
        sink: &ControlSink,
        profiles: &Arc<Vec<VideoProfile>>,
        configuration: &Configuration,
    ) {
        let viewer_control = &self.viewer_control;
        viewer_control.send(SessionMessage::SetPreventIdleLock {
            enabled: sink.prevent_idle_lock(),
        });
        viewer_control.send(SessionMessage::SetSessionCloseAction {
            action: sink.session_close_action(),
        });
        viewer_control.send(SessionMessage::SetClearClipboardOnClose {
            enabled: sink.clear_clipboard_on_close(),
        });
        // The Agent reported its platform before this configuration.
        if sink.display_border_available() {
            viewer_control.send(SessionMessage::SetDisplayBorder {
                enabled: sink.display_border(),
            });
        }
        viewer_control.send(SessionMessage::SetWallpaperHidden {
            hidden: sink.wallpaper_hidden(),
        });
        viewer_control.send(SessionMessage::SetRecording {
            enabled: viewer_control.recording.active(),
        });
        viewer_control.send(SessionMessage::SetCursorCapture {
            enabled: sink.show_remote_cursor(),
        });
        // Before the capabilities, so the Agent never starts
        // audio for a muted viewer.
        viewer_control.send(crate::platform::audio_preference(sink.audio_muted()));
        viewer_control.send(SessionMessage::ViewerCapabilities {
            profiles: profiles.as_ref().clone(),
            quality: sink.video_quality(),
            chroma: sink.chroma_mode(),
            headless_resolution: crate::preferences::headless_resolution(),
        });
        tracing::info!(
            configuration_sequence = configuration.sequence,
            stream_id = configuration.stream_id.0,
            "viewer capabilities sent; waiting for the settled video profile"
        );
    }

    async fn start_presenter(
        &self,
        configuration: Configuration,
        sink: &ControlSink,
        resumed_display: Option<DisplayId>,
    ) {
        let Configuration {
            sequence: configuration_sequence,
            displays,
            active_display,
            stream_id,
            format,
        } = configuration;
        // It waits for the window's thread to open the window.
        let started = tokio::task::spawn_blocking({
            let active_display = active_display.clone();
            let sink = sink.clone();
            let debug = self.debug.clone();
            move || Presenter::start(format, active_display, displays, sink, debug)
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|started| started);
        match started {
            Ok(new_presenter) => {
                crate::launch_status::finish();
                if let Ok(display) = self.pointer_display.lock() {
                    new_presenter.set_agent_pointer_display(*display);
                }
                if let Ok(shape) = self.cursor_shape.lock() {
                    new_presenter.set_cursor_shape(*shape);
                }
                // Offered while the presenter started.
                if let Some(displays) = self.catalog.lock().ok().and_then(|catalog| catalog.clone())
                {
                    new_presenter.set_displays(displays);
                }
                let mut old = self.presenter.lock().ok().and_then(|mut guard| {
                    guard.replace(ActivePresenter {
                        stream_id,
                        format,
                        profile: format.profile(),
                        presenter: new_presenter,
                    })
                });
                if let Some(old) = old.as_mut() {
                    tracing::warn!(
                        configuration_sequence,
                        previous_stream_id = old.stream_id.0,
                        previous_profile = ?old.profile,
                        stream_id = stream_id.0,
                        codec = ?format.codec,
                        "replacing the active presenter after display configuration"
                    );
                    old.presenter.stop();
                }
                // The new window is up; retire the one kept while reconnecting.
                self.viewer_control.resume_state.close_reconnecting_window();
                let request = SessionMessage::RequestKeyframe { stream_id };
                self.viewer_control.send(request);
                if let Some(display_id) = resumed_display {
                    self.viewer_control
                        .send(SessionMessage::SelectDisplay { display_id });
                    tracing::info!(
                        display_id = display_id.0,
                        "restored viewer display selection after reconnect"
                    );
                }
                tracing::info!(configuration_sequence, stream_id = stream_id.0, display_id = active_display.id.0, display_name = %active_display.name, width = format.width, height = format.height, fps = format.frames_per_second, bitrate_bits_per_second = format.bitrate_bits_per_second, codec = ?format.codec, "remote control stream configured");
            }
            Err(error) => {
                let message =
                    format!("hardware decoder/presenter initialization failed: {error:#}");
                tracing::error!(error = %error, "hardware decoder/presenter initialization failed");
                if format.profile()
                    != (VideoProfile {
                        codec: Codec::H264,
                        chroma: ChromaMode::Yuv420,
                    })
                {
                    self.viewer_control
                        .send(SessionMessage::VideoProfileRejected {
                            profile: format.profile(),
                            reason: message,
                        });
                } else {
                    let _ = self.presentation_failure.send(message);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use meshrmm_protocol::{DisplayId, PointerButton, RemoteInput};

    use super::*;

    fn pointer(x: u16, y: u16) -> SessionMessage {
        SessionMessage::Input(RemoteInput::PointerMove {
            display_id: DisplayId(1),
            x,
            y,
        })
    }

    fn active_queue() -> (ViewerControlQueue, mpsc::UnboundedReceiver<SessionMessage>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let queue = ViewerControlQueue::new(tx, ViewerResumeState::unrestricted());
        queue.set_input_enabled(true);
        (queue, rx)
    }

    #[test]
    fn keyframe_requests_from_every_sender_share_one_limit() {
        let (queue, mut rx) = active_queue();
        let stream_id = VideoStreamId(5);
        let request = SessionMessage::RequestKeyframe { stream_id };
        // The presenter, the video channel's loss detection and a recording
        // that starts all ask through the same queue, here within 250 ms.
        let control_sink = queue.clone();
        let recording = queue.clone();
        queue.send(request.clone());
        control_sink.send(request.clone());
        recording.send(request.clone());
        queue.send(request.clone());
        assert_eq!(rx.try_recv().unwrap(), request);
        assert!(rx.try_recv().is_err());

        // Unanswered, it goes once more after the retry time.
        let now_us = monotonic_timestamp_us();
        queue.poll_keyframe_request(now_us);
        assert!(rx.try_recv().is_err());
        queue.poll_keyframe_request(now_us + super::super::keyframe::RETRY_AFTER_US);
        assert_eq!(rx.try_recv().unwrap(), request);

        // A keyframe answers it, and nothing is retried after that.
        queue.keyframe_arrived(stream_id);
        queue.poll_keyframe_request(now_us + 3 * super::super::keyframe::RETRY_AFTER_US);
        assert!(rx.try_recv().is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn technician_block_survives_focus_and_transport_rebuild() {
        let state = ViewerResumeState::unrestricted();
        state.technician_blocked.store(true, Ordering::SeqCst);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let queue = ViewerControlQueue::new(tx, state.clone());
        queue.set_input_enabled(true);
        queue.send(SessionMessage::Input(RemoteInput::Key {
            display_id: DisplayId(1),
            scan_code: 30,
            extended: false,
            pressed: true,
        }));
        assert!(rx.try_recv().is_err());
        state.technician_blocked.store(false, Ordering::SeqCst);
        queue.send(SessionMessage::Input(RemoteInput::Key {
            display_id: DisplayId(1),
            scan_code: 30,
            extended: false,
            pressed: true,
        }));
        assert!(rx.try_recv().is_ok());
    }

    #[test]
    fn annotations_are_not_input_so_view_only_still_sends_them() {
        let state = ViewerResumeState::unrestricted();
        state.technician_blocked.store(true, Ordering::SeqCst);
        let (tx, mut rx) = mpsc::unbounded_channel();
        // Input is also disabled, as it is before the window has focus.
        let queue = ViewerControlQueue::new(tx, state);
        queue.send(pointer(1, 2));
        let annotation = SessionMessage::Annotate(meshrmm_protocol::Annotation::Start {
            display_id: DisplayId(1),
            x: 1,
            y: 2,
        });
        queue.send(annotation.clone());
        assert_eq!(rx.try_recv().ok(), Some(annotation));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_session_sends_only_what_it_is_granted() {
        let (queue, mut rx) = active_queue();
        let grant = |grant| *queue.resume_state.grant.lock().unwrap() = grant;
        let clipboard = || SessionMessage::Clipboard { text: "a".into() };
        // Unlike pointer motion, a key goes out at once.
        let key = || {
            SessionMessage::Input(RemoteInput::Key {
                display_id: DisplayId(1),
                scan_code: 30,
                extended: false,
                pressed: true,
            })
        };
        grant(meshrmm_protocol::SessionGrant::default());
        queue.send(key());
        queue.send(SessionMessage::SendSecureAttention);
        queue.send(SessionMessage::Restart { safe_mode: false });
        queue.send(clipboard());
        assert!(rx.try_recv().is_err());
        assert!(queue.control_sink(&Arc::default()).technician_blocked());

        grant(meshrmm_protocol::SessionGrant {
            control: true,
            ..Default::default()
        });
        queue.send(clipboard());
        assert!(rx.try_recv().is_err());
        queue.send(key());
        assert_eq!(rx.try_recv().ok(), Some(key()));
    }

    #[test]
    fn a_refused_action_says_why() {
        let (queue, mut rx) = active_queue();
        *queue.resume_state.grant.lock().unwrap() = meshrmm_protocol::SessionGrant {
            files_from_device: true,
            ..Default::default()
        };
        let sink = queue.control_sink(&Arc::default());
        sink.pick_files();
        assert_eq!(
            sink.maintenance_state().error.as_deref(),
            Some("Your role doesn't let you send files to this device.")
        );
        assert!(rx.try_recv().is_err());
    }

    const CURRENT_FORMAT: meshrmm_protocol::VideoFormat = meshrmm_protocol::VideoFormat {
        width: 1920,
        height: 1080,
        source_width: 1920,
        source_height: 1080,
        frames_per_second: 60,
        codec: Codec::H264,
        pixel_format: meshrmm_protocol::PixelFormat::Nv12,
        bitrate_bits_per_second: 12_000_000,
    };

    const REPLACEMENT_FORMAT: meshrmm_protocol::VideoFormat = meshrmm_protocol::VideoFormat {
        width: 2560,
        height: 1440,
        source_width: 2560,
        source_height: 1440,
        frames_per_second: 30,
        bitrate_bits_per_second: 8_000_000,
        ..CURRENT_FORMAT
    };

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn monitor_resolution_changes_reuse_the_presenter_but_codec_changes_do_not() {
        assert!(Presenter::can_reset_in_place(
            CURRENT_FORMAT,
            REPLACEMENT_FORMAT
        ));
        assert!(!Presenter::can_reset_in_place(
            CURRENT_FORMAT,
            meshrmm_protocol::VideoFormat {
                codec: Codec::H265,
                ..REPLACEMENT_FORMAT
            }
        ));
        assert!(!Presenter::can_reset_in_place(
            CURRENT_FORMAT,
            meshrmm_protocol::VideoFormat {
                pixel_format: meshrmm_protocol::PixelFormat::Ayuv,
                ..REPLACEMENT_FORMAT
            }
        ));
    }

    #[cfg(windows)]
    #[test]
    fn windows_resets_the_presenter_across_resolution_codec_and_chroma() {
        // The worker rebuilds the decoder and video processor on the same
        // device and window; one that cannot falls back to a new presenter.
        for replacement in [
            REPLACEMENT_FORMAT,
            meshrmm_protocol::VideoFormat {
                codec: Codec::H265,
                ..REPLACEMENT_FORMAT
            },
            meshrmm_protocol::VideoFormat {
                pixel_format: meshrmm_protocol::PixelFormat::Ayuv,
                ..REPLACEMENT_FORMAT
            },
            meshrmm_protocol::VideoFormat {
                width: 1080,
                height: 1920,
                source_width: 1080,
                source_height: 1920,
                ..CURRENT_FORMAT
            },
        ] {
            assert!(
                Presenter::can_reset_in_place(CURRENT_FORMAT, replacement),
                "{replacement:?}"
            );
        }
    }

    fn display(id: u32) -> Display {
        Display {
            session: meshrmm_protocol::DesktopSession::Console,
            id: DisplayId(id),
            name: format!("Display {id}"),
            x: 0,
            y: 0,
            width: REPLACEMENT_FORMAT.width,
            height: REPLACEMENT_FORMAT.height,
            primary: id == 1,
        }
    }

    #[test]
    fn an_unnamed_monitor_uses_its_toolbar_number_within_the_session() {
        let mut monitors = [display(1), display(7), display(8)];
        monitors[0].session = meshrmm_protocol::DesktopSession::Background;
        monitors[1].name = "Office".into();
        monitors[2].name = "  ".into();
        assert_eq!(
            configured_display(&monitors, DisplayId(7)).unwrap().name,
            "Office"
        );
        assert_eq!(
            configured_display(&monitors, DisplayId(8)).unwrap().name,
            "Display 2"
        );
        assert!(configured_display(&monitors, DisplayId(9)).is_none());
    }

    #[cfg(windows)]
    fn keyframe(stream_id: VideoStreamId) -> meshrmm_protocol::EncodedFrame {
        meshrmm_protocol::EncodedFrame {
            stream_id,
            frame_id: 1,
            capture_timestamp_us: 0,
            encode_complete_timestamp_us: 0,
            send_timestamp_us: 0,
            keyframe: true,
            data: vec![0, 0, 0, 1].into(),
        }
    }

    /// The control handler of a connection whose capabilities were sent,
    /// showing stream 1 on `presenter`.
    #[cfg(windows)]
    fn streaming_handler(
        presenter: Presenter,
    ) -> (
        ControlHandler,
        Arc<Mutex<Option<ActivePresenter>>>,
        mpsc::UnboundedReceiver<SessionMessage>,
    ) {
        let active = Arc::new(Mutex::new(Some(ActivePresenter {
            stream_id: VideoStreamId(1),
            format: CURRENT_FORMAT,
            profile: CURRENT_FORMAT.profile(),
            presenter,
        })));
        let (viewer_control, sent) = active_queue();
        let handler = ControlHandler {
            presenter: Arc::clone(&active),
            viewer_control,
            remote_text: ServiceInbox::default(),
            presentation_failure: mpsc::unbounded_channel().0,
            debug: DebugInfo::new("test"),
            cursor_shape: Arc::new(Mutex::new(CursorShape::Default)),
            pointer_display: Arc::new(Mutex::new(None)),
            catalog: Arc::new(Mutex::new(None)),
            capabilities_sent: Arc::new(AtomicBool::new(true)),
            supported_profiles: Arc::new(OnceLock::from(Arc::new(Vec::new()))),
            configurations_seen: Arc::new(AtomicU64::new(1)),
            switching_since: Arc::new(Mutex::new(None)),
        };
        (handler, active, sent)
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_reset_held_by_the_window_thread_holds_up_neither_video_nor_control() {
        // A current-thread runtime: while a modal loop, such as a drag of the
        // window, holds the window thread, the reset's wait must leave the
        // runtime's one thread and the presenter to the rest of the session.
        let (held, mut worker) = Presenter::held_for_test();
        let (handler, active, mut sent) = streaming_handler(held);
        let configuration = SessionMessage::DisplayConfiguration {
            displays: vec![display(1), display(2)],
            active_display_id: DisplayId(2),
            stream_id: VideoStreamId(2),
            format: REPLACEMENT_FORMAT,
        }
        .encode()
        .unwrap();
        let configure = tokio::spawn({
            let handler = handler.clone();
            async move { handler.handle(&configuration).await }
        });
        worker.reset_requested().await;
        {
            let guard = active.try_lock().expect("the reset holds the presenter");
            // The video channel's frames are dropped while it resets.
            let active = guard.as_ref().unwrap();
            assert!(!active.presenter.publish(keyframe(VideoStreamId(1)), 0));
        }
        let cursor = SessionMessage::CursorShape {
            shape: CursorShape::Pointer,
        };
        handler.handle(&cursor.encode().unwrap()).await;
        assert!(!configure.is_finished());

        // The modal loop ends.
        worker.answer(Ok(()));
        configure.await.unwrap();
        assert_eq!(worker.join(), Some((REPLACEMENT_FORMAT, DisplayId(2))));
        {
            let guard = active.try_lock().unwrap();
            let active = guard.as_ref().unwrap();
            assert_eq!(active.stream_id, VideoStreamId(2));
            assert_eq!(active.format, REPLACEMENT_FORMAT);
        }
        assert_eq!(
            sent.try_recv().unwrap(),
            SessionMessage::RequestKeyframe {
                stream_id: VideoStreamId(2)
            }
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_display_catalog_changes_the_list_and_leaves_the_stream_alone() {
        let (held, _worker) = Presenter::held_for_test();
        let (handler, active, mut sent) = streaming_handler(held);
        // An RDP session started elsewhere on the device.
        let displays = vec![display(1), display(2)];
        let catalog = SessionMessage::DisplayCatalog {
            displays: displays.clone(),
        }
        .encode()
        .unwrap();
        handler.handle(&catalog).await;
        {
            let guard = active.try_lock().unwrap();
            let active = guard.as_ref().unwrap();
            assert_eq!(active.presenter.pending_displays(), Some(displays.clone()));
            // The decoder was not reset: it still takes the stream's frames.
            assert_eq!(active.stream_id, VideoStreamId(1));
            assert!(active.presenter.publish(keyframe(VideoStreamId(1)), 0));
        }
        // No keyframe or display was asked for.
        assert!(sent.try_recv().is_err());
        // Kept for a presenter a configuration in progress starts.
        assert_eq!(*handler.catalog.lock().unwrap(), Some(displays));
    }

    #[cfg(windows)]
    #[tokio::test(start_paused = true)]
    async fn a_reset_the_window_thread_never_answers_leaves_the_presenter_to_be_replaced() {
        let (held, _worker) = Presenter::held_for_test();
        let (handler, active, _sent) = streaming_handler(held);
        let configuration = Configuration {
            sequence: 2,
            displays: vec![display(1)],
            active_display: display(1),
            stream_id: VideoStreamId(2),
            format: REPLACEMENT_FORMAT,
        };
        // The caller replaces the presenter, as it does for a failed reset.
        assert!(!handler.reset_in_place(&configuration).await);
        let guard = active.try_lock().unwrap();
        let active = guard.as_ref().unwrap();
        assert_eq!(active.stream_id, VideoStreamId(1));
        // It takes frames again until it is replaced.
        assert!(active.presenter.publish(keyframe(VideoStreamId(1)), 0));
    }

    #[tokio::test]
    async fn switching_sessions_is_no_maintenance_error_and_ends_with_the_next_stream() {
        let (viewer_control, _sent) = active_queue();
        let handler = ControlHandler {
            presenter: Arc::new(Mutex::new(None)),
            viewer_control,
            remote_text: ServiceInbox::default(),
            presentation_failure: mpsc::unbounded_channel().0,
            debug: DebugInfo::new("test"),
            cursor_shape: Arc::new(Mutex::new(CursorShape::Default)),
            pointer_display: Arc::new(Mutex::new(None)),
            catalog: Arc::new(Mutex::new(None)),
            capabilities_sent: Arc::new(AtomicBool::new(true)),
            supported_profiles: Arc::new(OnceLock::from(Arc::new(Vec::new()))),
            configurations_seen: Arc::new(AtomicU64::new(1)),
            switching_since: Arc::new(Mutex::new(None)),
        };
        let switching = |reason: Option<&str>| {
            SessionMessage::Switching {
                reason: reason.map(str::to_owned),
            }
            .encode()
            .unwrap()
        };
        let since = || *handler.switching_since.lock().unwrap();

        handler.handle(&switching(Some("Someone signed in"))).await;
        let first = since().expect("the window shows the switch");
        assert_eq!(
            handler.viewer_control.maintenance.lock().unwrap().error,
            None
        );
        // Another reason keeps counting from the first.
        handler
            .handle(&switching(Some("No one is signed in")))
            .await;
        assert_eq!(since(), Some(first));
        handler.handle(&switching(None)).await;
        assert_eq!(since(), None);

        // The new session's stream ends it too, if it comes first. Its
        // display is unknown here, so no window starts.
        handler.handle(&switching(Some("Someone signed in"))).await;
        let configuration = SessionMessage::DisplayConfiguration {
            displays: Vec::new(),
            active_display_id: DisplayId(1),
            stream_id: VideoStreamId(2),
            format: CURRENT_FORMAT,
        };
        handler.handle(&configuration.encode().unwrap()).await;
        assert_eq!(since(), None);
        assert_eq!(
            handler.viewer_control.maintenance.lock().unwrap().error,
            None
        );
    }

    #[test]
    fn pointer_motion_is_coalesced_to_the_latest_position() {
        let (queue, mut rx) = active_queue();

        queue.send(pointer(10, 20));
        queue.send(pointer(30, 40));
        assert!(rx.try_recv().is_err());

        queue.flush_pointer();
        assert_eq!(rx.try_recv().unwrap(), pointer(30, 40));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn pointer_position_is_flushed_before_a_button_event() {
        let (queue, mut rx) = active_queue();
        let button = SessionMessage::Input(RemoteInput::PointerButton {
            display_id: DisplayId(1),
            button: PointerButton::Left,
            pressed: true,
        });

        queue.send(pointer(30, 40));
        queue.send(button.clone());

        assert_eq!(rx.try_recv().unwrap(), pointer(30, 40));
        assert_eq!(rx.try_recv().unwrap(), button);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn positioned_button_supersedes_pending_pointer_motion() {
        let (queue, mut rx) = active_queue();
        let button = SessionMessage::Input(RemoteInput::PointerButtonAt {
            display_id: DisplayId(1),
            x: 50,
            y: 60,
            button: PointerButton::Left,
            pressed: true,
        });

        queue.send(pointer(30, 40));
        queue.send(button.clone());

        assert_eq!(rx.try_recv().unwrap(), button);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn input_is_discarded_until_the_viewer_is_foreground() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let queue = ViewerControlQueue::new(tx, ViewerResumeState::unrestricted());
        let button = SessionMessage::Input(RemoteInput::PointerButton {
            display_id: DisplayId(1),
            button: PointerButton::Left,
            pressed: true,
        });

        queue.send(pointer(10, 20));
        queue.send(button);
        queue.flush_pointer();
        assert!(rx.try_recv().is_err());

        queue.set_input_enabled(true);
        queue.send(pointer(30, 40));
        queue.flush_pointer();
        assert_eq!(rx.try_recv().unwrap(), pointer(30, 40));
    }

    #[test]
    fn secure_attention_is_sent_while_toolbar_has_keyboard_focus() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let queue = ViewerControlQueue::new(tx, ViewerResumeState::unrestricted());
        // Native toolbar controls can take focus away from the remote desktop.
        queue.set_input_enabled(false);
        queue.send(SessionMessage::SendSecureAttention);
        assert_eq!(rx.try_recv().unwrap(), SessionMessage::SendSecureAttention);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn backgrounding_discards_pending_pointer_motion() {
        let (queue, mut rx) = active_queue();

        queue.send(pointer(30, 40));
        queue.set_input_enabled(false);
        queue.flush_pointer();

        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_saved_monitor_is_restored_once_on_the_console_only() {
        use meshrmm_protocol::DesktopSession;
        let state = ViewerResumeState::unrestricted();
        let one = display(1);
        let two = display(2);
        let displays = [one.clone(), two.clone()];
        state.display.lock().unwrap().monitor = Some(two.id);
        assert_eq!(state.resumed_display(1, &one, &displays), None);
        assert_eq!(state.resumed_display(2, &one, &displays), Some(two.id));
        assert_eq!(state.resumed_display(3, &one, &displays), None);
        for session in [
            DesktopSession::Background,
            DesktopSession::Rdp {
                id: 9,
                user: "user".to_owned(),
            },
        ] {
            let other = Display {
                session,
                ..two.clone()
            };
            state.display.lock().unwrap().current = None;
            assert_eq!(
                state.resumed_display(2, &one, &[one.clone(), other.clone()]),
                None
            );
            state.display.lock().unwrap().current = None;
            assert_eq!(state.resumed_display(2, &other, &displays), None);
        }
        state.display.lock().unwrap().current = None;
        assert_eq!(
            state.resumed_display(2, &one, std::slice::from_ref(&one)),
            None
        );
        state.display.lock().unwrap().current = Some(two.id);
        assert_eq!(state.resumed_display(1, &one, &displays), None);
        assert_eq!(state.resumed_display(2, &one, &displays), Some(two.id));
        assert_eq!(state.resumed_display(3, &two, &displays), None);
        assert_eq!(state.display.lock().unwrap().monitor, Some(two.id));
    }

    #[test]
    fn a_stream_reset_or_failed_selection_cannot_replace_the_saved_monitor() {
        let state = ViewerResumeState::unrestricted();
        let (tx, _rx) = mpsc::unbounded_channel();
        let queue = ViewerControlQueue::new(tx, state.clone());
        let one = display(1);
        let two = display(2);
        let displays = [one.clone(), two.clone()];
        state.resumed_display(2, &one, &displays);
        state.resumed_display(3, &one, &displays);
        assert_eq!(state.display.lock().unwrap().monitor, None);
        queue.send(SessionMessage::SelectDisplay { display_id: two.id });
        state.resumed_display(4, &one, &displays);
        assert_eq!(state.display.lock().unwrap().monitor, None);
        queue.send(SessionMessage::SelectDisplay { display_id: two.id });
        state.resumed_display(5, &two, &displays);
        assert_eq!(state.display.lock().unwrap().monitor, Some(two.id));
        queue.send(SessionMessage::SelectDisplay { display_id: one.id });
        let background = Display {
            session: meshrmm_protocol::DesktopSession::Background,
            ..one
        };
        state.resumed_display(6, &background, &displays);
        assert_eq!(state.display.lock().unwrap().monitor, Some(two.id));
    }

    #[test]
    fn display_selection_is_retained_for_a_reconnected_transport() {
        let resume_state = ViewerResumeState::unrestricted();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let queue = ViewerControlQueue::new(tx, resume_state.clone());

        queue.send(SessionMessage::SelectDisplay {
            display_id: DisplayId(42),
        });

        assert_eq!(
            resume_state.display.lock().unwrap().current,
            Some(DisplayId(42))
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            SessionMessage::SelectDisplay {
                display_id: DisplayId(42)
            }
        );
    }

    #[test]
    fn resumed_connections_keep_viewer_choices_and_recording() {
        let state = ViewerResumeState::unrestricted();
        // Hidden is the default until the technician shows the wallpaper.
        assert!(state.wallpaper_hidden.load(Ordering::SeqCst));
        state.wallpaper_hidden.store(false, Ordering::SeqCst);
        let (first_tx, mut first_rx) = mpsc::unbounded_channel();
        let first = ViewerControlQueue::new(first_tx, state.clone());
        let (second_tx, mut second_rx) = mpsc::unbounded_channel();
        let second = ViewerControlQueue::new(second_tx, state.clone());
        assert!(!state.wallpaper_hidden.load(Ordering::SeqCst));
        // Both connections record into the same recorder, each as itself...
        assert!(first.recording.is_same(&second.recording));
        assert_ne!(first.recording_connection, second.recording_connection);
        // ...and its state changes go to the newest connection.
        state
            .recording_outgoing
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .send(SessionMessage::SetRecording { enabled: true })
            .unwrap();
        assert_eq!(
            second_rx.try_recv().unwrap(),
            SessionMessage::SetRecording { enabled: true }
        );
        assert!(first_rx.try_recv().is_err());
    }

    #[test]
    fn a_recording_asks_for_keyframes_on_the_newest_connection_through_its_limiter() {
        let state = ViewerResumeState::unrestricted();
        let (first_tx, mut first_rx) = mpsc::unbounded_channel();
        let _first = ViewerControlQueue::new(first_tx, state.clone());
        let (second_tx, mut second_rx) = mpsc::unbounded_channel();
        let second = ViewerControlQueue::new(second_tx, state.clone());
        let stream_id = VideoStreamId(4);
        state.recording.request_keyframe(stream_id);
        assert_eq!(
            second_rx.try_recv().unwrap(),
            SessionMessage::RequestKeyframe { stream_id }
        );
        assert!(first_rx.try_recv().is_err());
        // The window's own request just after waits, as for any other.
        second.send(SessionMessage::RequestKeyframe { stream_id });
        assert!(second_rx.try_recv().is_err());
    }

    #[test]
    fn the_device_is_told_of_held_keys_until_they_are_up_or_input_stops() {
        let (queue, mut rx) = active_queue();
        let key = |scan_code, pressed| {
            SessionMessage::Input(meshrmm_protocol::RemoteInput::Key {
                display_id: DisplayId(1),
                scan_code,
                extended: false,
                pressed,
            })
        };
        let mut told = |queue: &ViewerControlQueue| {
            while rx.try_recv().is_ok() {}
            queue.tell_keys_held();
            matches!(rx.try_recv(), Ok(SessionMessage::KeysHeld))
        };
        assert!(!told(&queue));
        // Shift alone types nothing.
        queue.send(key(0x2a, true));
        assert!(!told(&queue));
        queue.send(key(0x17, true));
        assert!(told(&queue));
        assert!(told(&queue));
        queue.send(key(0x17, false));
        assert!(!told(&queue));
        // A release that input no longer carries is not waited for.
        queue.send(key(0x17, true));
        queue.set_input_enabled(false);
        queue.set_input_enabled(true);
        assert!(!told(&queue));
    }

    const IDLE: std::time::Duration = std::time::Duration::from_secs(5 * 60);

    /// A window's sink on a streaming session that disconnects after five
    /// idle minutes, idle since `start`.
    fn idle_session(
        start: std::time::Instant,
    ) -> (
        ViewerResumeState,
        ControlSink,
        mpsc::UnboundedReceiver<SessionMessage>,
    ) {
        let (queue, rx) = active_queue();
        let state = queue.resume_state.clone();
        state
            .idle_disconnect()
            .set_policy(meshrmm_protocol::IdleDisconnectPolicy {
                minutes: Some(5),
                allow_override: true,
            });
        state.begin_attempt();
        state.progress().mark_frame_presented(start);
        state.idle_disconnect().note_activity(start);
        (state, queue.control_sink(&Arc::new(Vec::new())), rx)
    }

    /// What the viewer sends by itself every second while the remote screen
    /// keeps changing: recovery keyframes, feedback, clipboard and file
    /// traffic, and the release of keys held when the window lost focus.
    fn send_machine_messages(sink: &ControlSink, now: std::time::Instant) {
        let stream_id = meshrmm_protocol::VideoStreamId(1);
        for message in [
            SessionMessage::RequestKeyframe { stream_id },
            SessionMessage::SetBitrate {
                bits_per_second: 4_000_000,
            },
            SessionMessage::ClockSync(meshrmm_protocol::ClockSync::Probe { sent_us: 1 }),
            SessionMessage::Clipboard {
                text: "copied on the device".into(),
            },
            SessionMessage::FileTransfer(meshrmm_protocol::FileMessage::Available),
        ] {
            sink.send_at(message, now);
        }
        sink.send_automatic(SessionMessage::Input(RemoteInput::Key {
            display_id: DisplayId(1),
            scan_code: 30,
            extended: false,
            pressed: false,
        }));
    }

    #[test]
    fn a_session_with_only_machine_messages_disconnects_when_idle() {
        let start = std::time::Instant::now();
        let (state, sink, mut rx) = idle_session(start);
        for second in 0..IDLE.as_secs() {
            let now = start + std::time::Duration::from_secs(second);
            send_machine_messages(&sink, now);
            assert_eq!(state.idle_disconnect_expired(now), None);
        }
        send_machine_messages(&sink, start + IDLE);
        assert_eq!(state.idle_disconnect_expired(start + IDLE), Some(5));
        // The messages still went to the device.
        assert_eq!(
            rx.try_recv().unwrap(),
            SessionMessage::RequestKeyframe {
                stream_id: meshrmm_protocol::VideoStreamId(1)
            }
        );
    }

    #[test]
    fn a_keystroke_or_a_pointer_move_restarts_the_idle_time() {
        let minute = std::time::Duration::from_secs(60);
        let key = SessionMessage::Input(RemoteInput::Key {
            display_id: DisplayId(1),
            scan_code: 30,
            extended: false,
            pressed: true,
        });
        for person in [key, pointer(10, 20)] {
            let start = std::time::Instant::now();
            let (state, sink, _rx) = idle_session(start);
            let typed = start + IDLE - minute;
            send_machine_messages(&sink, typed - minute);
            sink.send_at(person.clone(), typed);
            send_machine_messages(&sink, typed + minute);
            assert_eq!(
                state.idle_disconnect_expired(start + IDLE),
                None,
                "{person:?}"
            );
            assert_eq!(
                state.idle_disconnect_expired(typed + IDLE - std::time::Duration::from_secs(1)),
                None,
                "{person:?}"
            );
            assert_eq!(
                state.idle_disconnect_expired(typed + IDLE),
                Some(5),
                "{person:?}"
            );
        }
    }

    #[tokio::test]
    async fn movement_burst_automatically_flushes_its_final_position() {
        let (queue, mut rx) = active_queue();
        let flusher = tokio::spawn(flush_pointer_motion(queue.clone()));

        queue.send(pointer(10, 20));
        queue.send(pointer(30, 40));
        queue.send(pointer(50, 60));

        let sent = tokio::time::timeout(std::time::Duration::from_millis(100), rx.recv())
            .await
            .expect("pointer flush timed out")
            .expect("pointer queue closed");
        assert_eq!(sent, pointer(50, 60));
        assert!(rx.try_recv().is_err());

        flusher.abort();
    }
}
