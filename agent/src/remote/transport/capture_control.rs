use std::sync::{Arc, Mutex};

use meshrmm_protocol::{
    ChromaMode, Codec, DesktopApproval, DesktopApprovalState, DesktopSession, Display, DisplayId,
    HeadlessResolution, SessionMessage, VideoFormat, VideoProfile, VideoQuality, VideoStreamId,
};
use tokio::sync::mpsc;
use webrtc::data_channel::RTCDataChannel;

use super::control_channel::send_control_message;
use super::gate::Offer;
use super::{
    CaptureStartup, ControlCommand, VideoPause, capture_cursor_for_session, lock_streamer,
};
use crate::remote::bitrate::{EncodeTarget, EncoderStatus, RatePlan, carried_network_rate};
use crate::remote::connection_approval::desktops::{Consent, Desktop, NotAccepted, Standing};
use crate::remote::connection_approval::{Answer, Answered, Asking};
use crate::remote::platform::{Access, ScreenStreamer, StartedScreen};
use crate::remote::sender_failure::{initial_start_error, profile_start_error};
use crate::remote::video::LatestFrameSlot;

const DESKTOP_LIFECYCLE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);
const DESKTOP_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);
/// How often it is checked that a desktop whose user is asked is still theirs.
const ASKING_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

pub(super) fn profile_candidates(
    profiles: &[VideoProfile],
    requested_chroma: ChromaMode,
    rejected: &[VideoProfile],
) -> Vec<VideoProfile> {
    let mut candidates = Vec::new();
    for chroma in [requested_chroma, ChromaMode::Yuv420] {
        for codec in [Codec::H265, Codec::H264] {
            let profile = VideoProfile { codec, chroma };
            if profiles.contains(&profile)
                && !rejected.contains(&profile)
                && !candidates.contains(&profile)
            {
                candidates.push(profile);
            }
        }
    }
    candidates
}

/// What the session asks of the video: the profiles the viewer can decode,
/// the chroma and quality the person chose, and the profiles the viewer
/// could not present. A rejection lasts until the person asks for another
/// chroma or the viewer connects again; the same choice sent again changes
/// nothing, so it cannot bring a rejected profile back.
pub(super) struct ProfileSelection {
    viewer_profiles: Vec<VideoProfile>,
    chroma: ChromaMode,
    /// None until the viewer has sent its capabilities.
    quality: Option<VideoQuality>,
    rejected: Vec<VideoProfile>,
}

impl ProfileSelection {
    /// The bootstrap profile the stream starts with, before the viewer
    /// has said what it can decode.
    pub(super) fn new(bootstrap: VideoProfile) -> Self {
        Self {
            viewer_profiles: vec![bootstrap],
            chroma: ChromaMode::Yuv420,
            quality: None,
            rejected: Vec::new(),
        }
    }

    /// A viewer's capabilities on connect, which start the choice over.
    pub(super) fn negotiate(
        &mut self,
        profiles: Vec<VideoProfile>,
        quality: VideoQuality,
        chroma: ChromaMode,
    ) {
        self.viewer_profiles = profiles;
        self.chroma = chroma;
        self.quality = Some(quality);
        self.rejected.clear();
    }

    /// The person chose `chroma`. False when it is the chroma already asked
    /// for: then nothing changes.
    pub(super) fn choose_chroma(&mut self, chroma: ChromaMode) -> bool {
        if chroma == self.chroma {
            return false;
        }
        self.chroma = chroma;
        self.rejected.clear();
        true
    }

    /// The person chose `quality`. False when it is the quality already
    /// asked for: then nothing changes. A rejection stays: the quality
    /// changes the bitrate, not which profiles the viewer can present.
    pub(super) fn choose_quality(&mut self, quality: VideoQuality) -> bool {
        if self.quality == Some(quality) {
            return false;
        }
        self.quality = Some(quality);
        true
    }

    /// The viewer could not present `profile`.
    pub(super) fn reject(&mut self, profile: VideoProfile) {
        if !self.rejected.contains(&profile) {
            self.rejected.push(profile);
        }
    }

    pub(super) fn chroma(&self) -> ChromaMode {
        self.chroma
    }

    /// The profiles to try, best first.
    pub(super) fn candidates(&self) -> Vec<VideoProfile> {
        profile_candidates(&self.viewer_profiles, self.chroma, &self.rejected)
    }
}

fn start_first_profile(
    streamer: &Arc<Mutex<Box<dyn ScreenStreamer>>>,
    display_id: DisplayId,
    stream_id: VideoStreamId,
    slot: &Arc<LatestFrameSlot>,
    candidates: &[VideoProfile],
) -> anyhow::Result<StartedScreen> {
    let mut failures = Vec::new();
    for profile in candidates {
        let result = {
            let mut streamer = lock_streamer(streamer)?;
            streamer.set_codec(profile.codec);
            streamer.set_chroma(profile.chroma);
            streamer.start(Some(display_id), stream_id, Arc::clone(slot))
        };
        match result {
            Ok(started) => return Ok(started),
            // Another profile would not be accepted either.
            Err(error) if error.is::<NotAccepted>() => return Err(error),
            Err(error) => {
                tracing::warn!(?profile, error = ?error, "encoder profile unavailable");
                failures.push((*profile, error));
            }
        }
    }
    Err(profile_start_error(failures))
}

