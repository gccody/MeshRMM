use std::sync::Arc;

use anyhow::Context;
use bytes::Bytes;
use meshrmm_protocol::{
    ClockSync, Display, DisplayId, RemoteInput, RemoteSessionId, SessionMessage, TogglePolicy,
    VideoStreamId,
};
use meshrmm_session_transport::ServiceChannel;
use tokio::sync::{Notify, mpsc, watch};
use webrtc::data_channel::RTCDataChannel;

use super::ControlCommand;
use super::audio::apply_audio_event;
use super::gate::Gate;
use super::service_workers::WorkerQueues;
use super::typing::InputCommand;
use crate::quick_support::Verdict;
use crate::remote::audio_mode::{AudioEvent, AudioMode};
use crate::remote::platform::monotonic_timestamp_us;
use crate::remote::session_close::SessionClose;

/// Decides the audio mode for viewers that never send `ViewerCapabilities`.
const AUDIO_MODE_BACKSTOP: std::time::Duration = std::time::Duration::from_secs(3);

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_control_start(
    channel: Arc<RTCDataChannel>,
    open: Arc<Notify>,
    session_id: RemoteSessionId,
    displays: Vec<Display>,
    active_display_id: DisplayId,
    stream_id: VideoStreamId,
    format: meshrmm_protocol::VideoFormat,
    audio_mode: Arc<tokio::sync::watch::Sender<AudioMode>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        open.notified().await;
        // First, so viewers know the platform when they answer the
        // configuration with their settings.
        let device = SessionMessage::DeviceState {
            platform: meshrmm_protocol::DevicePlatform::current(),
            safe_mode: crate::power::booted_in_safe_mode(),
        };
        if let Err(error) = send_control_message(&channel, device).await {
            tracing::warn!(error = %error, %session_id, "failed to send the device state");
            return;
        }
        let message = SessionMessage::DisplayConfiguration {
            displays,
            active_display_id,
            stream_id,
            format,
        };
        if let Err(error) = send_control_message(&channel, message).await {
            tracing::warn!(error = %error, %session_id, "failed to send stream configuration");
            return;
        }
        // Viewers answer this configuration with their audio preference and
        // capabilities. Very old viewers send neither; give them audio anyway.
        tokio::time::sleep(AUDIO_MODE_BACKSTOP).await;
        apply_audio_event(&audio_mode, AudioEvent::Backstop);
    })
}

pub(super) async fn send_control_message(
    channel: &RTCDataChannel,
    message: SessionMessage,
) -> anyhow::Result<()> {
    let bytes = message
        .encode()
        .context("failed to encode remote control message")?;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        channel.send(&Bytes::from(bytes)),
    )
    .await
    .context("remote control write timed out")?
    .context("failed to send remote control message")?;
    Ok(())
}

/// A viewer's clock probe, and when it arrived.
pub(super) struct ClockProbe {
    viewer_sent_us: u64,
    received_us: u64,
}

/// Answers the viewer's clock probes. A task of its own, since a send can
/// wait behind the video and input must not wait with it.
pub(super) fn spawn_clock_replies(
    channel: Arc<RTCDataChannel>,
) -> (mpsc::Sender<ClockProbe>, tokio::task::JoinHandle<()>) {
    let (probes, mut pending) = mpsc::channel::<ClockProbe>(1);
    let task = tokio::spawn(async move {
        while let Some(probe) = pending.recv().await {
            let reply = SessionMessage::ClockSync(ClockSync::Reply {
                probe_sent_us: probe.viewer_sent_us,
                received_us: probe.received_us,
                sent_us: monotonic_timestamp_us(),
            });
            if let Err(error) = send_control_message(&channel, reply).await {
                tracing::debug!(%error, "failed to answer a clock probe");
            }
        }
    });
    (probes, task)
}

/// Everything a control-channel message can be routed to.
#[derive(Clone)]
pub(super) struct ControlRouting {
    pub(super) gate: Gate,
    pub(super) queues: WorkerQueues,
    pub(super) commands: mpsc::UnboundedSender<ControlCommand>,
    pub(super) decoder_ready: Arc<Notify>,
    pub(super) session_close: Arc<SessionClose>,
    pub(super) audio_mode: Arc<watch::Sender<AudioMode>>,
    pub(super) clock_probes: mpsc::Sender<ClockProbe>,
}

