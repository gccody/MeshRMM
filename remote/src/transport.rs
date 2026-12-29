//! The viewer's connection to a device. [`receiver`] runs the signaling
//! loop and sets up the WebRTC peer, [`control`] carries input and session
//! messages on the control channel, [`services`] runs the file, chat and
//! clipboard channels, and [`video`] reassembles the video stream.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock};

use meshrmm_protocol::{ChromaMode, SessionMessage, VideoProfile, VideoQuality, VideoStreamId};
use tokio::sync::mpsc;

use crate::platform::Presenter;
use crate::reconnect::{AttemptProgress, ReconnectPhase, ReconnectStatus};

mod control;
mod failure;
mod keyframe;
mod receiver;
mod services;
mod video;

pub use failure::{FailureKind, SessionFailure, failure_kind};
pub use receiver::run_receiver;

/// How long the end of a session waits for a recording to be saved.
const RECORDING_FINISH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

struct ActivePresenter {
    stream_id: VideoStreamId,
    format: meshrmm_protocol::VideoFormat,
    profile: VideoProfile,
    presenter: Presenter,
}

#[derive(Clone)]
struct ReceiverLifecycle {
    presentation_failure: mpsc::UnboundedSender<String>,
    shutting_down: Arc<AtomicBool>,
    progress: Arc<Mutex<AttemptProgress>>,
    reconnect_status: Arc<Mutex<Option<ReconnectStatus>>>,
    restarting: Arc<Mutex<Option<bool>>>,
}

impl ReceiverLifecycle {
    /// Records a frame confirmed by the native presentation path. The attempt's first frame
    /// ends the reconnect, so the next failure starts a new one.
    fn observe_presentation(&self, at: Option<std::time::Instant>) {
        let Some(at) = at else { return };
        let first = self
            .progress
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .mark_frame_presented(at);
        if first {
            self.reconnect_status
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            // A connection that shows the display again is past any restart.
            self.restarting
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
        }
    }
}

#[derive(Default)]
struct DisplaySelection {
    /// Used for reconnections within a session, including other desktops.
    current: Option<meshrmm_protocol::DisplayId>,
    /// Waiting for the device to acknowledge a selection.
    pending: Option<meshrmm_protocol::DisplayId>,
    /// Only an explicitly selected console monitor may outlive the session.
    monitor: Option<meshrmm_protocol::DisplayId>,
}

/// Viewer choices that should survive rebuilding the signaling and WebRTC
/// transports after a network change or remote reboot.
#[derive(Clone)]
pub struct ViewerResumeState {
    /// What the server said the session may do, as of the latest connection.
    grant: Arc<Mutex<meshrmm_protocol::SessionGrant>>,
    idle: Arc<Mutex<crate::platform::PolicyChoice>>,
    /// Chosen per remote session, so a new session starts from the company
    /// default again.
    idle_disconnect: Arc<Mutex<crate::idle_disconnect::IdleDisconnect>>,
    clear_clipboard: Arc<Mutex<crate::platform::PolicyChoice>>,
    display_border: Arc<Mutex<Option<bool>>>,
    /// Whether this is a Quick Support session, set by the server.
    support_session: Arc<AtomicBool>,
    technician_blocked: Arc<AtomicBool>,
    remote_cursor_hidden: Arc<AtomicBool>,
    wallpaper_hidden: Arc<AtomicBool>,
    session_close_action: Arc<Mutex<meshrmm_protocol::SessionCloseAction>>,
    quality: Arc<Mutex<VideoQuality>>,
    chroma: Arc<Mutex<ChromaMode>>,
    display: Arc<Mutex<DisplaySelection>>,
    saved_video: Arc<OnceLock<crate::preferences::SavedVideo>>,
    audio: meshrmm_audio::PlaybackState,
    /// Keeps recording across reconnects; each new stream starts a new part.
    recording: crate::recording::Recorder,
    /// The current connection's control queue, for recording state changes.
    recording_outgoing: Arc<Mutex<Option<mpsc::UnboundedSender<SessionMessage>>>>,
    /// The window of a lost connection, shown as reconnecting until the next
    /// connection opens its own.
    reconnecting: Arc<Mutex<Option<ActivePresenter>>>,
    /// Whether the remote display has appeared, in this attempt and ever.
    progress: Arc<Mutex<AttemptProgress>>,
    /// Why and since when the session is reconnecting; `None` while the
    /// remote display is up.
    reconnect_status: Arc<Mutex<Option<ReconnectStatus>>>,
    /// How long the remote computer's user took to accept the connection,
    /// which does not count against the startup retry window.
    approval_wait: Arc<Mutex<std::time::Duration>>,
    /// `Some(safe_mode)` from the technician's restart of the remote computer
    /// until the remote display appears again.
    restarting: Arc<Mutex<Option<bool>>>,
    /// The technician's toolbox, with runs and files followed across reconnects.
    toolbox: crate::toolbox::Toolbox,
    /// The credentials the server keeps for the device, which outlive
    /// reconnects with the session.
    stored_credentials: crate::stored_credentials::StoredCredentials,
    /// Whether the session's windows show its video, or a recording keeps
    /// it, which each connection tells the device.
    video_pause: crate::video_pause::VideoPause,
}