pub(super) async fn run_capture_control(
    streamer: Arc<Mutex<Box<dyn ScreenStreamer>>>,
    slot: Arc<LatestFrameSlot>,
    control_channel: Arc<RTCDataChannel>,
    startup: CaptureStartup,
    mut commands: mpsc::Receiver<ControlCommand>,
    started_tx: tokio::sync::oneshot::Sender<anyhow::Result<StartedScreen>>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let stream_id = VideoStreamId(1);
    let CaptureStartup {
        encoder_status,
        initial_display,
        offer,
        consent,
        session_close,
        video_pause,
    } = startup;
    // Each connection starts at the Agent's configured rate and adapts
    // again; capture control sets the stream's plan once it knows the size.
    let started = lock_streamer(&streamer)?.start(initial_display, stream_id, Arc::clone(&slot));
    let started = match started {
        Ok(started) => StartedScreen {
            displays: offer.of(started.displays),
            ..started
        },
        Err(error) => {
            let _ = started_tx.send(Err(initial_start_error(error)));
            return Ok(());
        }
    };
    let format = started.format;
    let active_profile = format.profile();
    let configured = running_target(format);
    let quality = VideoQuality::default();
    let plan = RatePlan::new(
        quality,
        (format.source_width, format.source_height),
        configured.frames_per_second,
        configured.bits_per_second,
    );
    let mut capture = CaptureControl {
        streamer,
        slot,
        control_channel,
        encoder_status,
        offer,
        consent,
        asking: None,
        held: false,
        told_refused: None,
        stream_id,
        displays: started.displays.clone(),
        active_display: started.active_display.clone(),
        format,
        configured,
        quality,
        target: plan.target(None),
        plan,
        network: None,
        running_bitrate: format.bitrate_bits_per_second,
        frame_rate_cap: None,
        active_profile,
        selection: ProfileSelection::new(active_profile),
        capture_cursor: true,
        recording: false,
        viewer_controls_input: false,
        capture_running: true,
        capture_unavailable_since: None,
        capture_retry_after: std::time::Instant::now(),
        paused: false,
        video_pause,
    };
    capture.encoder_status.set_plan(capture.plan.clone());
    lock_streamer(&capture.streamer)?.set_encoding(capture.target);
    capture.follow_plan_live();
    let _ = started_tx.send(Ok(started));
    let mut desktop_interval = tokio::time::interval(DESKTOP_LIFECYCLE_INTERVAL);
    desktop_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if *stop.borrow() {
            return Ok(());
        }
        if capture.held {
            session_close.clear_target();
        } else {
            session_close.set_target(&capture.active_display.session);
        }
        // Live CodecAPI bitrate changes are unsafe on HEVC hardware encoders.
        capture.encoder_status.publish(
            EncodeTarget {
                bits_per_second: capture.running_bitrate,
                ..running_target(capture.format)
            },
            capture.live_bitrate(),
            capture.recording,
        );
        tokio::select! {
            biased;
            _ = stop.changed() => return Ok(()),
            command = commands.recv() => {
                let Some(command) = command else { return Ok(()); };
                capture.apply(command).await?;
            }
            answered = answer(&mut capture.asking) => capture.answered(answered).await?,
            _ = desktop_interval.tick() => capture.poll_desktop().await?,
        }
    }
}

/// A prompt on a desktop the session is about to show.
struct AskingUser {
    asking: Asking,
    desktop: Desktop,
    /// The display the viewer picked there, or `None` for the desktop the
    /// session shows already, once it is another user's.
    display: Option<Display>,
    checked: std::time::Instant,
}

/// The answer of the user being asked, if one is.
async fn answer(asking: &mut Option<AskingUser>) -> Answered {
    match asking {
        Some(user) => user.asking.answer().await,
        None => std::future::pending().await,
    }
}

/// The bitrate, frame rate and scale a stream started at.
fn running_target(format: VideoFormat) -> EncodeTarget {
    EncodeTarget {
        bits_per_second: format.bitrate_bits_per_second,
        frames_per_second: u32::from(format.frames_per_second),
        scale_percent: crate::remote::bitrate::plan_scale(format.scale_percent()),
    }
}

struct CaptureControl {
    streamer: Arc<Mutex<Box<dyn ScreenStreamer>>>,
    slot: Arc<LatestFrameSlot>,
    control_channel: Arc<RTCDataChannel>,
    encoder_status: Arc<EncoderStatus>,
    offer: Offer,
    /// What each desktop's user answered, when they are asked.
    consent: Option<Arc<Consent>>,
    /// The user being asked, one at a time.
    asking: Option<AskingUser>,
    /// The desktop to show is somebody's who has not accepted the session,
    /// so nothing is captured until they do or the viewer picks another.
    held: bool,
    /// The held desktop the viewer was told is refused.
    told_refused: Option<Desktop>,
    stream_id: VideoStreamId,
    /// The displays the viewer may choose from.
    displays: Vec<Display>,
    active_display: Display,
    format: VideoFormat,
    /// The Agent's configured bitrate and frame rate: the most any plan uses.
    configured: EncodeTarget,
    quality: VideoQuality,
    /// The stream's plan, from the quality and the picture size.
    plan: RatePlan,
    /// What the next start runs the encoder at.
    target: EncodeTarget,
    /// The rate the network holds the session to, or None at the ceiling.
    network: Option<u32>,
    /// The bitrate the encoder runs at now, live changes included.
    running_bitrate: u32,
    /// The highest frame rate the encoder ran at when asked for more.
    frame_rate_cap: Option<u32>,
    active_profile: VideoProfile,
    selection: ProfileSelection,
    capture_cursor: bool,
    recording: bool,
    viewer_controls_input: bool,
    capture_running: bool,
    capture_unavailable_since: Option<std::time::Instant>,
    capture_retry_after: std::time::Instant,
    /// The viewer shows no video, so capture is stopped until it does; see
    /// [`ScreenStreamer::pause`].
    paused: bool,
    video_pause: Arc<tokio::sync::watch::Sender<VideoPause>>,
}