pub(super) fn wire_control_channel(
    channel: &RTCDataChannel,
    control_service: &ServiceChannel,
    control_open: &Arc<Notify>,
    idle_policy: TogglePolicy,
    routing: ControlRouting,
) {
    let notify = Arc::clone(control_open);
    let closed_tx = routing.commands.clone();
    let opening = control_service.notifier();
    let closing = control_service.notifier();
    let initial_idle = routing.queues.maintenance.clone();
    channel.on_open(Box::new(move || {
        let _ = initial_idle.try_send(SessionMessage::SetPreventIdleLock {
            enabled: idle_policy.enabled,
        });
        opening.notify_waiters();
        let notify = Arc::clone(&notify);
        Box::pin(async move { notify.notify_one() })
    }));
    channel.on_close(Box::new(move || {
        closing.notify_waiters();
        let closed_tx = closed_tx.clone();
        Box::pin(async move {
            let _ = closed_tx.send(ControlCommand::ChannelClosed);
        })
    }));
    channel.on_message(Box::new(move |message| {
        let routing = routing.clone();
        Box::pin(async move {
            let command = match SessionMessage::decode(&message.data) {
                Ok(message) => routing.route(message),
                Err(error) => {
                    tracing::warn!(error = %error, "discarding invalid control message");
                    None
                }
            };
            if let Some(command) = command {
                let _ = routing.commands.send(command);
            }
        })
    }));
}

impl ControlRouting {
    /// Acts on a message from the viewer, if the session grants it. Every
    /// message on the control channel comes through here.
    pub(super) fn route(&self, message: SessionMessage) -> Option<ControlCommand> {
        if !self.gate.admits(&message) {
            return None;
        }
        let message = match crate::quick_support::verdict(message) {
            Verdict::Act(message) => message,
            Verdict::Ignore => return None,
            Verdict::Refuse(why) => return Some(ControlCommand::MaintenanceError(why.to_owned())),
        };
        match message {
            SessionMessage::RequestKeyframe { .. } => {
                self.decoder_ready.notify_one();
                Some(ControlCommand::Keyframe)
            }
            SessionMessage::SetBitrate { bits_per_second } => {
                Some(ControlCommand::Bitrate(bits_per_second))
            }
            SessionMessage::ViewerCapabilities {
                profiles,
                quality,
                chroma,
                headless_resolution,
            } => {
                apply_audio_event(&self.audio_mode, AudioEvent::ViewerCapabilities);
                Some(ControlCommand::ViewerCapabilities {
                    profiles,
                    quality,
                    chroma,
                    headless_resolution,
                })
            }
            SessionMessage::SetHeadlessResolution { resolution } => {
                Some(ControlCommand::HeadlessResolution(resolution))
            }
            SessionMessage::SetAudio { enabled, formats } => {
                apply_audio_event(
                    &self.audio_mode,
                    AudioEvent::SetAudio {
                        enabled,
                        formats: &formats,
                    },
                );
                None
            }
            SessionMessage::SetQuality { quality } => Some(ControlCommand::Quality(quality)),
            SessionMessage::SetChroma { mode } => Some(ControlCommand::Chroma(mode)),
            SessionMessage::SetDisplayBorder { enabled } => {
                Some(ControlCommand::DisplayBorder(enabled))
            }
            SessionMessage::SetRecording { enabled } => Some(ControlCommand::Recording(enabled)),
            SessionMessage::SetCursorCapture { enabled } => {
                Some(ControlCommand::CursorCapture(enabled))
            }
            SessionMessage::VideoProfileRejected { profile, reason } => {
                Some(ControlCommand::VideoProfileRejected { profile, reason })
            }
            SessionMessage::SelectDisplay { display_id } => {
                // Text is typed on the display it was sent for.
                let _ = self.queues.input.try_send(InputCommand::StopTyping);
                Some(ControlCommand::SelectDisplay(display_id))
            }
            SessionMessage::SetSessionCloseAction { action } => {
                self.session_close.set_action(action);
                None
            }
            SessionMessage::SetClearClipboardOnClose { enabled } => {
                self.session_close.set_clear_clipboard(enabled);
                None
            }
            SessionMessage::SetVideoPaused { paused } => Some(ControlCommand::VideoPaused(paused)),
            SessionMessage::Stop { .. } => Some(ControlCommand::Stop),
            SessionMessage::ClockSync(ClockSync::Probe { sent_us }) => {
                // While one waits to be answered, the next would only wait too.
                let _ = self.clock_probes.try_send(ClockProbe {
                    viewer_sent_us: sent_us,
                    received_us: monotonic_timestamp_us(),
                });
                None
            }
            message => self.enqueue(message),
        }
    }