impl Default for ViewerResumeState {
    fn default() -> Self {
        let recording_outgoing =
            Arc::new(Mutex::new(None::<mpsc::UnboundedSender<SessionMessage>>));
        let activity = Arc::clone(&recording_outgoing);
        let video_pause = crate::video_pause::VideoPause::default();
        let recording_keeps_video = video_pause.clone();
        Self {
            grant: Default::default(),
            idle: Default::default(),
            idle_disconnect: Default::default(),
            clear_clipboard: Default::default(),
            display_border: Default::default(),
            support_session: Default::default(),
            technician_blocked: Default::default(),
            remote_cursor_hidden: Default::default(),
            wallpaper_hidden: Arc::new(AtomicBool::new(true)),
            session_close_action: Default::default(),
            quality: Default::default(),
            chroma: Default::default(),
            display: Default::default(),
            saved_video: Default::default(),
            audio: Default::default(),
            recording: crate::recording::Recorder::with_activity_callback(move |enabled| {
                if let Some(outgoing) = activity
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .as_ref()
                {
                    let _ = outgoing.send(SessionMessage::SetRecording { enabled });
                }
                recording_keeps_video.set_recording(enabled);
            }),
            recording_outgoing,
            reconnecting: Default::default(),
            progress: Default::default(),
            reconnect_status: Default::default(),
            approval_wait: Default::default(),
            restarting: Default::default(),
            toolbox: Default::default(),
            stored_credentials: Default::default(),
            video_pause,
        }
    }
}

impl ViewerResumeState {
    /// A session's state, with remote audio muted as the viewer last left it.
    pub fn with_audio_muted(muted: bool) -> Self {
        Self {
            audio: meshrmm_audio::PlaybackState::new(muted),
            ..Self::default()
        }
    }

    pub fn load_video_choice(&self, key: &str) {
        let Some(saved) = crate::preferences::SavedVideo::for_key(key) else {
            return;
        };
        *self.quality.lock().unwrap_or_else(|e| e.into_inner()) = saved.choice.quality;
        *self.chroma.lock().unwrap_or_else(|e| e.into_inner()) = saved.choice.chroma;
        self.display
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .monitor = saved.choice.monitor;
        let _ = self.saved_video.set(saved);
    }

    pub fn save_video_choice(&self) {
        let Some(saved) = self.saved_video.get() else {
            return;
        };
        let choice = crate::preferences::VideoChoice {
            quality: *self.quality.lock().unwrap_or_else(|e| e.into_inner()),
            chroma: *self.chroma.lock().unwrap_or_else(|e| e.into_inner()),
            monitor: self
                .display
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .monitor,
        };
        if let Err(error) = saved.save(choice) {
            tracing::warn!(%error, "could not save video preferences");
        }
    }

    /// A session that may do everything.
    #[cfg(test)]
    fn unrestricted() -> Self {
        let state = Self::default();
        *state.grant.lock().unwrap() = meshrmm_protocol::SessionGrant::FULL;
        state
    }

    #[cfg(test)]
    pub(crate) fn audio_muted(&self) -> bool {
        self.audio.muted()
    }

    /// Keeps the window of a connection that failed with `error` up, showing
    /// why it is reconnecting, until the next connection opens its own.
    fn keep_while_reconnecting(&self, active: ActivePresenter, error: &anyhow::Error) {
        let status = self.record_failure(error, std::time::Instant::now());
        active.presenter.set_reconnect_status(Some(status));
        let previous = self
            .reconnecting
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .replace(active);
        if let Some(mut previous) = previous {
            previous.presenter.stop();
        }
    }