impl CaptureControl {
    async fn apply(&mut self, command: ControlCommand) -> anyhow::Result<()> {
        match command {
            ControlCommand::VideoPaused(paused) => self.set_paused(paused).await?,
            // A paused stream has no encoder; the stream that resumes it
            // starts with its keyframe.
            ControlCommand::Keyframe if self.paused => {}
            ControlCommand::Keyframe => {
                if let Err(error) = lock_streamer(&self.streamer)?.request_keyframe() {
                    tracing::warn!(error = %error, "could not request a keyframe while the desktop is changing");
                }
            }
            ControlCommand::Bitrate(value) => self.set_adaptive_bitrate(value)?,
            ControlCommand::Restart(target) => self.restart_at(target).await?,
            ControlCommand::Quality(quality) => {
                if self.selection.choose_quality(quality) {
                    self.apply_quality(quality, None).await?;
                } else {
                    tracing::info!(?quality, "video quality selection is already in force");
                }
            }
            ControlCommand::ViewerCapabilities {
                profiles,
                quality,
                chroma,
                headless_resolution,
            } => {
                self.selection.negotiate(profiles, quality, chroma);
                self.apply_quality(quality, Some(headless_resolution))
                    .await?;
            }
            ControlCommand::HeadlessResolution(resolution) => {
                self.apply_headless_resolution(resolution).await?;
            }
            ControlCommand::DisplayBorder(enabled) => {
                let result = lock_streamer(&self.streamer)?.set_display_border(enabled);
                if let Err(error) = result {
                    send_control_message(
                        &self.control_channel,
                        SessionMessage::MaintenanceError {
                            reason: format!("Display border: {error:#}"),
                        },
                    )
                    .await?;
                }
            }
            ControlCommand::CursorCapture(enabled) => {
                self.capture_cursor = enabled;
                tracing::info!(enabled, "viewer cursor capture selection applied");
                self.update_cursor_capture().await?;
            }
            ControlCommand::Recording(enabled) => {
                self.recording = enabled;
                self.update_cursor_capture().await?;
            }
            ControlCommand::InputOwnership(enabled) => {
                self.viewer_controls_input = enabled;
                self.update_cursor_capture().await?;
            }
            ControlCommand::Chroma(chroma) => self.apply_chroma(chroma).await?,
            ControlCommand::VideoProfileRejected { profile, reason } => {
                self.reject_profile(profile, reason).await?;
            }
            ControlCommand::SelectDisplay(display_id) => self.select_display(display_id).await?,
            _ => {}
        }
        Ok(())
    }

    fn candidates(&self) -> Vec<VideoProfile> {
        self.selection.candidates()
    }

    fn start(
        &self,
        display_id: DisplayId,
        candidates: &[VideoProfile],
    ) -> anyhow::Result<StartedScreen> {
        start_first_profile(
            &self.streamer,
            display_id,
            self.stream_id,
            &self.slot,
            candidates,
        )
    }

    /// Starts a stream on the display shown, unless its desktop is somebody's
    /// who has not accepted the session: it then waits for them.
    async fn restart(&mut self, candidates: &[VideoProfile]) -> anyhow::Result<()> {
        match self.start(self.active_display.id, candidates) {
            Ok(started) => self.resume(started).await,
            Err(error) => self.hold(error).await,
        }
    }

    /// Goes on without a picture when `error` is that the desktop's user has
    /// not accepted the session, asking them unless they were. Any other
    /// error is returned.
    async fn hold(&mut self, error: anyhow::Error) -> anyhow::Result<()> {
        let NotAccepted(desktop) = error.downcast()?;
        if !self.held {
            tracing::info!(
                session = %desktop.session.label(),
                "the desktop to show is somebody's who has not accepted the session; showing nothing"
            );
            self.held = true;
            self.mark_unavailable();
            self.next_stream();
        }
        self.capture_retry_after = std::time::Instant::now() + DESKTOP_RETRY_INTERVAL;
        if self.asking.is_none() && desktop.owner.is_some() {
            self.seek_acceptance(desktop, None).await;
        }
        Ok(())
    }