    /// Hands a message to its worker, reporting a full or closed queue.
    fn enqueue(&self, message: SessionMessage) -> Option<ControlCommand> {
        let queues = &self.queues;
        match message {
            message @ (SessionMessage::SendSecureAttention
            | SessionMessage::PromptForCredentials
            | SessionMessage::AutofillCredentials
            | SessionMessage::ForgetCredentials
            | SessionMessage::SetWallpaperHidden { .. }
            | SessionMessage::SetPreventIdleLock { .. }
            | SessionMessage::SetBlackout { .. }
            | SessionMessage::SetAgentInputBlocked { .. }
            | SessionMessage::Restart { .. }) => {
                queues.maintenance.try_send(message).err().map(|_| {
                    ControlCommand::MaintenanceError(
                        "maintenance command queue full or closed".into(),
                    )
                })
            }
            SessionMessage::Annotate(annotation) => {
                queues.annotation.try_send(annotation).err().map(|_| {
                    ControlCommand::MaintenanceError("annotation queue full or closed".into())
                })
            }
            SessionMessage::Input(event) => {
                let motion = matches!(event, RemoteInput::PointerMove { .. });
                match queues.input.try_send(InputCommand::Input(event)) {
                    Ok(()) => None,
                    // A later move, or a click with its position, puts the
                    // pointer where it belongs.
                    Err(mpsc::error::TrySendError::Full(_)) if motion => None,
                    // Never silently drop a key-up. End the session so the
                    // input worker releases all pressed keys.
                    Err(_) => Some(ControlCommand::Stop),
                }
            }
            // Said again soon, so one that finds no room is not missed.
            SessionMessage::KeysHeld => {
                let _ = queues.input.try_send(InputCommand::KeysHeld);
                None
            }
            SessionMessage::StopTyping => {
                if queues.input.try_send(InputCommand::StopTyping).is_err() {
                    Some(ControlCommand::Stop)
                } else {
                    None
                }
            }
            message
            @ (SessionMessage::Clipboard { .. } | SessionMessage::ClipboardChunk { .. }) => {
                queues.clipboard.try_send(message).err().map(|_| {
                    ControlCommand::MaintenanceError("clipboard queue full or closed".into())
                })
            }
            SessionMessage::FileTransfer(message) => {
                queues.files.try_send(message).err().map(|_| {
                    ControlCommand::MaintenanceError("file-transfer queue full or closed".into())
                })
            }
            message @ (SessionMessage::ChatAvailable | SessionMessage::Chat { .. }) => queues
                .chat
                .try_send(message)
                .err()
                .map(|_| ControlCommand::MaintenanceError("chat queue full or closed".into())),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use meshrmm_protocol::{SessionCloseAction, SessionGrant};

    use super::*;

    #[tokio::test]
    async fn nothing_that_acts_on_the_device_gets_past_a_view_only_grant() {
        let route = |grant| {
            let (maintenance, maintenance_rx) = mpsc::channel(8);
            let (input, input_rx) = mpsc::channel(8);
            let (clipboard, clipboard_rx) = mpsc::channel(8);
            let routing = ControlRouting {
                gate: Gate::for_test(grant),
                queues: WorkerQueues {
                    maintenance,
                    annotation: mpsc::channel(8).0,
                    input,
                    clipboard,
                    files: mpsc::channel(8).0,
                    chat: mpsc::channel(8).0,
                },
                commands: mpsc::unbounded_channel().0,
                clock_probes: mpsc::channel(8).0,
                decoder_ready: Arc::default(),
                session_close: Arc::new(SessionClose::new(TogglePolicy::default())),
                audio_mode: Arc::new(watch::channel(AudioMode::Undetermined).0),
            };
            let display_id = DisplayId(1);
            for message in [
                SessionMessage::Input(RemoteInput::PointerMove {
                    display_id,
                    x: 1,
                    y: 1,
                }),
                SessionMessage::Input(RemoteInput::Key {
                    display_id,
                    scan_code: 30,
                    extended: false,
                    pressed: true,
                }),
                SessionMessage::SendSecureAttention,
                SessionMessage::Restart { safe_mode: false },
                SessionMessage::SetBlackout { enabled: true },
                SessionMessage::PromptForCredentials,
                SessionMessage::Clipboard { text: "a".into() },
                SessionMessage::SetSessionCloseAction {
                    action: SessionCloseAction::Logout,
                },
            ] {
                assert!(routing.route(message).is_none());
            }
            [maintenance_rx.len(), input_rx.len(), clipboard_rx.len()]
        };
        assert_eq!(route(SessionGrant::default()), [0; 3]);
        assert_eq!(route(SessionGrant::FULL), [4, 2, 1]);
        let one_way = SessionGrant {
            control: true,
            clipboard_from_device: true,
            ..SessionGrant::default()
        };
        assert_eq!(route(one_way), [4, 2, 0]);
    }
}