    fn reconnect_status(&self) -> std::sync::MutexGuard<'_, Option<ReconnectStatus>> {
        self.reconnect_status
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Records that an attempt failed with `error` and returns the new
    /// status. It is not shown until [`Self::update_reconnect_status`] or
    /// [`Self::keep_while_reconnecting`] passes it on.
    pub fn record_failure(
        &self,
        error: &anyhow::Error,
        now: std::time::Instant,
    ) -> ReconnectStatus {
        let reason = match self.restarting() {
            Some(safe_mode) => crate::reconnect::ReconnectReason::Restarting { safe_mode },
            None => crate::reconnect::classify(error),
        };
        let mut current = self.reconnect_status();
        let status = ReconnectStatus::after_failure(current.as_ref(), reason, now);
        *current = Some(status.clone());
        status
    }

    /// Whether the technician restarted the remote computer, into Safe Mode
    /// or not, and it has not shown its display since.
    pub fn restarting(&self) -> Option<bool> {
        *self
            .restarting
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// The peer that received a restart command will not come back. Keep
    /// the normal grace period on new peers while the device is booting.
    fn restarting_current_peer(&self) -> bool {
        self.restarting().is_some()
            && self
                .attempt_streamed_for(std::time::Instant::now())
                .is_some()
    }

    /// Changes the reconnect status, if there is one, and shows it in the
    /// kept window.
    pub fn update_reconnect_status(&self, update: impl FnOnce(&mut ReconnectStatus)) {
        let status = {
            let mut current = self.reconnect_status();
            let Some(status) = current.as_mut() else {
                return;
            };
            update(status);
            status.clone()
        };
        if let Some(kept) = self
            .reconnecting
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
        {
            kept.presenter.set_reconnect_status(Some(status));
        }
    }

    /// Sets what the kept window shows next: waiting out the backoff, or
    /// attempting to reconnect.
    pub fn set_reconnect_phase(&self, phase: ReconnectPhase) {
        self.update_reconnect_status(|status| status.phase = phase);
    }

    /// Closes the window kept from a lost connection.
    pub fn close_reconnecting_window(&self) {
        let kept = self
            .reconnecting
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(mut kept) = kept {
            kept.presenter.stop();
        }
    }

    /// Ends a recording that is still running once the session is over, and
    /// waits for it to be saved. Returns the notice to show the user.
    pub fn finish_recording(&self) -> Option<String> {
        self.recording.finish(RECORDING_FINISH_TIMEOUT)
    }

    fn progress(&self) -> std::sync::MutexGuard<'_, AttemptProgress> {
        self.progress
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Starts tracking a new connection attempt.
    pub fn begin_attempt(&self) {
        self.progress().begin_attempt();
    }

    /// Whether any attempt has shown the remote display.
    pub fn ever_presented(&self) -> bool {
        self.progress().ever_presented()
    }

    /// How long the current attempt has shown the remote display, if it has.
    pub fn attempt_streamed_for(&self, now: std::time::Instant) -> Option<std::time::Duration> {
        self.progress().attempt_streamed_for(now)
    }

    /// What the session may do. The Agent holds it to the same.
    fn grant(&self) -> meshrmm_protocol::SessionGrant {
        *self.grant.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn idle_disconnect(&self) -> std::sync::MutexGuard<'_, crate::idle_disconnect::IdleDisconnect> {
        self.idle_disconnect
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Restarts the idle time after the technician used the session.
    pub fn note_activity(&self) {
        self.idle_disconnect()
            .note_activity(std::time::Instant::now());
    }

    /// The idle time that has run out, in minutes, once the technician has
    /// been idle that long. Only time with the remote display up counts:
    /// connecting and reconnecting restart the idle time.
    pub fn idle_disconnect_expired(&self, now: std::time::Instant) -> Option<u32> {
        let streaming = self.ever_presented() && self.reconnect_status().is_none();
        let mut idle = self.idle_disconnect();
        if !streaming {
            idle.note_activity(now);
            return None;
        }
        idle.expired(now)
    }

    /// How long, in all, the session waited for its user to accept it.
    pub fn approval_wait(&self) -> std::time::Duration {
        *self
            .approval_wait
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn add_approval_wait(&self, waited: std::time::Duration) {
        *self
            .approval_wait
            .lock()
            .unwrap_or_else(|error| error.into_inner()) += waited;
    }

    pub fn select_background_display(&self) {
        self.display
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .current = Some(meshrmm_protocol::BACKGROUND_DISPLAY_ID);
    }
}

#[cfg(test)]
mod presentation_progress_tests {
    use super::*;
    use crate::reconnect::{Disposition, ReconnectReason};
    use std::time::{Duration, Instant};

    #[test]
    fn failed_decoding_before_the_first_displayed_frame_keeps_the_startup_cap() {
        let (presentation_failure, _) = mpsc::unbounded_channel();
        let progress = Arc::new(Mutex::new(AttemptProgress::default()));
        let now = Instant::now();
        let reconnect_status = Arc::new(Mutex::new(Some(ReconnectStatus::after_failure(
            None,
            ReconnectReason::VideoRestarting,
            now,
        ))));
        let lifecycle = ReceiverLifecycle {
            presentation_failure,
            shutting_down: Default::default(),
            progress: Arc::clone(&progress),
            reconnect_status: Arc::clone(&reconnect_status),
            restarting: Default::default(),
        };
        let error =
            SessionFailure::new(FailureKind::PresentationFailed, "decoder rejected input").into();
        for attempt in 1..=3 {
            progress.lock().unwrap().begin_attempt();
            // Encoded frames may have arrived or been accepted into a queue,
            // but neither operation acknowledges native presentation.
            lifecycle.observe_presentation(None);
            let progress = progress.lock().unwrap();
            assert!(!progress.ever_presented());
            assert_eq!(progress.attempt_streamed_for(now), None);
            assert_eq!(
                crate::reconnect::disposition(
                    &error,
                    progress.ever_presented(),
                    attempt,
                    Duration::from_secs(5)
                ),
                if attempt == 3 {
                    Disposition::GiveUp
                } else {
                    Disposition::Retry
                }
            );
            assert!(reconnect_status.lock().unwrap().is_some());
        }
        lifecycle.observe_presentation(Some(now));
        // Later health polls preserve the actual first presentation time.
        lifecycle.observe_presentation(Some(now + Duration::from_secs(2)));
        assert_eq!(
            progress
                .lock()
                .unwrap()
                .attempt_streamed_for(now + Duration::from_secs(5)),
            Some(Duration::from_secs(5))
        );
        assert!(reconnect_status.lock().unwrap().is_none());
        assert_eq!(
            crate::reconnect::disposition(
                &error,
                progress.lock().unwrap().ever_presented(),
                3,
                Duration::from_secs(70)
            ),
            Disposition::Retry
        );
    }
}

#[cfg(test)]
mod idle_disconnect_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn a_requested_restart_explains_disconnects_until_the_display_returns() {
        let state = ViewerResumeState::default();
        let (presentation_failure, _) = mpsc::unbounded_channel();
        let lifecycle = ReceiverLifecycle {
            presentation_failure,
            shutting_down: Default::default(),
            progress: Arc::clone(&state.progress),
            reconnect_status: Arc::clone(&state.reconnect_status),
            restarting: Arc::clone(&state.restarting),
        };
        let start = Instant::now();
        state.begin_attempt();
        lifecycle.observe_presentation(Some(start));
        assert!(!state.restarting_current_peer());
        *state.restarting.lock().unwrap() = Some(true);
        assert!(state.restarting_current_peer());
        // Frames still arriving before Windows stops do not end the restart.
        lifecycle.observe_presentation(Some(start + Duration::from_secs(1)));
        let lost = anyhow::anyhow!("connection lost");
        assert_eq!(
            state
                .record_failure(&lost, start + Duration::from_secs(2))
                .reason,
            crate::reconnect::ReconnectReason::Restarting { safe_mode: true }
        );
        state.begin_attempt();
        assert!(!state.restarting_current_peer());
        lifecycle.observe_presentation(Some(start + Duration::from_secs(90)));
        assert_eq!(state.restarting(), None);
        assert_eq!(
            state
                .record_failure(&lost, start + Duration::from_secs(91))
                .reason,
            crate::reconnect::classify(&lost)
        );
    }

    #[test]
    fn idle_time_counts_only_while_the_remote_display_is_up() {
        let state = ViewerResumeState::default();
        state
            .idle_disconnect()
            .set_policy(meshrmm_protocol::IdleDisconnectPolicy {
                minutes: Some(5),
                allow_override: true,
            });
        let start = Instant::now();
        let five = Duration::from_secs(5 * 60);
        // Connecting does not count.
        assert_eq!(state.idle_disconnect_expired(start + five), None);
        state.begin_attempt();
        state.progress().mark_frame_presented(start + five);
        assert_eq!(state.idle_disconnect_expired(start + five * 2), Some(5));
        // Neither does reconnecting, and the idle time restarts afterwards.
        state.record_failure(&anyhow::anyhow!("connection lost"), start + five * 2);
        assert_eq!(state.idle_disconnect_expired(start + five * 3), None);
        state.reconnect_status().take();
        assert_eq!(
            state.idle_disconnect_expired(start + five * 4 - Duration::from_secs(1)),
            None
        );
        assert_eq!(state.idle_disconnect_expired(start + five * 4), Some(5));
    }
}