    /// Asks `desktop`'s user before `display` there is shown, or tells the
    /// viewer that they refused already.
    async fn seek_acceptance(&mut self, desktop: Desktop, display: Option<Display>) {
        let Some(consent) = self.consent.clone() else {
            return;
        };
        match desktop.owner.as_ref().map(|owner| consent.standing(owner)) {
            Some(Standing::Allowed) => {}
            Some(Standing::Refused(answer)) => self.tell_refused(desktop, display, answer).await,
            Some(Standing::Ask) | None => {
                self.stop_asking().await;
                let asking = consent.ask(desktop.session.clone());
                tracing::info!(
                    session = %desktop.session.label(),
                    "asking the desktop's user before it is shown"
                );
                self.tell(
                    &desktop.session,
                    DesktopApprovalState::Waiting {
                        remaining_seconds: asking.remaining_seconds(),
                        refuse_unanswered: asking.refuses_unanswered(),
                    },
                )
                .await;
                self.asking = Some(AskingUser {
                    asking,
                    desktop,
                    display,
                    checked: std::time::Instant::now(),
                });
            }
        }
    }

    /// Closes the prompt that is open, if one is.
    async fn stop_asking(&mut self) {
        if let Some(user) = self.asking.take() {
            tracing::info!(
                session = %user.desktop.session.label(),
                "no longer asking the desktop's user"
            );
            self.tell(&user.desktop.session, DesktopApprovalState::Over)
                .await;
        }
    }

    /// Tells the viewer that `desktop`'s user refused the session: each time
    /// it picks a `display` there, but once of the desktop it shows already.
    async fn tell_refused(&mut self, desktop: Desktop, display: Option<Display>, answer: Answer) {
        if display.is_none() {
            if self.told_refused.as_ref() == Some(&desktop) {
                return;
            }
            self.told_refused = Some(desktop.clone());
        }
        let state = match answer {
            Answer::Unanswered => DesktopApprovalState::Unanswered,
            _ => DesktopApprovalState::Declined,
        };
        self.tell(&desktop.session, state).await;
    }

    /// A viewer that can't be told is on its way out, which the connection
    /// notices by itself.
    async fn tell(&self, session: &DesktopSession, state: DesktopApprovalState) {
        let message = SessionMessage::DesktopApproval(DesktopApproval {
            session: session.clone(),
            state,
        });
        if let Err(error) = send_control_message(&self.control_channel, message).await {
            tracing::warn!(%error, "could not tell the viewer how a desktop's approval stands");
        }
    }

    /// The user being asked answered, or the policy did for them.
    async fn answered(&mut self, answered: Answered) -> anyhow::Result<()> {
        let (Some(consent), Some(user)) = (self.consent.clone(), self.asking.take()) else {
            return Ok(());
        };
        let Answered { decision, owner } = answered;
        // Nobody else took the desktop since the check before, or the answer
        // is not theirs.
        let asked = user.desktop.owner.as_ref();
        let owner = owner.filter(|owner| asked.is_none_or(|asked| asked == owner));
        let answer = decision.answer(&consent.approval().prompt().question);
        let session = user.desktop.session.clone();
        tracing::info!(session = %session.label(), ?decision, ?answer, "desktop approval answered");
        consent.record(&session, owner, answer);
        if answer != Answer::Accepted {
            self.tell_refused(user.desktop, user.display, answer).await;
            return Ok(());
        }
        self.tell(&session, DesktopApprovalState::Over).await;
        self.show_accepted(user.display).await
    }

    /// Shows the desktop whose user accepted the session.
    async fn show_accepted(&mut self, display: Option<Display>) -> anyhow::Result<()> {
        match display {
            // Its user may have changed again meanwhile.
            Some(display) => self.select_display(display.id).await,
            None if self.capture_running || self.paused => Ok(()),
            None => self.retry_capture().await,
        }
    }

    /// Checks that the user being asked still has the desktop, and that it
    /// is still theirs to answer for.
    async fn check_asking(&mut self) -> anyhow::Result<()> {
        let Some(user) = &mut self.asking else {
            return Ok(());
        };
        if user.checked.elapsed() < ASKING_CHECK_INTERVAL {
            return Ok(());
        }
        user.checked = std::time::Instant::now();
        let display_id = user
            .display
            .as_ref()
            .map_or(self.active_display.id, |display| display.id);
        let access = lock_streamer(&self.streamer)?.access(display_id);
        match access {
            // Whose it is can't always be told in the middle of a sign-in.
            Access::Ask(desktop)
                if desktop.owner.is_none() || desktop.owner == user.desktop.owner =>
            {
                Ok(())
            }
            Access::Ask(desktop) if user.desktop.owner.is_none() => {
                user.desktop = desktop;
                Ok(())
            }
            // The help request the session was started from allows it now.
            Access::Allowed => {
                let display = user.display.clone();
                self.stop_asking().await;
                self.show_accepted(display).await
            }
            // Somebody else has the desktop, or nobody has it any more.
            Access::Ask(_) | Access::Refused(_) | Access::Gone => {
                let display = user.display.clone();
                self.stop_asking().await;
                match display {
                    Some(display) => self.select_display(display.id).await,
                    // The next retry finds out what to do about it.
                    None => Ok(()),
                }
            }
        }
    }

    fn next_stream(&mut self) {
        self.slot.clear();
        self.stream_id = VideoStreamId(self.stream_id.0.wrapping_add(1).max(1));
    }

    /// Ends the stream for a restart with new settings on the same display.
    /// The Windows service's helper keeps running and restarts its encoder.
    fn end_stream(&mut self) -> anyhow::Result<()> {
        lock_streamer(&self.streamer)?.end_stream()?;
        self.next_stream();
        Ok(())
    }

    fn mark_unavailable(&mut self) {
        self.capture_running = false;
        self.capture_unavailable_since = Some(std::time::Instant::now());
        self.capture_retry_after = std::time::Instant::now();
    }

    /// Stops capture while the viewer shows no video, and starts a new stream
    /// as soon as it shows it again. Nothing restarts capture while paused:
    /// what the viewer changes meanwhile applies to the stream that resumes.
    async fn set_paused(&mut self, paused: bool) -> anyhow::Result<()> {
        if paused == self.paused {
            return Ok(());
        }
        self.paused = paused;
        self.video_pause.send_modify(|state| {
            state.paused = paused;
            state.pauses += u64::from(paused);
        });
        if !paused {
            tracing::info!(
                stream_id = self.stream_id.0,
                "the viewer shows the video again; resuming capture"
            );
            // Now rather than at the next desktop check. A start that fails
            // is retried as any other is.
            self.mark_unavailable();
            return self.retry_capture().await;
        }
        // Capture that is not running may still have a helper to idle.
        if let Err(error) = lock_streamer(&self.streamer)?.pause() {
            // The start that resumes replaces whatever did not pause.
            tracing::warn!(error = ?error, "capture did not pause cleanly");
        }
        // Nothing of the paused stream goes out, and the next is another.
        self.next_stream();
        self.capture_running = false;
        self.capture_unavailable_since = None;
        tracing::info!(
            stream_id = self.stream_id.0,
            "the viewer shows no video; paused capture"
        );
        Ok(())
    }

    fn adopt(&mut self, started: StartedScreen) {
        self.displays = self.offer.of(started.displays);
        self.active_display = started.active_display;
        let profile = started.format.profile();
        // The plan follows the picture's full size; a stream the plan scaled
        // down keeps it.
        let size_changed = (self.format.source_width, self.format.source_height)
            != (started.format.source_width, started.format.source_height);
        let running = running_target(started.format);
        // An encoder that runs slower than it was asked to (software
        // encoders run at most 30 frames a second) caps the plan until the
        // profile changes.
        let cap = if profile != self.active_profile {
            None
        } else if running.frames_per_second < self.target.frames_per_second {
            Some(running.frames_per_second)
        } else {
            self.frame_rate_cap
        };
        self.active_profile = profile;
        self.format = started.format;
        self.running_bitrate = running.bits_per_second;
        if size_changed || cap != self.frame_rate_cap {
            self.frame_rate_cap = cap;
            self.replan();
            self.follow_plan_live();
        }
    }

    fn live_bitrate(&self) -> bool {
        self.format.codec != Codec::H265
    }

    /// Makes the plan from the quality, the picture size and the configured
    /// limits, and carries the network rate over into it.
    fn replan(&mut self) {
        let frame_rate = self
            .frame_rate_cap
            .map_or(self.configured.frames_per_second, |cap| {
                cap.min(self.configured.frames_per_second)
            });
        self.plan = RatePlan::new(
            self.quality,
            (self.format.source_width, self.format.source_height),
            frame_rate,
            self.configured.bits_per_second,
        );
        self.network = carried_network_rate(self.network, self.plan.range());
        self.target = self.plan.target(self.network);
        self.encoder_status.set_plan(self.plan.clone());
        if let Ok(mut streamer) = lock_streamer(&self.streamer) {
            streamer.set_encoding(self.target);
        }
        tracing::info!(
            quality = ?self.quality,
            ceiling_bits_per_second = self.plan.ceiling(),
            floor_bits_per_second = self.plan.range().minimum,
            bits_per_second = self.target.bits_per_second,
            frames_per_second = self.target.frames_per_second,
            scale_percent = self.target.scale_percent,
            "video rate plan"
        );
    }

    /// Moves a running encoder that changes bitrate live to the target's
    /// bitrate; any other change waits for the next restart.
    fn follow_plan_live(&mut self) {
        if !self.capture_running
            || self.paused
            || !self.live_bitrate()
            || self.running_bitrate == self.target.bits_per_second
        {
            return;
        }
        match lock_streamer(&self.streamer)
            .and_then(|mut streamer| streamer.set_adaptive_bitrate(self.target.bits_per_second))
        {
            Ok(()) => self.running_bitrate = self.target.bits_per_second,
            Err(error) => {
                tracing::warn!(error = %error, "could not set bitrate while the desktop is changing")
            }
        }
    }

    async fn resume(&mut self, started: StartedScreen) -> anyhow::Result<()> {
        self.adopt(started);
        self.capture_running = true;
        self.capture_unavailable_since = None;
        self.shown().await;
        self.send_configuration().await
    }

    /// Capture shows the display: nobody is waited for to show it.
    async fn shown(&mut self) {
        self.held = false;
        self.told_refused = None;
        if self
            .asking
            .as_ref()
            .is_some_and(|user| user.display.is_none())
        {
            self.stop_asking().await;
        }
    }

    async fn send_configuration(&self) -> anyhow::Result<()> {
        send_control_message(
            &self.control_channel,
            SessionMessage::DisplayConfiguration {
                displays: self.displays.clone(),
                active_display_id: self.active_display.id,
                stream_id: self.stream_id,
                format: self.format,
            },
        )
        .await
    }

    /// A network rate from the sender for an encoder that changes bitrate
    /// live. A restart of capture carries on at this rate.
    fn set_adaptive_bitrate(&mut self, value: u32) -> anyhow::Result<()> {
        // A queued adjustment from before a plan change must never take
        // the encoder outside the new plan.
        let range = self.plan.range();
        let value = value.clamp(range.minimum, range.maximum);
        self.network = (value < range.maximum).then_some(value);
        self.target.bits_per_second = value;
        lock_streamer(&self.streamer)?.set_encoding(self.target);
        // Several hardware HEVC MFTs accept the CodecAPI call and then
        // terminate asynchronously on the next frame, so HEVC changes
        // bitrate only by restarting (`restart_at`). With no encoder
        // running, the stream that resumes starts at this rate.
        self.follow_plan_live();
        Ok(())
    }

    /// Restarts the encoder at another frame rate or scale, or at another
    /// bitrate when it cannot change bitrate live.
    async fn restart_at(&mut self, target: EncodeTarget) -> anyhow::Result<()> {
        let range = self.plan.range();
        let bits_per_second = target.bits_per_second.clamp(range.minimum, range.maximum);
        self.network = (bits_per_second < range.maximum).then_some(bits_per_second);
        let previous = running_target(self.format);
        self.target = EncodeTarget {
            bits_per_second,
            frames_per_second: target.frames_per_second.max(1),
            scale_percent: target.scale_percent,
        };
        lock_streamer(&self.streamer)?.set_encoding(self.target);
        if !self.capture_running || self.paused {
            return Ok(());
        }
        let restart = self.target.shape() != previous.shape()
            || (!self.live_bitrate() && self.target.bits_per_second != previous.bits_per_second);
        if !restart {
            self.follow_plan_live();
            return Ok(());
        }
        self.end_stream()?;
        let candidates = self.candidates();
        match self.start(self.active_display.id, &candidates) {
            Ok(started) => {
                self.resume(started).await?;
                tracing::info!(
                    previous_bits_per_second = previous.bits_per_second,
                    previous_frames_per_second = previous.frames_per_second,
                    previous_scale_percent = previous.scale_percent,
                    bits_per_second = self.format.bitrate_bits_per_second,
                    frames_per_second = self.format.frames_per_second,
                    width = self.format.width,
                    height = self.format.height,
                    active_profile = ?self.active_profile,
                    stream_id = self.stream_id.0,
                    "restarted the video encoder at a new rate"
                );
            }
            Err(error) => {
                if let Err(error) = self.hold(error).await {
                    // A rate change must never end the session; the desktop
                    // lifecycle retries the start.
                    self.mark_unavailable();
                    tracing::warn!(error = ?error, ?self.target, "video encoder did not restart at a new rate; retrying");
                }
            }
        }
        Ok(())
    }

    async fn apply_quality(
        &mut self,
        quality: VideoQuality,
        headless_resolution: Option<HeadlessResolution>,
    ) -> anyhow::Result<()> {
        self.quality = quality;
        self.replan();
        let mut capture_changed = false;
        if let Some(resolution) = headless_resolution {
            capture_changed |= lock_streamer(&self.streamer)?.set_headless_resolution(resolution);
        }
        if self.paused {
            // The stream that resumes starts with these settings.
            return Ok(());
        }
        let candidates = self.candidates();
        let running = running_target(self.format);
        if self.capture_running
            && !capture_changed
            && candidates.first() == Some(&self.active_profile)
            && self.target.shape() == running.shape()
            && (self.live_bitrate() || self.target.bits_per_second == running.bits_per_second)
        {
            self.follow_plan_live();
            // Echo the settled configuration even when no
            // restart is needed. The viewer deliberately does
            // not paint the mandatory bootstrap profile until
            // capability negotiation has completed.
            self.send_configuration().await?;
            tracing::info!(
                active_profile = ?self.active_profile,
                ?quality,
                requested_chroma = ?self.selection.chroma(),
                "video quality/profile selection retained active configuration"
            );
            return Ok(());
        }

        self.end_stream()?;
        self.restart(&candidates).await?;
        tracing::info!(
            active_profile = ?self.active_profile,
            ?quality,
            bits_per_second = self.format.bitrate_bits_per_second,
            frames_per_second = self.format.frames_per_second,
            "video quality/profile selection applied"
        );
        Ok(())
    }

    async fn apply_headless_resolution(
        &mut self,
        resolution: HeadlessResolution,
    ) -> anyhow::Result<()> {
        let restart = lock_streamer(&self.streamer)?.set_headless_resolution(resolution);
        tracing::info!(
            width = resolution.width,
            height = resolution.height,
            restart,
            "viewer headless resolution applied"
        );
        if !restart || !self.capture_running {
            return Ok(());
        }
        self.end_stream()?;
        let candidates = self.candidates();
        match self.start(self.active_display.id, &candidates) {
            Ok(started) => self.resume(started).await?,
            Err(error) => {
                if let Err(error) = self.hold(error).await {
                    // The desktop lifecycle retries the start.
                    self.mark_unavailable();
                    tracing::warn!(error = ?error, "capture did not restart on the resized virtual display; retrying");
                }
            }
        }
        Ok(())
    }

    async fn update_cursor_capture(&mut self) -> anyhow::Result<()> {
        let update = lock_streamer(&self.streamer)?.set_cursor_capture(capture_cursor_for_session(
            self.capture_cursor,
            self.viewer_controls_input,
            self.recording,
        ));
        match update {
            // The stream that resumes captures with the new setting.
            Ok(_) if self.paused => {}
            Ok(false) => {}
            Err(error) => tracing::warn!(
                %error,
                "could not update cursor capture while the desktop is changing"
            ),
            Ok(true) => {
                // The console-mode WGC backend needs its existing
                // reconfiguration path; service capture updates in place.
                self.end_stream()?;
                let candidates = self.candidates();
                self.restart(&candidates).await?;
            }
        }
        Ok(())
    }

    async fn apply_chroma(&mut self, chroma: ChromaMode) -> anyhow::Result<()> {
        if !self.selection.choose_chroma(chroma) {
            tracing::info!(?chroma, "chroma selection is already in force");
            return Ok(());
        }
        let candidates = self.candidates();
        if candidates.first() == Some(&self.active_profile) {
            tracing::info!(
                active_profile = ?self.active_profile,
                requested_chroma = ?self.selection.chroma(),
                "chroma selection retained active profile"
            );
            return Ok(());
        }
        if self.paused {
            // The stream that resumes starts with the best profile.
            return Ok(());
        }
        self.end_stream()?;
        self.restart(&candidates).await?;
        tracing::info!(
            active_profile = ?self.active_profile,
            requested_chroma = ?self.selection.chroma(),
            "viewer chroma selection applied"
        );
        Ok(())
    }

    async fn reject_profile(
        &mut self,
        profile: VideoProfile,
        reason: String,
    ) -> anyhow::Result<()> {
        if profile != self.active_profile {
            tracing::warn!(
                ?profile,
                reason,
                "viewer rejected an inactive video profile"
            );
            return Ok(());
        }
        self.selection.reject(profile);
        tracing::warn!(
            ?profile,
            reason,
            "viewer rejected video profile; trying fallback"
        );
        if self.paused {
            return Ok(());
        }
        let candidates = self.candidates();
        self.end_stream()?;
        self.restart(&candidates).await
    }

    async fn select_display(&mut self, display_id: DisplayId) -> anyhow::Result<()> {
        if display_id == self.active_display.id && self.capture_running {
            self.stop_asking().await;
            return Ok(());
        }
        let Some(selected) = self
            .displays
            .iter()
            .find(|display| display.id == display_id)
            .cloned()
        else {
            tracing::warn!(
                display_id = display_id.0,
                "viewer requested an unavailable display"
            );
            return Ok(());
        };
        if let Some(user) = &mut self.asking
            && user.desktop.session == selected.session
        {
            // Another of the displays its user is being asked about.
            match &mut user.display {
                Some(display) => *display = selected,
                None => self.active_display = selected,
            }
            return Ok(());
        }
        self.stop_asking().await;
        let access = lock_streamer(&self.streamer)?.access(selected.id);
        match access {
            Access::Allowed => {}
            Access::Ask(desktop) => {
                self.seek_acceptance(desktop, Some(selected)).await;
                return Ok(());
            }
            Access::Refused(answer) => {
                let desktop = Desktop {
                    session: selected.session.clone(),
                    owner: None,
                };
                self.tell_refused(desktop, Some(selected), answer).await;
                return Ok(());
            }
            Access::Gone => {
                self.tell_not_started(&selected.session, "it is no longer there")
                    .await;
                return Ok(());
            }
        }
        if self.paused {
            // The stream that resumes shows it.
            self.active_display = selected;
            return Ok(());
        }
        let switch_started = std::time::Instant::now();
        self.capture_running = false;
        self.capture_unavailable_since = Some(std::time::Instant::now());
        self.next_stream();
        let candidates = self.candidates();
        let restart = lock_streamer(&self.streamer)?.switch_display(
            selected.id,
            self.stream_id,
            Arc::clone(&self.slot),
        );
        let restart = match restart {
            Ok(started) => Ok(started),
            Err(error) => {
                tracing::warn!(
                    ?error,
                    "fast display switch failed; retrying supported profiles"
                );
                lock_streamer(&self.streamer)?.stop()?;
                self.start(selected.id, &candidates)
            }
        };
        match restart {
            Ok(started) => {
                self.resume(started).await?;
                tracing::info!(switch_ms = switch_started.elapsed().as_millis(), display_id = self.active_display.id.0, display_name = %self.active_display.name, stream_id = self.stream_id.0, "remote display switched");
            }
            Err(error) => {
                self.recover_failed_switch(selected, &candidates, error)
                    .await?
            }
        }
        Ok(())
    }

    async fn recover_failed_switch(
        &mut self,
        selected: Display,
        candidates: &[VideoProfile],
        error: anyhow::Error,
    ) -> anyhow::Result<()> {
        if selected.session != self.active_display.session {
            // A failed session switch must not strand the viewer
            // on a blank desktop or silently inject console input.
            match error.downcast() {
                Ok(NotAccepted(desktop)) => {
                    self.restart(candidates).await?;
                    self.seek_acceptance(desktop, Some(selected)).await;
                }
                Err(error) => {
                    self.tell_not_started(&selected.session, &format!("{error:#}"))
                        .await;
                    self.restart(candidates).await?;
                }
            }
        } else {
            self.active_display = selected;
            let Err(error) = self.hold(error).await else {
                return Ok(());
            };
            self.capture_retry_after = std::time::Instant::now() + DESKTOP_RETRY_INTERVAL;
            tracing::warn!(error = ?error, "display switch is waiting for an interactive desktop");
        }
        Ok(())
    }

    async fn tell_not_started(&self, session: &DesktopSession, reason: &str) {
        let message = SessionMessage::MaintenanceError {
            reason: format!("{} session could not start: {reason}", session.label()),
        };
        if let Err(error) = send_control_message(&self.control_channel, message).await {
            tracing::warn!(%error, "could not tell the viewer that a session did not start");
        }
    }

    async fn poll_desktop(&mut self) -> anyhow::Result<()> {
        self.check_asking().await?;
        if self.paused {
            return self.poll_paused().await;
        }
        if self.capture_running {
            let capture_ended = lock_streamer(&self.streamer)?.poll_ended();
            if let Some(capture_result) = capture_ended {
                if let Err(error) = capture_result {
                    let Err(error) = self.hold(error).await else {
                        return Ok(());
                    };
                    tracing::warn!(error = ?error, stream_id = self.stream_id.0, active_profile = ?self.active_profile, ceiling_bits_per_second = self.plan.ceiling(), "visible desktop changed; restarting capture");
                } else {
                    tracing::warn!(stream_id = self.stream_id.0, active_profile = ?self.active_profile, ceiling_bits_per_second = self.plan.ceiling(), "desktop capture helper stopped; replacing it");
                }
                self.mark_unavailable();
                self.next_stream();
            } else if let Some(catalog) = self.take_catalog()? {
                send_control_message(&self.control_channel, catalog).await?;
            }
        } else if self.held
            && let Some(catalog) = self.take_catalog()?
        {
            send_control_message(&self.control_channel, catalog).await?;
        }
        if !self.capture_running && std::time::Instant::now() >= self.capture_retry_after {
            self.retry_capture().await?;
        }
        Ok(())
    }

    /// The desktop check while paused. The session still follows the
    /// desktop: a helper that ends, a viewed session that ends or a console
    /// another session takes is let go now, and the display list stays
    /// current. Nothing starts capture until the viewer shows the video.
    async fn poll_paused(&mut self) -> anyhow::Result<()> {
        let ended = lock_streamer(&self.streamer)?.poll_ended();
        if let Some(result) = ended {
            let error = result.err();
            // Its user is asked once the viewer shows the video.
            self.held |= error
                .as_ref()
                .is_some_and(|error| error.is::<NotAccepted>());
            tracing::info!(
                ?error,
                "the paused capture's desktop or helper changed; resuming starts it afresh"
            );
        } else if let Some(catalog) = self.take_catalog()? {
            send_control_message(&self.control_channel, catalog).await?;
        }
        Ok(())
    }

    /// The message that offers the viewer the displays, when they changed
    /// while the stream did not. The stream, its display and its encoder
    /// stay as they are, and the viewer keeps its decoder.
    fn take_catalog(&mut self) -> anyhow::Result<Option<SessionMessage>> {
        let Some(displays) = lock_streamer(&self.streamer)?.take_display_catalog() else {
            return Ok(None);
        };
        let displays = self.offer.of(displays);
        if !displays
            .iter()
            .any(|display| display.id == self.active_display.id)
        {
            // Never offer a list without the display being shown; the
            // streamer ends the stream when that display goes.
            tracing::warn!(
                display_id = self.active_display.id.0,
                "the changed display list leaves out the display being shown"
            );
            return Ok(None);
        }
        tracing::info!(
            displays = displays.len(),
            stream_id = self.stream_id.0,
            "the displays offered changed; publishing them without restarting the stream"
        );
        self.displays = displays.clone();
        Ok(Some(SessionMessage::DisplayCatalog { displays }))
    }

    async fn retry_capture(&mut self) -> anyhow::Result<()> {
        let candidates = self.candidates();
        match self.start(self.active_display.id, &candidates) {
            Ok(started) => {
                self.adopt(started);
                self.capture_running = true;
                self.shown().await;
                let recovery_ms = self
                    .capture_unavailable_since
                    .take()
                    .map(|started| started.elapsed().as_millis())
                    .unwrap_or_default();
                self.send_configuration().await?;
                tracing::info!(
                    stream_id = self.stream_id.0,
                    display_id = self.active_display.id.0,
                    recovery_ms,
                    "capture started again on the visible desktop"
                );
            }
            Err(error) => {
                let Err(error) = self.hold(error).await else {
                    return Ok(());
                };
                self.capture_retry_after = std::time::Instant::now() + DESKTOP_RETRY_INTERVAL;
                tracing::warn!(error = ?error, "waiting for a login or application desktop");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
